// The live status screen as data: folds castable-receiver's JSON log lines
// (`--log json`) into what to show. The log fields are the contract; they are
// written in crates/castable-net (actor.rs, http.rs) and the receiver binary.
// One handler per log message, in a table: a new message is one entry.

import type { TransportState } from "@castable/protocol";
import { truncate } from "lodash-es";

export interface Ready {
  name: string;
  url: string;
  player: string;
  control: string;
  logFile: string;
}

/** Who sent the cast: the phone's address and its app, from the request's User-Agent. */
export interface Sender {
  ip: string;
  app: string;
}

/** The cast on screen. */
export interface Source {
  title: string;
  url: string;
  host: string;
  /** "hls", "mp4", ... or "" when unclear. */
  format: string;
  live: boolean;
  from: Sender | null;
}

/** What the player reported about the media (castable-core `MediaInfo`). */
export interface Quality {
  /** "1080p · 1920×1080 · H.264 · 23.98 fps · 5.2 Mb/s | AAC · 48 kHz · stereo" */
  summary: string;
  /** Hardware decoder in use, or "". */
  decoder: string;
}

export interface Position {
  secs: number;
  of: number | null;
}

export interface Recent {
  /** Local time, "12:54:03". */
  at: string;
  text: string;
  tone: "info" | "warn";
}

export interface Status {
  ready: Ready | null;
  state: TransportState;
  now: Source | null;
  quality: Quality | null;
  position: Position | null;
  /** The sender of the next cast: "cast from" comes just before the load. */
  sender: Sender | null;
  /** The most recent happenings, newest last. */
  recent: Recent[];
  /** The last warning or error, until the next cast. */
  problem: string | null;
  /** The player's window was closed with a cast still on: `o` opens it again where it was. */
  playerClosed: boolean;
}

export const initialStatus: Status = {
  ready: null,
  state: "NO_MEDIA_PRESENT",
  now: null,
  quality: null,
  position: null,
  sender: null,
  recent: [],
  problem: null,
  playerClosed: false,
};

type Line = Record<string, unknown>;
const str = (v: unknown) => (typeof v === "string" ? v : v === undefined || v === null ? "" : String(v));
const num = (v: unknown) => (typeof v === "number" && Number.isFinite(v) ? v : null);

const MAX_RECENT = 10;

/** `seek-forward`, `sleep_timer` → "seek forward", "sleep timer". */
const words = (name: string) => name.replace(/[-_]/g, " ");

/** A phone's control actions, as people say them (UPnP names otherwise, spaced). */
const PHONE_ACTIONS: Readonly<Record<string, string>> = {
  SetAVTransportURI: "cast",
  Play: "play",
  Pause: "pause",
  Stop: "stop",
  Seek: "seek",
  SetVolume: "volume",
  SetMute: "mute",
};

const TRACK_KINDS: Readonly<Record<string, string>> = { Audio: "audio", Video: "video", Subtitle: "subtitles" };

/** What the player was told, with its value: "volume 55", "muted", "speed 1.25×", "subtitles off". */
export function commandText(l: Line): string {
  const command = str(l.command);
  switch (command) {
    case "volume":
      return `volume ${num(l.volume) ?? "?"}`;
    case "mute":
      return l.muted === true ? "muted" : "sound on";
    case "rate":
      return `speed ${num(l.rate) ?? "?"}×`;
    case "track": {
      const kind = TRACK_KINDS[str(l.kind)] ?? (words(str(l.kind)).toLowerCase() || "track");
      const id = str(l.id);
      return id === "" || id === "none" ? `${kind} off` : `${kind}: track ${id}`;
    }
    case "seek": {
      const to = num(l.to_s);
      return to === null ? "seek" : `seek to ${clock(to)}`;
    }
    default:
      return words(command);
  }
}

/** "ExampleCast/1.0 (Linux; Android 14)" → "ExampleCast 1.0": the first product in a User-Agent. */
export function appOf(userAgent: string): string {
  const first = userAgent.trim().split(/\s+/)[0] ?? "";
  return truncate(first.replace("/", " "), { length: 32 });
}

/** 724 → "12:04", 3723 → "1:02:03". */
export function clock(secs: number): string {
  const t = Math.max(0, Math.floor(secs));
  const [h, m, s] = [Math.floor(t / 3600), Math.floor((t % 3600) / 60), t % 60];
  const pad = (n: number) => String(n).padStart(2, "0");
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${m}:${pad(s)}`;
}

/** "E403 forbidden: <detail or summary>" for a log line that carries an error code. */
export function errorText(line: Line): string | null {
  const code = str(line.code);
  if (!/^E\d+$/.test(code)) return null;
  const about = str(line.detail) || str(line.summary) || str(line.message);
  return `${code} ${str(line.error)}${about ? `: ${about}` : ""}`;
}

const timeOf = (line: Line) => {
  const t = new Date(str(line.timestamp));
  return Number.isNaN(t.getTime()) ? "" : t.toLocaleTimeString("en-GB", { hour12: false });
};

type Handler = (status: Status, line: Line, say: Say) => Status;
type Say = (text: string, patch?: Partial<Status>, tone?: Recent["tone"]) => Status;

/** One handler per log message. */
const HANDLERS: Record<string, Handler> = {
  ready: (s, l) => ({
    ...s,
    ready: { name: str(l.name), url: str(l.url), player: str(l.player), control: str(l.control), logFile: str(l.log_file) },
  }),
  renamed: (s, l, say) => say(`renamed: “${str(l.name)}”`, s.ready ? { ready: { ...s.ready, name: str(l.name) } } : {}),
  "rename refused": (_s, l, say) => say(`can't rename: ${str(l.detail)}`, {}, "warn"),
  // From the status screen itself (a shortcut's result), not the receiver.
  note: (_s, l, say) =>
    l.level === "WARN" ? say(str(l.text), { problem: str(l.text) }, "warn") : say(str(l.text)),
  "cast from": (s, l) => ({ ...s, sender: { ip: str(l.peer), app: appOf(str(l.user_agent)) } }),
  // Leaving STOPPED (playing again, loading a new cast) means the player is open again.
  transport: (s, l, say) => {
    const state = str(l.to) as TransportState;
    return say(`${str(l.from)} → ${str(l.to)}`, { state, playerClosed: s.playerClosed && state === "STOPPED" });
  },
  // Where an action came from (the phone, your keys) and what the player was told, with its value.
  control: (_s, l, say) => say(`phone: ${PHONE_ACTIONS[str(l.action)] ?? words(str(l.action))}`),
  "sender control": (_s, l, say) => say(`sender: ${str(l.command) === "set_uri" ? "cast" : words(str(l.command))}`),
  "screen press": (_s, l, say) => {
    const minutes = num(l.minutes);
    return say(`you: ${words(str(l.command))}${minutes !== null ? ` ${minutes} min` : ""}`);
  },
  "key does nothing now": (_s, l, say) => say(`you: ${words(str(l.key))}: ${str(l.reason) || "does nothing now"}`),
  "screen press refused": (_s, l, say) => say(`can't ${words(str(l.command))}: ${errorText(l) ?? str(l.code)}`, {}, "warn"),
  "player command": (s, l, say) => {
    if (l.command !== "load") return say(`→ ${commandText(l)}`);
    const now: Source = {
      title: str(l.title) || str(l.url),
      url: str(l.url),
      host: str(l.host),
      format: str(l.format),
      live: l.live === true,
      from: s.sender,
    };
    return say(`cast: ${now.title}`, { now, quality: null, position: null, sender: null, problem: null, playerClosed: false });
  },
  "media info": (s, l, say) => {
    const quality = { summary: str(l.summary), decoder: str(l.decoder) };
    return quality.summary === s.quality?.summary ? { ...s, quality } : say(`quality: ${quality.summary}`, { quality });
  },
  "player event": (s, l, say) => {
    switch (l.event) {
      case "progress":
        return { ...s, position: { secs: num(l.position_s) ?? 0, of: num(l.duration_s) } };
      case "load_failed": {
        const text = errorText(l) ?? "failed";
        // A failed load retries from the start (only a closed player reopens
        // where it was), so the closed banner must not survive it.
        return say(`failed: ${text}`, { problem: text, playerClosed: false }, "warn");
      }
      case "closed":
        return say("player closed: press o (or space) to open it again where it was", { playerClosed: true });
      default:
        return s;
    }
  },
  "control refused": (_s, l, say) => say(`refused ${str(l.action)}: ${errorText(l) ?? str(l.code)}`, {}, "warn"),
  "sender control refused": (_s, l, say) => say(`refused ${str(l.command)}: ${errorText(l) ?? str(l.code)}`, {}, "warn"),
};

/** One log line in; the next status out. Lines that aren't JSON or don't matter change nothing. */
export function fold(status: Status, raw: string): Status {
  let line: Line;
  try {
    line = JSON.parse(raw) as Line;
  } catch {
    return status;
  }
  const say: Say = (text, patch = {}, tone = "info") => ({
    ...status,
    ...patch,
    recent: [...status.recent, { at: timeOf(line), text, tone }].slice(-MAX_RECENT),
  });
  const handler = HANDLERS[str(line.message)];
  if (handler) return handler(status, line, say);
  if (line.level === "WARN" || line.level === "ERROR") {
    const text = errorText(line) ?? str(line.message);
    return say(text, { problem: text }, "warn");
  }
  return status;
}

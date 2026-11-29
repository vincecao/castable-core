// The setup wizard as data: a discriminated union of steps and one pure
// reducer. No I/O and no rendering here, so every key path is unit-tested.

import { MAX_NAME_CHARS, PREFERRED_PORT } from "@castable/protocol";
import type { Control } from "./control.ts";

export interface PlayerInfo {
  name: string;
  description: string;
  control: Exclude<Control, "none">;
  availableHere: boolean;
  installed: boolean;
  /** Listed first and marked "recommended". */
  recommended?: boolean;
  /**
   * How to install it here: a command, or where to download it.
   *
   * @todo Let people point Castable at a player they already installed somewhere it doesn't
   * look (for example their own mpv folder), instead of only the registry's program candidates
   * and the PATH. Until then, an mpv outside those is reached with `--player 'PATH {url}'`.
   */
  install?: string | null;
  /** A note beside `install`, such as who publishes the package (shinchiro.mpv on Windows is a third-party repackage). */
  installNote?: string | null;
}

export interface Settings {
  name: string;
  /** A player name, or "log" for none. */
  player: string;
  /** 0 picks a free port. */
  port: number;
  log: "pretty" | "json";
}

/**
 * The ports offered: Castable's own (as every Castable app uses, falling back
 * to a free one when taken), a free one each time, or typed.
 */
export const PORTS = [
  { label: `${PREFERRED_PORT} (stays the same; easier to add by hand)`, port: PREFERRED_PORT },
  { label: "A free port each time", port: 0 },
  { label: "Type a port", port: -1 },
] as const;

export type Step =
  | { kind: "name"; value: string }
  | { kind: "player"; cursor: number }
  | { kind: "port"; cursor: number; typing: string | null }
  | { kind: "review"; cursor: number }
  /**
   * Installing a player from the player step: `last` is the installer's latest line;
   * `building` once it says it is compiling from source (slow, so the screen says so).
   */
  | {
      kind: "install";
      player: string;
      command: string;
      cursor: number;
      status: "running" | "failed";
      last: string;
      /** The installer's last few lines, shown when it fails. */
      tail: readonly string[];
      building: boolean;
    }
  | { kind: "done"; start: boolean };

export interface State {
  step: Step;
  draft: Settings;
  /** Choices for the player step: installed players first, then "log". */
  choices: PlayerInfo[];
  /** The package managers this computer has, so `i` is only offered when it can work. */
  runners: readonly Runner[];
  error: string | null;
}

export type Key =
  | { type: "up" }
  | { type: "down" }
  | { type: "enter" }
  | { type: "back" }
  | { type: "char"; char: string }
  | { type: "erase" };

/** What the installer reports back (Setup.tsx runs it). */
export type InstallEvent =
  | { type: "install-output"; line: string }
  /** `players` is the list asked for again, so a fresh install shows as installed. */
  | {
      type: "install-finished";
      ok: boolean;
      players: PlayerInfo[];
      /** How it ended when it failed: "exited with 1", "couldn't start: …", "stopped (SIGKILL)". */
      reason?: string | undefined;
    };

/** Installer lines kept for the failed screen. */
const TAIL_LINES = 4;

/**
 * What most likely went wrong, from the installer's last lines and how it ended, and what to
 * do about it. The same for every package manager: their messages for these cases overlap.
 */
const CAUSES: readonly (readonly [RegExp, string])[] = [
  [
    /cancel(l)?ed|0x800704c7/i,
    "It was cancelled (on Windows, the permission prompt was declined). Press i to try again.",
  ],
  [
    /connection (reset|refused)|could not resolve|timed? ?out|curl: \(\d+\)|failed to download|network|0x80072e/i,
    "A download failed. Check the internet connection, then press i to try again.",
  ],
  [
    /permission denied|operation not permitted|access is denied|0x80070005|administrator|not writable/i,
    "It wasn't allowed to write where it installs. Run the command in a terminal to see what it needs.",
  ],
  [/no space left|disk (is )?full|0x80070070/i, "The disk is full. Free some space, then press i to try again."],
  [
    /another .* (is )?(running|in progress)|already locked|acquire (the )?lock/i,
    "Another install is running. Wait for it to finish, then press i to try again.",
  ],
  [
    /no (formula|cask|package)s? (found|with the name|available)|no available (formula|cask)|no package found/i,
    "The package manager doesn't know this package. Update it (brew update), or install the player by hand.",
  ],
];

/** The message for a failed install: what ran, how it ended, and the likely cause. */
export function installFailure(command: string, reason: string | undefined, tail: readonly string[]): string {
  const text = [reason ?? "", ...tail].join("\n");
  const cause = CAUSES.find(([pattern]) => pattern.test(text))?.[1] ?? "Run it in a terminal to see the whole output, or pick another player.";
  return `${command} failed${reason ? ` (${reason})` : ""}. ${cause}`;
}

/** Lines that mean the installer is compiling from source, which can take hours. */
const BUILDING = /would build from source|from source|^==> (\.\/configure|make|cmake|meson|ninja|cargo|python3? -m pip)\b/i;

/** Package managers the wizard runs for you (no password prompt, no window), and where to get each. */
export const RUNNERS = {
  brew: "Homebrew isn't installed: get it from brew.sh",
  winget: "winget isn't available: install App Installer from the Microsoft Store",
} as const;
export type Runner = keyof typeof RUNNERS;

const runnerOf = (p: PlayerInfo | undefined): Runner | null => {
  const first = p?.install?.split(/\s+/)[0] ?? "";
  return p && !p.installed && first in RUNNERS ? (first as Runner) : null;
};

/**
 * The install command the wizard can run itself, or null: a sudo command or a
 * download page (shown to copy), or a package manager this computer doesn't have.
 */
export const runnableInstall = (p: PlayerInfo | undefined, runners: readonly Runner[]): string | null => {
  const runner = runnerOf(p);
  return runner && runners.includes(runner) ? p!.install! : null;
};

/** Why `i` can't install it: its package manager is missing here. Null when it can, or isn't a package-manager install. */
export const missingRunner = (p: PlayerInfo | undefined, runners: readonly Runner[]): string | null => {
  const runner = runnerOf(p);
  return runner && !runners.includes(runner) ? RUNNERS[runner] : null;
};

export const LOG_ONLY: PlayerInfo = {
  name: "log",
  description: "no player: only log what would play (for testing)",
  control: "launch",
  availableHere: true,
  installed: true,
};

/**
 * The recommended player first (installed or not, so people see what to get),
 * then installed players (full control before launch-only), then log-only.
 */
export function playerChoices(players: PlayerInfo[]): PlayerInfo[] {
  const rank = (p: PlayerInfo) => (p.recommended ? -1 : (p.installed ? 0 : 2) + (p.control === "full" ? 0 : 1));
  const usable = players.filter((p) => p.availableHere).sort((a, b) => rank(a) - rank(b) || a.name.localeCompare(b.name));
  return [...usable, LOG_ONLY];
}

/**
 * The port step for a saved port: on its option, or on "Type a port" for a
 * custom one. Coming forward, a custom port opens typed in, so Enter keeps it;
 * coming back from the review, the list shows.
 */
function portStep(port: number, prefill: boolean): Step {
  const preset = PORTS.findIndex((p) => p.port === port);
  if (preset >= 0) return { kind: "port", cursor: preset, typing: null };
  return { kind: "port", cursor: PORTS.findIndex((p) => p.port === -1), typing: prefill ? String(port) : null };
}

export function initial(
  players: PlayerInfo[],
  current: Partial<Settings>,
  defaultName: string,
  runners: readonly Runner[] = Object.keys(RUNNERS) as Runner[],
): State {
  const choices = playerChoices(players);
  const draft: Settings = {
    name: current.name ?? defaultName,
    player: current.player ?? choices.find((c) => c.installed)?.name ?? "log",
    port: current.port ?? PREFERRED_PORT,
    log: current.log ?? "pretty",
  };
  return { step: { kind: "name", value: draft.name }, draft, choices, runners, error: null };
}

const REVIEW = ["Save and start", "Save only", "Change something"] as const;
export const reviewOptions = REVIEW;

/** What to do about a player that isn't installed. */
export const notInstalled = (p: PlayerInfo, runners: readonly Runner[]): string =>
  runnableInstall(p, runners)
    ? `${p.name} isn't installed. Press i to install it, or pick another player.`
    : missingRunner(p, runners)
    ? `${p.name} isn't installed, and ${missingRunner(p, runners)}. Then run ${p.install}, or pick another player.`
    : p.install
    ? `${p.name} isn't installed. Install it (${p.install}), then run castable setup again, or pick another player.`
    : `${p.name} isn't installed. Install it, then run castable setup again, or pick another player.`;

const wrap = (i: number, n: number) => (i + n) % n;

export function reduce(state: State, key: Key | InstallEvent): State {
  const { step, draft, choices } = state;
  const go = (next: Step, patch: Partial<Settings> = {}): State => ({
    ...state,
    step: next,
    draft: { ...draft, ...patch },
    error: null,
  });
  const fail = (error: string): State => ({ ...state, error });

  switch (step.kind) {
    case "name":
      switch (key.type) {
        case "char":
          return go({ kind: "name", value: step.value + key.char });
        case "erase":
          return go({ kind: "name", value: step.value.slice(0, -1) });
        case "enter": {
          // As the receiver cleans it (castable_core::device::friendly_name).
          const name = step.value.trim().split(/\s+/).filter(Boolean).join(" ");
          if (!name) return fail("Type a name phones will show, such as Living room.");
          if ([...name].length > MAX_NAME_CHARS) return fail(`Keep the name to ${MAX_NAME_CHARS} characters.`);
          const cursor = Math.max(0, choices.findIndex((c) => c.name === draft.player));
          return go({ kind: "player", cursor }, { name });
        }
        default:
          return state;
      }

    case "player":
      switch (key.type) {
        case "up":
          return go({ kind: "player", cursor: wrap(step.cursor - 1, choices.length) });
        case "down":
          return go({ kind: "player", cursor: wrap(step.cursor + 1, choices.length) });
        case "back":
          return go({ kind: "name", value: draft.name });
        case "char": {
          const command = key.char === "i" ? runnableInstall(choices[step.cursor], state.runners) : null;
          if (!command) return state;
          const player = choices[step.cursor]!.name;
          return go({ kind: "install", player, command, cursor: step.cursor, status: "running", last: command, tail: [], building: false });
        }
        case "enter": {
          const choice = choices[step.cursor];
          if (!choice) return state;
          if (!choice.installed) return fail(notInstalled(choice, state.runners));
          return go(portStep(draft.port, true), { player: choice.name });
        }
        default:
          return state;
      }

    case "port":
      if (step.typing !== null) {
        switch (key.type) {
          case "char":
            return /\d/.test(key.char) && step.typing.length < 5 ? go({ ...step, typing: step.typing + key.char }) : state;
          case "erase":
            return go({ ...step, typing: step.typing.slice(0, -1) });
          case "back":
            return go({ ...step, typing: null });
          case "enter": {
            const port = Number(step.typing);
            if (!Number.isInteger(port) || port < 1024 || port > 65535) return fail("Pick a port from 1024 to 65535.");
            return go({ kind: "review", cursor: 0 }, { port });
          }
          default:
            return state;
        }
      }
      switch (key.type) {
        case "up":
          return go({ ...step, cursor: wrap(step.cursor - 1, PORTS.length) });
        case "down":
          return go({ ...step, cursor: wrap(step.cursor + 1, PORTS.length) });
        case "back":
          return go({ kind: "player", cursor: Math.max(0, choices.findIndex((c) => c.name === draft.player)) });
        case "enter": {
          const pick = PORTS[step.cursor];
          if (!pick) return state;
          return pick.port === -1 ? go({ ...step, typing: "" }) : go({ kind: "review", cursor: 0 }, { port: pick.port });
        }
        default:
          return state;
      }

    case "review":
      switch (key.type) {
        case "up":
          return go({ kind: "review", cursor: wrap(step.cursor - 1, REVIEW.length) });
        case "down":
          return go({ kind: "review", cursor: wrap(step.cursor + 1, REVIEW.length) });
        case "back":
          return go(portStep(draft.port, false));
        case "enter":
          if (step.cursor === 2) return go({ kind: "name", value: draft.name });
          return go({ kind: "done", start: step.cursor === 0 });
        default:
          return state;
      }

    case "install":
      switch (key.type) {
        case "install-output": {
          const line = key.line.trim();
          if (step.status !== "running" || !line) return state;
          return go({
            ...step,
            last: line,
            tail: [...step.tail, line].slice(-TAIL_LINES),
            building: step.building || BUILDING.test(line),
          });
        }
        case "install-finished": {
          if (step.status !== "running") return state;
          const fresh = playerChoices(key.players);
          const found = fresh.findIndex((c) => c.name === step.player);
          const cursor = found >= 0 ? found : Math.min(step.cursor, fresh.length - 1);
          const installed = found >= 0 && fresh[found]!.installed;
          if (key.ok && installed) return { ...state, choices: fresh, step: { kind: "player", cursor }, error: null };
          return {
            ...state,
            choices: fresh,
            step: { ...step, cursor, status: "failed" },
            error: key.ok
              ? `${step.command} finished, but ${step.player} still isn't found. Open a new terminal and run castable setup again.`
              : installFailure(step.command, key.reason, step.tail),
          };
        }
        case "back":
          // Esc stops a running install (Setup.tsx kills it when the step leaves "running").
          if (step.status === "running") {
            return {
              ...state,
              step: { kind: "player", cursor: step.cursor },
              error: `Stopped ${step.command}. Run it in a terminal to see what it's doing, or pick another player.`,
            };
          }
          return go({ kind: "player", cursor: step.cursor });
        case "enter":
          return step.status === "failed" ? go({ kind: "player", cursor: step.cursor }) : state;
        // Try a failed install again.
        case "char":
          return step.status === "failed" && key.char === "i"
            ? go({ ...step, status: "running", last: step.command, tail: [], building: false })
            : state;
        default:
          return state;
      }

    case "done":
      return state;
  }
}

/** The settings file, as castable-receiver reads it (crates/castable-players/src/settings.rs). */
/**
 * `text` (a config.toml, or null for none yet) with `patch`'s keys set, every
 * other line kept as it was (comments, `font`, keys this CLI doesn't know).
 * Setup and `castable players use` write settings only through this.
 */
export function patchToml(text: string | null, patch: Partial<Settings>): string {
  const str = (v: string) => `"${v.replace(/\\/g, "\\\\").replace(/"/g, '\\"')}"`;
  const value = (k: keyof Settings, v: string | number) => (k === "port" ? String(v) : str(String(v)));
  const lines = text === null ? ["# Written by `castable setup`. Edit by hand or run it again."] : text.replace(/\r?\n$/, "").split(/\r?\n/);
  const left = new Map(Object.entries(patch).filter(([, v]) => v !== undefined) as [keyof Settings, string | number][]);
  // Only top-level keys: a `[table]` header starts keys that belong to that table.
  const tables = lines.findIndex((l) => /^\s*\[/.test(l));
  const top = tables === -1 ? lines.length : tables;
  const out = lines.slice(0, top).map((line) => {
    const key = /^\s*(\w+)\s*=/.exec(line)?.[1] as keyof Settings | undefined;
    if (!key || !left.has(key)) return line;
    const v = left.get(key)!;
    left.delete(key);
    return `${key} = ${value(key, v)}`;
  });
  for (const [k, v] of left) out.push(`${k} = ${value(k, v)}`);
  return `${[...out, ...lines.slice(top)].join("\n")}\n`;
}

/** A fresh settings file (the first setup). */
export const toToml = (s: Settings): string => patchToml(null, s);

// Every castable command, as data: its usage, what it does, its reverse (-D)
// and its key in the live status. One table, so `castable help`, the usage
// line, the dispatcher (index.ts) and the status screen's keys can't disagree.
// Pure: no runners here, so the screens can import it without a cycle.

/** How a command is reached from the live status (`castable start`). */
export type FromStatus =
  /** Opens in the screens (setup). */
  | "screen"
  /** A panel over the status; the receiver keeps running (players, help). */
  | "panel"
  /** The receiver stops and the screens close; it runs in the plain terminal (sudo, yes/no). */
  | "terminal";

export interface CommandInfo {
  name: string;
  /** Arguments after the name, as help shows them. */
  args: string;
  summary: string;
  /** What `-D` does, when the command has a reverse. */
  undo?: string;
  /** The live status key. */
  key?: string;
  from?: FromStatus;
  /** After a terminal command, Enter goes back to the status (else castable exits). */
  back?: boolean;
}

export const COMMANDS = [
  { name: "start", args: "", summary: "run the receiver with a live status screen" },
  { name: "setup", args: "", summary: "the quick wizard: name, player (install and switch), port", key: "s", from: "screen" },
  {
    name: "players",
    args: "[install NAME | use NAME]",
    summary: "list players; install one (and switch to it), or switch",
    undo: "uninstall players Castable installed (all, or NAME)",
    key: "p",
    from: "panel",
  },
  {
    name: "firewall",
    args: "[--private]",
    summary: "let phones through this computer's firewall (asks for permission)",
    undo: "remove those firewall rules again",
    key: "f",
    from: "terminal",
    back: true,
  },
  {
    name: "reset",
    args: "[--yes]",
    summary: "delete settings, logs and temp files, and the players Castable installed",
    key: "x",
    from: "terminal",
  },
  {
    name: "uninstall",
    args: "[--yes]",
    summary: "everything: firewall -D, reset, then the programs",
    key: "u",
    from: "terminal",
  },
  { name: "report", args: "[FILE]", summary: "write a report to attach to an issue" },
  { name: "help", args: "", summary: "this help, and what to check when phones can't find this computer", key: "h", from: "panel" },
  { name: "version", args: "", summary: "the version" },
] as const satisfies readonly CommandInfo[];

export type CommandName = (typeof COMMANDS)[number]["name"];

/** Commands the status hands to the terminal. */
export type After = Extract<(typeof COMMANDS)[number], { from: "terminal" }>["name"];

/** Spellings that mean a command. */
export const ALIASES: Readonly<Record<string, CommandName>> = {
  "--help": "help",
  "-h": "help",
  "--version": "version",
  "-v": "version",
};

export const info = (name: CommandName): CommandInfo => COMMANDS.find((c) => c.name === name)!;

/** Flags every command reads the same way. */
export interface Flags {
  /** `-D` / `--delete`: the command's reverse. */
  undo: boolean;
  yes: boolean;
  /** firewall: also set Public networks to Private. */
  private: boolean;
  /** Everything that isn't a flag, in order. */
  rest: string[];
}

export function parseFlags(args: readonly string[]): Flags {
  const f: Flags = { undo: false, yes: false, private: false, rest: [] };
  for (const a of args) {
    if (a === "-D" || a === "--delete") f.undo = true;
    else if (a === "--yes" || a === "-y") f.yes = true;
    else if (a === "--private") f.private = true;
    else f.rest.push(a);
  }
  return f;
}

export const USAGE = `castable [${COMMANDS.map((c) => c.name).join(" | ")}] [-D]`;

/** The commands section of `castable help`. */
export function commandsText(): string {
  const rows: [string, string][] = [["castable", "start (or set up, the first time)"]];
  for (const c of COMMANDS) {
    rows.push([`castable ${c.name}${c.args ? ` ${c.args}` : ""}`, c.summary]);
    if ("undo" in c) rows.push([`castable ${c.name} -D${c.name === "players" ? " [NAME]" : ""}`, c.undo]);
  }
  const width = Math.max(...rows.map(([l]) => l.length)) + 2;
  return rows.map(([l, r]) => `  ${l.padEnd(width)}${r}`).join("\n");
}

/** The status keys that open a command, for the hint line and help. */
export const statusKeys = (): string =>
  COMMANDS.filter((c): c is Extract<typeof c, { key: string }> => "key" in c)
    .map((c) => `${c.key} ${c.name}`)
    .join(" · ");

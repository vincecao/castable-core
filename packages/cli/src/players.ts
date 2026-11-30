// Player primitives, pure: how to install one here, how to take back what
// Castable installed, and the record of what it installed (the ledger, kept
// in Castable's folder). `castable players`, setup's `i` and `castable reset`
// all go through these, so there is one way to install and one to remove.

import { playerChoices, runnableInstall, type PlayerInfo, type Runner } from "./wizard.ts";

/** One player Castable installed, as kept in `installed-players.json`. */
export interface Installed {
  name: string;
  /** The command that installed it (from players.toml), so the matching remove is known. */
  install: string;
  at: string;
}

export const LEDGER_FILE = "installed-players.json";

export function parseLedger(text: string | null): Installed[] {
  if (!text) return [];
  try {
    const rows: unknown = JSON.parse(text);
    return Array.isArray(rows)
      ? rows.filter((r): r is Installed => typeof r?.name === "string" && typeof r?.install === "string")
      : [];
  } catch {
    return [];
  }
}

/** The ledger with `entry` in it (replacing an older record of the same player). */
export const withInstalled = (ledger: readonly Installed[], entry: Installed): Installed[] => [
  ...ledger.filter((e) => e.name !== entry.name),
  entry,
];

export const without = (ledger: readonly Installed[], name: string): Installed[] => ledger.filter((e) => e.name !== name);

/**
 * The command that takes back `install`, or null when Castable can't (it only
 * ever runs brew and winget installs itself; sudo and download pages are yours).
 */
export function removeCommand(install: string): string | null {
  const [pm, verb, ...rest] = install.trim().split(/\s+/);
  if (verb !== "install") return null;
  if (pm === "brew") return ["brew", "uninstall", ...rest].join(" ");
  const id = rest.find((a) => !a.startsWith("-"));
  if (pm === "winget" && id) return `winget uninstall --id ${id} --exact`;
  return null;
}

/** A player Castable installed, and the command that removes it (null: remove it by hand). */
export interface PlayerRemoval {
  name: string;
  command: string | null;
}

/** The removals for ledger entries: one mapping for players -D, reset and uninstall. */
export const removalsOf = (ledger: readonly Installed[]): PlayerRemoval[] =>
  ledger.map((e) => ({ name: e.name, command: removeCommand(e.install) }));

/** A removal as the plans list it. */
export const removalLine = (r: PlayerRemoval): string => `uninstall ${r.name}${r.command ? ` (${r.command})` : " (by hand)"}`;

type RemovalStep = { kind: "forget" } | { kind: "run"; command: string } | { kind: "by-hand" };

/** Plans a recorded player's removal based on whether it is still installed. */
export function removalStep(r: PlayerRemoval, players: readonly PlayerInfo[] | null): RemovalStep {
  // Unknown (the receiver couldn't list players): try the command rather than guess it's gone.
  if (players && !players.some((p) => p.name === r.name && p.installed)) return { kind: "forget" };
  return r.command ? { kind: "run", command: r.command } : { kind: "by-hand" };
}

/** What `castable players install NAME` does here. */
export type InstallPlan =
  | { kind: "unknown"; known: string[] }
  | { kind: "installed" }
  | { kind: "run"; command: string }
  /** Castable can't run it: a sudo command, a download page, or a missing package manager. */
  | { kind: "by-hand"; how: string | null; why: string | null };

export function installPlan(players: readonly PlayerInfo[], name: string, runners: readonly Runner[], missing: string | null): InstallPlan {
  const here = players.filter((p) => p.availableHere);
  const p = here.find((x) => x.name === name);
  if (!p) return { kind: "unknown", known: here.map((x) => x.name) };
  if (p.installed) return { kind: "installed" };
  const command = runnableInstall(p, runners);
  return command ? { kind: "run", command } : { kind: "by-hand", how: p.install ?? null, why: missing };
}

/** The player to switch to after `name` is removed: the best one still installed, else log only. */
export function fallbackPlayer(players: readonly PlayerInfo[], name: string): string {
  return playerChoices(players.filter((p) => p.name !== name)).find((c) => c.installed)?.name ?? "log";
}

/** The players list for `castable players` and the status's `p` panel. */
export function playersText(players: readonly PlayerInfo[], ledger: readonly Installed[], current: string | undefined): string {
  const mine = new Set(ledger.map((e) => e.name));
  const rows = playerChoices(players.filter((p) => p.availableHere)).map((p) => {
    const state = p.name === current ? "in use" : p.installed ? "installed" : "not installed";
    const notes = [
      p.control === "full" ? "full control" : p.name === "log" ? "no player" : "starts only",
      p.recommended ? "recommended" : null,
      mine.has(p.name) ? "installed by Castable" : null,
    ].filter(Boolean);
    return `  ${p.name.padEnd(10)} ${state.padEnd(14)} ${notes.join(" · ")}`;
  });
  return [
    ...rows,
    "",
    "castable players install NAME   install it (and switch to it)",
    "castable players use NAME       switch to it",
    "castable players -D [NAME]      uninstall what Castable installed",
  ].join("\n");
}

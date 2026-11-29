// What `castable reset` and `castable uninstall` remove, planned from facts
// so it can be tested on any OS; the commands show the plan, ask, then run it.
// Paths come from `castable-receiver --print-paths`, never guessed here.
//
//   reset     = the players Castable installed (players -D) + settings, logs, temp files
//   uninstall = firewall -D + reset + the programs and their release folder

import { basename, dirname, isAbsolute, join, relative } from "node:path";
import { undoFirewallPlan, type Step } from "./firewall.ts";
import type { Os } from "./help.ts";
import { removeCommand, type Installed } from "./players.ts";

/** `castable-receiver --print-paths`. */
export interface Paths {
  configDir: string | null;
  settingsFile: string | null;
  playersFile: string | null;
  logDir: string | null;
  runtimeBases: string[];
}

export interface ResetFacts {
  os: Os;
  paths: Paths;
  /** The players Castable installed (its ledger). */
  installed: readonly Installed[];
  exists: (path: string) => boolean;
  /** The entries of a folder (names only); [] when it can't be read. */
  list: (dir: string) => string[];
  /** Whether this user owns the path (the temp folder holds other users' too). */
  mine: (path: string) => boolean;
}

/** A player Castable installed, and the command that removes it (null: remove it by hand). */
export interface PlayerRemoval {
  name: string;
  command: string | null;
}

export interface ResetPlan {
  /** Run first: the ledger that names them lives in the folder deleted next. */
  players: PlayerRemoval[];
  /** Folders and files to delete, each removed whole; never with sudo. */
  remove: string[];
  notes: string[];
}

/** One run's private folder for mpv's socket (`mpv.rs`): castable-<12 hex>. */
const RUNTIME_DIR = /^castable-[0-9a-f]{12}$/;
/** What a release archive holds besides the two programs (build-release.sh). */
const RELEASE_EXTRAS = ["README.md", "LICENSE"];

export function resetPlan(f: ResetFacts): ResetPlan {
  const remove: string[] = [];
  // Castable's own folder: settings, players.toml, logs, reports, the ledger.
  // Only a folder named castable, so a bad path never deletes something else.
  const dir = f.paths.configDir;
  if (dir && basename(dir) === "castable" && f.exists(dir)) remove.push(dir);
  const inDir = (p: string) => {
    if (dir === null || !remove.includes(dir)) return false;
    const rel = relative(dir, p);
    return rel !== "" && !rel.startsWith("..") && !isAbsolute(rel);
  };
  // $CASTABLE_CONFIG / $CASTABLE_PLAYERS may point outside it.
  for (const file of [f.paths.settingsFile, f.paths.playersFile]) {
    if (file && !inDir(file) && f.exists(file)) remove.push(file);
  }
  for (const base of f.paths.runtimeBases) {
    for (const name of f.list(base)) {
      const path = join(base, name);
      if (RUNTIME_DIR.test(name) && f.mine(path)) remove.push(path);
    }
  }
  const players = f.installed.map((e) => ({ name: e.name, command: removeCommand(e.install) }));
  const notes = [
    "Players you installed yourself stay; only the ones Castable installed (castable players -D) go.",
    ...players.filter((p) => !p.command).map((p) => `Castable can't remove ${p.name} itself: remove it as you would any app.`),
  ];
  return { players, remove, notes };
}

export interface UninstallFacts extends ResetFacts {
  receiver: string;
  /** The released `castable` executable; null when run from a clone. */
  cli: string | null;
  port: number | undefined;
  has: (program: string) => boolean;
}

export interface UninstallPlan {
  firewall: Step[];
  reset: ResetPlan;
  /** The programs themselves, removed last (on Windows, after castable exits); with sudo if they need it (/usr/local/bin). */
  programs: string[];
  /** The release folder's README and LICENSE (programs aside). */
  extras: string[];
  /** The release folder, removed once empty. */
  folder: string | null;
  notes: string[];
}

export function uninstallPlan(f: UninstallFacts): UninstallPlan {
  const notes: string[] = [];
  let programs: string[] = [];
  let extras: string[] = [];
  let folder: string | null = null;
  if (f.cli) {
    const here = dirname(f.cli);
    programs = [f.cli, f.receiver];
    // The unpacked release folder (castable-<version>-<os>-<arch>): its README and LICENSE too.
    if (/^castable-\d/.test(basename(here)) && dirname(f.receiver) === here) {
      folder = here;
      extras = RELEASE_EXTRAS.map((n) => join(here, n)).filter(f.exists);
    }
  } else {
    notes.push("Run from a clone: the programs stay. Delete the clone yourself when you're done with it.");
  }
  const firewall = undoFirewallPlan({ os: f.os, receiver: f.receiver, port: f.port, has: f.has });
  if (f.os === "linux" && firewall.length) {
    notes.push("The firewall rules are by port: if another app needs UDP 1900 (another DLNA or UPnP app), allow it again.");
  }
  if (f.os === "win32") notes.push("Networks you set to Private stay Private (Settings › Network & internet).");
  if (f.os === "darwin") notes.push("Your terminal keeps its Local Network permission (System Settings › Privacy & Security › Local Network).");
  notes.push("The downloaded archive stays: delete it as you would any download.");
  return { firewall, reset: resetPlan(f), programs, extras, folder, notes };
}

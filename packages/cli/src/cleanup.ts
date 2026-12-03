// What `castable reset` and `castable uninstall` remove, planned from facts
// so it can be tested on any OS; the commands show the plan, ask, then run it.
// Paths come from `castable-receiver --print-paths`, never guessed here.
//
//   reset     = the players Castable installed (players -D) + settings, logs, temp files
//   uninstall = firewall -D + reset + the programs and their release folder

import { basename, dirname, isAbsolute, join, relative } from "node:path";
import { FIREWALL_RULES_DIR, LEGACY_FIREWALL_NOTE, TRACKED_FIREWALL_NOTE, undoFirewallPlan, type LinuxFirewallRule, type Step } from "./firewall.ts";
import type { Os } from "./help.ts";
import { removalsOf, type Installed, type PlayerRemoval } from "./players.ts";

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
  /** Whether `path` is a file, not a folder: a directory-valued $CASTABLE_CONFIG / $CASTABLE_PLAYERS must never be removed. */
  isFile: (path: string) => boolean;
  isDirectory: (path: string) => boolean;
  /** The entries of a folder (names only); [] when it can't be read. */
  list: (dir: string) => string[];
  /** Whether this user owns the path (the temp folder holds other users' too). */
  mine: (path: string) => boolean;
}

export interface ResetPlan {
  /** Run first: the ledger that names them lives in the folder deleted next. */
  players: PlayerRemoval[];
  /** Folders and files to delete, each removed whole; never with sudo. */
  remove: string[];
  /** Settings overrides outside the Castable directory, removed as files only. */
  files: string[];
  notes: string[];
}

/** One run's private folder for mpv's socket (`mpv.rs`): castable-<12 hex>. */
const RUNTIME_DIR = /^castable-[0-9a-f]{12}$/;
/** What a release archive holds besides the two programs (build-release.sh). */
const RELEASE_EXTRAS = ["README.md", "LICENSE"];
/** The unpacked release folder (build-release.sh): castable-<version>-<os>-<arch>, e.g. castable-0.0.4-linux-x64. */
const RELEASE_FOLDER = /^castable-\d+\.\d+\.\d+-(macos|linux|windows)-(arm64|x64)$/;

export function resetPlan(f: ResetFacts, preserveFirewall = true): ResetPlan {
  const remove: string[] = [];
  // Castable's own folder: settings, players.toml, logs, reports, the ledger.
  // Only a folder named castable, so a bad path never deletes something else.
  const dir = f.paths.configDir;
  const ownsDir = dir !== null && basename(dir) === "castable" && f.exists(dir);
  const keepFirewall = ownsDir && f.os === "linux" && preserveFirewall && f.exists(join(dir, FIREWALL_RULES_DIR));
  const cleanContents = keepFirewall && f.isDirectory(dir);
  if (ownsDir) {
    if (!keepFirewall) remove.push(dir);
    else if (cleanContents) {
      remove.push(...f.list(dir).filter((name) => name !== FIREWALL_RULES_DIR).map((name) => join(dir, name)));
    }
  }
  const inDir = (p: string) => {
    if (!ownsDir) return false;
    const rel = relative(dir, p);
    return rel !== "" && !rel.startsWith("..") && !isAbsolute(rel);
  };
  // $CASTABLE_CONFIG / $CASTABLE_PLAYERS may point outside it.
  // Only files: a directory-valued override would otherwise be deleted whole by runReset.
  const files = [f.paths.settingsFile, f.paths.playersFile].filter(
    (file): file is string => !!file && !inDir(file) && f.isFile(file),
  );
  for (const base of f.paths.runtimeBases) {
    for (const name of f.list(base)) {
      const path = join(base, name);
      if (RUNTIME_DIR.test(name) && f.mine(path)) remove.push(path);
    }
  }
  const players = removalsOf(f.installed);
  const notes = [
    "Players you installed yourself stay; only the ones Castable installed (castable players -D) go.",
    ...players.filter((p) => !p.command).map((p) => `Castable can't remove ${p.name} itself: remove it as you would any app.`),
  ];
  if (keepFirewall && !cleanContents) notes.push("The linked config folder stays so its firewall records can be used for cleanup.");
  return { players, remove, files, notes };
}

export interface UninstallFacts extends ResetFacts {
  receiver: string;
  /** The released `castable` executable; null when run from a clone. */
  cli: string | null;
  port: number | undefined;
  has: (program: string) => boolean;
  /** Whether a firewall is actually enabled; see FirewallFacts in firewall.ts. */
  active?: (program: string) => boolean | undefined;
  recorded?: LinuxFirewallRule[];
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
    if (RELEASE_FOLDER.test(basename(here)) && dirname(f.receiver) === here) {
      folder = here;
      extras = RELEASE_EXTRAS.map((n) => join(here, n)).filter(f.isFile);
    }
  } else {
    notes.push("Run from a clone: the programs stay. Delete the clone yourself when you're done with it.");
  }
  const firewall = undoFirewallPlan({
    os: f.os,
    receiver: f.receiver,
    port: f.port,
    has: f.has,
    ...(f.active ? { active: f.active } : {}),
    ...(f.recorded ? { recorded: f.recorded } : {}),
  });
  if (f.os === "linux" && firewall.length) {
    notes.push("The firewall rules are by port: if another app needs UDP 1900 (another DLNA or UPnP app), allow it again.");
  }
  if (f.os === "linux") notes.push(f.recorded ? TRACKED_FIREWALL_NOTE : LEGACY_FIREWALL_NOTE);
  if (f.os === "win32") notes.push("Network profiles stay unchanged. To review rules from older Windows installs, run `castable firewall -D --legacy` before uninstalling.");
  if (f.os === "darwin") notes.push("Your terminal keeps its Local Network permission (System Settings › Privacy & Security › Local Network).");
  notes.push("The downloaded archive stays: delete it as you would any download.");
  return { firewall, reset: resetPlan(f, false), programs, extras, folder, notes };
}

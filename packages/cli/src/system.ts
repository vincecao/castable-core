// Everything the CLI does to the machine: find or build castable-receiver,
// ask it for players and the settings path, read and write settings, run it.
// The receiver is the source of truth for anything OS-specific.

import { spawn, spawnSync, execFileSync, type ChildProcess } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync, lstatSync, mkdirSync, readdirSync, readFileSync, renameSync, rmdirSync, rmSync, statSync, unlinkSync, utimesSync, writeFileSync } from "node:fs";
import { dirname, join, delimiter, relative, isAbsolute } from "node:path";
import { fileURLToPath } from "node:url";
import { createInterface } from "node:readline";
import { FIREWALL_RULES_DIR, firewalldCommand, firewalldRuleArg, parseRuleKey, ruleKey, staleWindowsRules, ufwRuleArgs, validFirewallZone, WIN_RULES, WINDOWS_OWNED_QUERY, windowsLegacyQuery, type FirewalldStore, type LinuxFirewallRemoval, type LinuxFirewallRule, type WindowsOwnedRule } from "./firewall.ts";
import type { Paths } from "./cleanup.ts";
import { LEDGER_FILE, parseLedger, withInstalled, without, type Installed } from "./players.ts";
import { patchToml, RUNNERS, type PlayerInfo, type Runner, type Settings } from "./wizard.ts";

// Set by build-bin.ts when the CLI is compiled into one executable; unset under tsx.
declare const CASTABLE_STANDALONE: boolean | undefined;
declare const CASTABLE_VERSION: string | undefined;

/** True in the released `castable` executable: no checkout, no cargo, the receiver sits beside it. */
export const standalone = typeof CASTABLE_STANDALONE !== "undefined" && CASTABLE_STANDALONE;
export const version = typeof CASTABLE_VERSION !== "undefined" ? CASTABLE_VERSION : "dev";

/** The one hint shown when no receiver is found: standalone ships it beside castable; a clone builds it. */
export const missingReceiver = standalone
  ? "castable-receiver isn't next to castable. Download the release again and keep both files in one folder."
  : "castable-receiver isn't built yet: run `castable setup` first.";

/** The castable-core checkout this CLI ships in (only meaningful when not standalone). */
export const repoRoot = fileURLToPath(new URL("../../../", import.meta.url));
const EXE = process.platform === "win32" ? ".exe" : "";

/** $CASTABLE_RECEIVER, then the copy beside the executable (standalone) or built in this repo, then the PATH. */
export function findReceiver(): string | null {
  const local = standalone
    ? [join(dirname(process.execPath), `castable-receiver${EXE}`)]
    : [
        join(repoRoot, "target", "release", `castable-receiver${EXE}`),
        join(repoRoot, "target", "debug", `castable-receiver${EXE}`),
      ];
  const candidates = [
    process.env.CASTABLE_RECEIVER,
    ...local,
    ...(process.env.PATH ?? "").split(delimiter).map((d) => join(d, `castable-receiver${EXE}`)),
  ];
  return candidates.find((c): c is string => !!c && existsSync(c)) ?? null;
}

/** The newest modification time among the receiver's sources (crates/, Cargo.toml, Cargo.lock). */
function newestSource(): number {
  let newest = 0;
  const visit = (path: string) => {
    let st;
    try {
      st = statSync(path);
    } catch {
      return;
    }
    if (st.isDirectory()) {
      for (const name of readdirSync(path)) if (name !== "target" && !name.startsWith(".")) visit(join(path, name));
    } else newest = Math.max(newest, st.mtimeMs);
  };
  for (const p of ["crates", "Cargo.toml", "Cargo.lock"]) visit(join(repoRoot, p));
  return newest;
}

/**
 * From a clone: whether `bin` is this checkout's own build (in target/) and
 * older than its Rust source, as after a `git pull`. A stale receiver lacks
 * flags this CLI asks for. Never for a release, $CASTABLE_RECEIVER or the PATH.
 */
export function staleBuild(bin: string): boolean {
  if (standalone) return false;
  const rel = relative(join(repoRoot, "target"), bin);
  if (rel.startsWith("..") || isAbsolute(rel)) return false;
  try {
    return newestSource() > statSync(bin).mtimeMs;
  } catch {
    return false;
  }
}

/**
 * Rebuilds a stale receiver before a terminal command (the screens show it in
 * Prepare instead). Cargo's own output shows; true when the receiver is fresh.
 */
export function freshenReceiver(): boolean {
  const bin = findReceiver();
  if (!bin || !staleBuild(bin) || !hasCargo()) return true;
  console.error("The receiver is older than its source (a pull since it was built): rebuilding it…");
  const r = spawnSync("cargo", ["build", "--release", "-p", "castable-players", "--bin", "castable-receiver"], {
    cwd: repoRoot,
    stdio: "inherit",
    shell: process.platform === "win32",
  });
  if (r.status === 0) markBuilt();
  return r.status === 0;
}

/**
 * After a successful build: cargo leaves the binary alone when nothing it
 * tracks changed, so its time is set to now, or the next run would call it
 * stale again.
 */
function markBuilt(): void {
  const bin = findReceiver();
  if (!bin) return;
  try {
    const now = new Date();
    utimesSync(bin, now, now);
  } catch {
    // read-only: it's rebuilt (a no-op) next time too
  }
}

export function hasCargo(): boolean {
  try {
    execFileSync("cargo", ["--version"], { stdio: "ignore" });
    return true;
  } catch {
    return false;
  }
}

/** Builds the receiver in release mode, streaming cargo's output lines. */
export function buildReceiver(onLine: (line: string) => void): Promise<boolean> {
  return new Promise((resolve) => {
    const cargo = spawn("cargo", ["build", "--release", "-p", "castable-players", "--bin", "castable-receiver"], {
      cwd: repoRoot,
      shell: process.platform === "win32",
    });
    for (const stream of [cargo.stdout, cargo.stderr]) {
      createInterface({ input: stream }).on("line", onLine);
    }
    cargo.on("error", () => resolve(false));
    cargo.on("close", (code) => {
      if (code === 0) markBuilt();
      resolve(code === 0);
    });
  });
}

/** Whether `name` is a program on the PATH (with Windows' .exe/.cmd endings). */
export function onPath(name: string): boolean {
  const endings = process.platform === "win32" ? (process.env.PATHEXT ?? ".EXE;.CMD;.BAT").split(";") : [""];
  return (process.env.PATH ?? "")
    .split(delimiter)
    .filter(Boolean)
    .some((dir) => endings.some((end) => existsSync(join(dir, name + end))));
}

/**
 * Whether a Linux firewall is actually enabled, when that can be told.
 * `ufw status` prints "Status: active" / "Status: inactive";
 * `firewall-cmd --state` prints "running" / "not running" — and exits
 * non-zero when not running, so spawnSync, not execFileSync. Undefined when
 * the check can't run (no permission, no daemon to ask): the planner then
 * falls back to what's installed instead of guessing.
 */
export function firewallActive(program: string): boolean | undefined {
  if (program !== "ufw" && program !== "firewall-cmd") return undefined;
  const [args, active, inactive]: [string[], RegExp, RegExp] =
    program === "ufw"
      ? [["status"], /^Status:\s*active\b/m, /^Status:\s*inactive\b/m]
      : [["--state"], /^running$/, /^not running$/];
  const probe = (command: string, args: string[]) => spawnSync(command, args, {
    encoding: "utf8", timeout: 10_000, stdio: ["ignore", "pipe", "ignore"],
    env: { ...process.env, LC_ALL: "C" },
  });
  const direct = probe(program, args);
  const result = program === "ufw" && !direct.error && direct.status !== 0
    ? probe("sudo", ["-n", "ufw", "status"])
    : direct;
  const out = (result.stdout ?? "").trim();
  if (result.status === 0 && active.test(out)) return true;
  if (inactive.test(out)) return false;
  return undefined;
}

/** Queries must complete before a rule can be claimed. Allow sudo to prompt. */
function queryFirewall(args: string[]): { status: number; output: string } {
  const result = spawnSync("sudo", ["env", "LC_ALL=C", ...args], {
    encoding: "utf8", timeout: 60_000, stdio: ["inherit", "pipe", "inherit"],
  });
  if (result.error || result.status === null) throw new Error(`Could not query ${args[0]}: ${result.error?.message ?? "no exit status"}.`);
  return { status: result.status, output: result.stdout.trim() };
}

export function firewalldZone(offline = false): string {
  const result = queryFirewall([offline ? "firewall-offline-cmd" : "firewall-cmd", "--get-default-zone"]);
  if (result.status !== 0 || !validFirewallZone(result.output)) throw new Error("Could not determine the firewalld default zone.");
  return result.output;
}

export function firewallRuleExists(rule: LinuxFirewallRule | LinuxFirewallRemoval, store: FirewalldStore = "permanent"): boolean {
  if (rule.backend === "ufw") {
    const result = queryFirewall(["ufw", "show", "added"]);
    if (result.status !== 0) throw new Error("Could not inspect existing UFW rules.");
    const args = ufwRuleArgs(rule).join(" ");
    const [port, protocol] = args.split("/");
    return result.output.split(/\r?\n/).some((line) => {
      const command = line.trim().split(/\s+comment\s+/, 1)[0]?.replace(/^ufw allow in /, "ufw allow ");
      if (command === `ufw allow ${args}`) return true;
      if (rule.cidr) {
        // ufw can print a single host without its /32.
        return rule.cidr.endsWith("/32") && command === `ufw allow ${args.replace("/32 ", " ")}`;
      }
      return command === `ufw allow from any to any port ${port} proto ${protocol}`;
    });
  }
  const query = firewalldRuleArg("query", rule);
  const result = queryFirewall([...firewalldCommand(store), `--zone=${rule.zone}`, query]);
  if (result.status === 0 && result.output === "yes") return true;
  if (result.status === 1 && result.output === "no") return false;
  throw new Error("Could not inspect the existing firewalld rule.");
}

/** The package managers the wizard can run on this computer. */
export const availableRunners = (): Runner[] => (Object.keys(RUNNERS) as Runner[]).filter(onPath);

/** How an install ended: `reason` says how, when it failed. */
export interface InstallResult {
  ok: boolean;
  reason?: string | undefined;
}

export interface Install {
  /** Settles once, on any ending: exit 0, another exit, a signal, or a failure to start it. */
  done: Promise<InstallResult>;
  /** Stops it (Esc on the install screen). Does nothing once it has exited. */
  stop: () => void;
}

/**
 * Runs a player's install command from players.toml (brew or winget; see
 * runnableInstall), streaming its output lines. Never asks anything: stdin is
 * closed and winget is told to accept its agreements. brew neither updates
 * itself nor upgrades other packages first, so it installs only what's asked.
 */
/**
 * Runs a package manager command (brew or winget, never through a shell),
 * streaming its output lines: a player's install, or its removal.
 */
export function runPackage(command: string, onLine: (line: string) => void): Install {
  const [program = "", ...args] = command.split(/\s+/);
  if (program === "winget") {
    // Never stop to ask: there is no one to answer under the screens.
    args.push(...(args[0] === "install" ? ["--accept-package-agreements"] : []), "--accept-source-agreements");
  }
  let child: ChildProcess | null = null;
  const done = new Promise<InstallResult>((resolve) => {
    let settled = false;
    const finish = (result: InstallResult) => {
      if (!settled) resolve(result);
      settled = true;
    };
    const cannotStart = (e: unknown) => {
      const message = e instanceof Error ? e.message : String(e);
      onLine(`${program}: ${message}`);
      finish({ ok: false, reason: `couldn't start ${program}: ${message}` });
    };
    try {
      child = spawn(program, args, {
        stdio: ["ignore", "pipe", "pipe"],
        env: {
          ...process.env,
          NONINTERACTIVE: "1",
          HOMEBREW_NO_ENV_HINTS: "1",
          HOMEBREW_NO_AUTO_UPDATE: "1",
          HOMEBREW_NO_INSTALL_UPGRADE: "1",
        },
        // No shell, even on Windows (winget is a real executable): the command comes from a
        // players.toml, and a shell would run anything after a `&` or `|` in it.
      });
    } catch (e) {
      return cannotStart(e);
    }
    // Progress bars redraw with \r and no newline: split on both so the screen keeps moving.
    for (const stream of [child.stdout, child.stderr]) {
      stream?.setEncoding("utf8");
      stream?.on("data", (chunk: string) => chunk.split(/[\r\n]+/).forEach((l) => l.trim() && onLine(l)));
      stream?.on("error", () => {});
    }
    child.on("error", cannotStart);
    // "exit", not "close": a process the installer leaves running in the background can keep
    // its output pipes open, and "close" would then never come.
    child.on("exit", (code, signal) =>
      finish(
        code === 0
          ? { ok: true }
          : { ok: false, reason: signal ? `stopped (${signal})` : `exited with ${code ?? "an unknown code"}` },
      ),
    );
  });
  const stop = () => {
    const c = child as ChildProcess | null;
    if (!c || c.exitCode !== null || c.signalCode !== null) return;
    c.kill(process.platform === "win32" ? undefined : "SIGINT");
    setTimeout(() => c.exitCode === null && c.signalCode === null && c.kill("SIGKILL"), 3000).unref();
  };
  return { done, stop };
}

const ask = (bin: string, args: string[]) => execFileSync(bin, args, { encoding: "utf8" }).trim();

export const listPlayers = (bin: string): PlayerInfo[] => JSON.parse(ask(bin, ["--players", "--json"])) as PlayerInfo[];
export const settingsPath = (bin: string): string => ask(bin, ["--print-config-path"]);

/** Older receivers may not have this read-only flag. The planner then uses local fallback ranges. */
export function lanSubnets(bin: string): string[] {
  try {
    return execFileSync(bin, ["--print-lan-subnets"], {
      encoding: "utf8", stdio: ["ignore", "pipe", "ignore"],
    }).trim().split(/\r?\n/);
  } catch {
    return [];
  }
}

/** Reads the keys the wizard writes; the receiver itself validates the file. */
export function readSettings(path: string): Partial<Settings> {
  if (!existsSync(path)) return {};
  const out: Partial<Settings> = {};
  for (const line of readFileSync(path, "utf8").split(/\r?\n/)) {
    const m = /^\s*(\w+)\s*=\s*(.+?)\s*$/.exec(line);
    if (!m) continue;
    const [, key, raw] = m as unknown as [string, string, string];
    // A quoted string, then maybe a comment (`player = "mpv"   # ...`); else a bare value before any comment.
    const quoted = /^"((?:[^"\\]|\\.)*)"/.exec(raw);
    const value = quoted ? (JSON.parse(`"${quoted[1]}"`) as string) : (raw.split("#")[0] ?? "").trim();
    if (key === "name" || key === "player") out[key] = value;
    if (key === "port") out.port = Number(value);
    if (key === "log" && (value === "pretty" || value === "json")) out.log = value;
  }
  return out;
}

export function writeSettings(path: string, toml: string): void {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, toml);
}

/** The name a fresh install shows, as the receiver works it out (castable_net::profile). */
export const defaultName = (bin: string): string => ask(bin, ["--print-default-name"]);

/**
 * Starts the receiver with its JSON log on stdout, one line per callback, and
 * its stdin open for player keys (`--control stdin`; see sendKey).
 */
export function startReceiver(bin: string, config: string, onLine: (line: string) => void): ChildProcess {
  // Progress (position, duration) is logged at trace; the status screen wants it.
  const env = { ...process.env, RUST_LOG: process.env.RUST_LOG ?? "info,castable_net::actor=trace" };
  const child = spawn(bin, ["--config", config, "--log", "json", "--control", "stdin"], {
    stdio: ["pipe", "pipe", "pipe"],
    env,
  });
  createInterface({ input: child.stdout! }).on("line", onLine);
  createInterface({ input: child.stderr! }).on("line", (l) =>
    onLine(JSON.stringify({ level: "ERROR", message: l })),
  );
  return child;
}

/**
 * The player keys the receiver understands (castable-core `keys.rs`): the same
 * table as the apps' screens, so a key does the same thing everywhere.
 */
export type PlayerKey =
  | "play-pause"
  | "seek-back"
  | "seek-forward"
  | "step-back"
  | "step-forward"
  | "jump-back"
  | "jump-forward"
  | "volume-up"
  | "volume-down"
  | "mute"
  | "slower"
  | "faster"
  | "back"
  | "reopen";

/** Presses a player key on the running receiver; it acts on what it shows now. */
export function sendKey(child: ChildProcess, key: PlayerKey): void {
  if (child.stdin?.writable) child.stdin.write(`${key}\n`);
}

/** Renames the running receiver; it saves the name and logs `renamed` (or `rename refused`). */
export function sendRename(child: ChildProcess, name: string): void {
  if (child.stdin?.writable) child.stdin.write(`rename ${name.replace(/[\r\n]+/g, " ")}\n`);
}

/** Opens a file in its default app (a text editor or viewer). False if that can't start. */
export function openFile(path: string): boolean {
  const [cmd, args] =
    process.platform === "darwin"
      ? ["open", [path]]
      : process.platform === "win32"
        ? ["cmd", ["/c", "start", "", path]]
        : ["xdg-open", [path]];
  try {
    spawn(cmd, args as string[], { stdio: "ignore", detached: true }).on("error", () => {}).unref();
    return true;
  } catch {
    return false;
  }
}

/** Writes a report (the receiver gathers it; see `castable-receiver --report`) into `dir`; returns its path. */
export function writeReport(bin: string, dir: string): string {
  const stamp = new Date().toISOString().replace(/[:.]/g, "-").slice(0, 19);
  return ask(bin, ["--report", join(dir, `castable-report-${stamp}.md`)]);
}

/**
 * Stops the receiver so it says goodbye on the network (SSDP byebye) and
 * closes its player: closing its control input asks it to stop, on every
 * platform (Windows has no Ctrl-C to send; a kill there skips the goodbye).
 * If it hasn't stopped in 3 s, it's interrupted, then killed.
 */
export function stopReceiver(child: ChildProcess): void {
  if (child.exitCode !== null) return;
  child.stdin?.end();
  const force = setTimeout(() => child.kill(process.platform === "win32" ? undefined : "SIGINT"), 3000);
  child.once("exit", () => clearTimeout(force));
}

/**
 * Windows only: the network profiles and castable-receiver's firewall rules,
 * as lines for `windowsWarnings` (help.ts). Empty when PowerShell can't tell.
 */
export function windowsNetworkLines(): string[] {
  if (process.platform !== "win32") return [];
  const script = [
    "$ErrorActionPreference = 'SilentlyContinue'",
    'Get-NetConnectionProfile | ForEach-Object { "profile $($_.InterfaceAlias)=$($_.NetworkCategory)" }',
    `${WIN_RULES} |`,
    '  ForEach-Object { "rule $($_.Action) $($_.Enabled) $($_.Profile)" }',
  ].join("\n");
  try {
    const out = execFileSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script], {
      encoding: "utf8",
      timeout: 20_000,
      stdio: ["ignore", "pipe", "ignore"],
      windowsHide: true,
    });
    return out.split(/\r?\n/).filter(Boolean);
  } catch {
    return [];
  }
}

/** Run a read-only PowerShell query that prints JSON rows with these string fields. */
function windowsRows<K extends string>(query: string, keys: readonly K[]): Record<K, string>[] {
  const script = `$ErrorActionPreference = 'Stop'; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; ${query}`;
  const text = execFileSync("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script], {
    encoding: "utf8", timeout: 20_000, windowsHide: true,
  });
  const rows: unknown = JSON.parse(text);
  if (!Array.isArray(rows) || !rows.every((row): row is Record<K, string> => keys.every((key) => typeof row?.[key] === "string"))) {
    throw new Error("Could not read the matching Windows firewall rules.");
  }
  return rows;
}

export function windowsLegacyFirewallRules(receiver: string): { Name: string; DisplayName: string }[] {
  return windowsRows(windowsLegacyQuery(receiver), ["Name", "DisplayName"]);
}

/** Local rules this command named, for copies of Castable whose executable no longer exists. */
export function windowsStaleFirewallRules(): WindowsOwnedRule[] {
  return staleWindowsRules(windowsRows(WINDOWS_OWNED_QUERY, ["Name", "DisplayName", "Program"]), existsSync);
}

/** The saved port, if the receiver can say where settings are. */
export function savedPort(bin: string | null): number | undefined {
  try {
    return bin ? readSettings(settingsPath(bin)).port : undefined;
  } catch {
    return undefined;
  }
}

/**
 * Every file and folder Castable keeps on this OS, from the receiver. Null
 * when it can't say: a receiver older than `--print-paths` (a stale build in a
 * clone, an old copy on the PATH or in $CASTABLE_RECEIVER).
 */
export function receiverPaths(bin: string): Paths | null {
  try {
    return JSON.parse(ask(bin, ["--print-paths"])) as Paths;
  } catch {
    return null;
  }
}

export const listDir = (dir: string): string[] => {
  try {
    return readdirSync(dir);
  } catch {
    return [];
  }
};

/** Whether this user owns `path` (always true on Windows, which has no uid here). */
export function ownedByMe(path: string): boolean {
  if (typeof process.getuid !== "function") return true;
  try {
    return lstatSync(path).uid === process.getuid();
  } catch {
    return false;
  }
}

/** Whether `path` is a file, not a folder (a directory-valued $CASTABLE_CONFIG is not). */
export function isFile(path: string): boolean {
  try {
    return statSync(path).isFile();
  } catch {
    return false;
  }
}

/** Checks the path itself so recursive cleanup never follows a config directory symlink. */
export function isDirectory(path: string): boolean {
  try {
    return lstatSync(path).isDirectory();
  } catch {
    return false;
  }
}

/** Removes only a file or symlink, including after a path changed since planning. */
export function removeFile(path: string): string | null {
  try {
    unlinkSync(path);
    return null;
  } catch (e) {
    return (e as NodeJS.ErrnoException).code === "ENOENT" ? null : String(e);
  }
}

/**
 * Deletes a file or folder. With `sudo` (the programs only), retries as root
 * on Unix when the folder isn't ours to write (say, /usr/local/bin).
 * The error message, or null when it's gone.
 */
export function removePath(path: string, sudo = false): string | null {
  try {
    rmSync(path, { recursive: true, force: true });
    return null;
  } catch (e) {
    const code = (e as NodeJS.ErrnoException).code;
    if (sudo && process.platform !== "win32" && (code === "EACCES" || code === "EPERM")) {
      const r = spawnSync("sudo", ["rm", "-rf", "--", path], { stdio: "inherit" });
      if (r.status === 0) return null;
    }
    return code === "EBUSY" || code === "EPERM" ? `${code}: in use? Quit \`castable start\` and the player, then try again` : String(e);
  }
}

/** Removes a folder only if it's empty. */
export function removeIfEmpty(dir: string): void {
  try {
    rmdirSync(dir);
  } catch {
    // not empty, or already gone: leave it
  }
}

/**
 * Windows can't delete a running .exe, so a detached cmd waits for castable
 * to exit, then deletes the programs and the folder (if it's then empty).
 */
export function removeAfterExit(programs: string[], folder: string | null): void {
  const q = (p: string) => `"${p}"`;
  const script = [
    "ping -n 3 127.0.0.1 >nul",
    `del /f /q ${programs.map(q).join(" ")}`,
    ...(folder ? [`rmdir ${q(folder)}`] : []),
  ].join(" & ");
  spawn("cmd.exe", ["/d", "/s", "/c", `"${script}"`], {
    detached: true,
    stdio: "ignore",
    windowsHide: true,
    windowsVerbatimArguments: true,
  }).unref();
}

/** Installs a player: the one install path for setup's `i` and `castable players install`. */
export const installPlayer = runPackage;

/** Castable's own folder (settings, logs, the ledger), from the receiver. */
export function castableDir(bin: string): string {
  return receiverPaths(bin)?.configDir ?? dirname(settingsPath(bin));
}

const firewallRulesDir = (bin: string) => join(castableDir(bin), FIREWALL_RULES_DIR);

export function readFirewallRules(bin: string): LinuxFirewallRule[] | undefined {
  try {
    return readdirSync(firewallRulesDir(bin)).flatMap((name) => {
      const rule = parseRuleKey(name);
      return rule ? [rule] : [];
    });
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined;
    throw error;
  }
}

/** Prepare the ledger write before changing the firewall, but claim only confirmed additions. */
export function prepareFirewallRule(bin: string, rule: LinuxFirewallRule): (applied: boolean) => void {
  const dir = firewallRulesDir(bin);
  mkdirSync(dir, { recursive: true });
  const key = ruleKey(rule);
  const pending = join(dir, `.${key}.${randomUUID()}.pending`);
  writeFileSync(pending, "", { flag: "wx" });
  return (applied) => {
    if (applied) renameSync(pending, join(dir, key));
    else unlinkSync(pending);
  };
}

export function forgetFirewallRules(bin: string, rules: readonly LinuxFirewallRule[]): string[] {
  if (!rules.length) return [];
  const dir = firewallRulesDir(bin);
  const problems = rules.flatMap((rule) => {
    const error = removeFile(join(dir, ruleKey(rule)));
    return error ? [`Could not clear firewall record (${error}).`] : [];
  });
  return problems;
}

const PENDING_RULE = /^\.(.+)\.[0-9a-f-]{36}\.pending$/;

/**
 * Adds that started but never confirmed: the process ended between the firewall command and
 * the record, so the rule may or may not exist. Never owned until the person says so.
 */
export function readPendingFirewallRules(bin: string): LinuxFirewallRule[] {
  try {
    const seen = new Map<string, LinuxFirewallRule>();
    for (const name of readdirSync(firewallRulesDir(bin))) {
      const rule = parseRuleKey(PENDING_RULE.exec(name)?.[1] ?? "");
      if (rule) seen.set(ruleKey(rule), rule);
    }
    return [...seen.values()];
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return [];
    throw error;
  }
}

/** Drop every pending add once the person has decided what to do about it. */
export function forgetPendingFirewallRules(bin: string): string[] {
  const dir = firewallRulesDir(bin);
  try {
    return readdirSync(dir).flatMap((name) => {
      if (!PENDING_RULE.test(name)) return [];
      const error = removeFile(join(dir, name));
      return error ? [`Could not clear a pending firewall record (${error}).`] : [];
    });
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return [];
    throw error;
  }
}

const ledgerPath = (bin: string) => join(castableDir(bin), LEDGER_FILE);

/** The players Castable installed on this computer. */
export function readLedger(bin: string): Installed[] {
  try {
    return parseLedger(readFileSync(ledgerPath(bin), "utf8"));
  } catch {
    return [];
  }
}

export function writeLedger(bin: string, ledger: Installed[]): void {
  const path = ledgerPath(bin);
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, `${JSON.stringify(ledger, null, 2)}\n`);
}

/** Records that Castable installed `name` with `install`, so `players -D` and reset can take it back. */
export const recordInstalled = (bin: string, name: string, install: string): void =>
  writeLedger(bin, withInstalled(readLedger(bin), { name, install, at: new Date().toISOString() }));

export const forgetInstalled = (bin: string, name: string): void => writeLedger(bin, without(readLedger(bin), name));

/** Sets some settings, keeping every other line of config.toml (comments, font...). */
export function updateSettings(bin: string, patch: Partial<Settings>): void {
  const path = settingsPath(bin);
  writeSettings(path, patchToml(existsSync(path) ? readFileSync(path, "utf8") : null, patch));
}

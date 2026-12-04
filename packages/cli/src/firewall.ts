// `castable firewall` and its undo: pure plans with the receiver's real path and port.

import { createHash } from "node:crypto";
import { isIPv4 } from "node:net";
import { win32 } from "node:path";
import type { Os } from "./help.ts";

export interface FirewallFacts {
  os: Os;
  receiver: string;
  /** The saved port: undefined for the default (49494), 0 for "a free one each time". */
  port: number | undefined;
  /** IPv4 CIDRs from the receiver's LAN interface scan. Empty when unavailable. */
  lanSubnets?: readonly string[];
  /** Whether a program is on the PATH (ufw, firewall-cmd). */
  has: (program: string) => boolean;
  /**
   * Whether a firewall is actually enabled (`ufw status`, `firewall-cmd
   * --state`): true on, false off, undefined when the check couldn't run.
   * Optional: without it, what's installed is what's planned, as before.
   */
  active?: (program: string) => boolean | undefined;
}

type MediaRule = { port: number; cidr?: string };
type UfwRule = MediaRule & { backend: "ufw"; zone?: never; scope?: never };
type FirewalldTarget = MediaRule & { backend: "firewalld"; zone: string };

export type FirewalldStore = "permanent" | "runtime" | "offline";
/** The stores a record can own; `offline` only removes. */
export type FirewalldScope = Exclude<FirewalldStore, "offline">;
/** A record without a scope (older releases) covers both stores. */
type FirewalldRule = FirewalldTarget & { scope?: FirewalldScope };

/** Saved rules have a backend-specific identity. Port zero identifies SSDP. */
export type LinuxFirewallRule = UfwRule | FirewalldRule;

type FirewalldRemoval = FirewalldTarget & { readonly store: FirewalldStore; readonly legacySsdpPort?: true };
export type LinuxFirewallRemoval = UfwRule | FirewalldRemoval;

export function firewalldCommand(store: FirewalldStore): string[] {
  switch (store) {
    case "permanent": return ["firewall-cmd", "--permanent"];
    case "runtime": return ["firewall-cmd"];
    case "offline": return ["firewall-offline-cmd"];
  }
}

/** The CLI resolves the firewalld zone before execution. */
type LinuxFirewallTarget = { port: number; cidr: string } & (
  | { backend: "ufw" }
  | { backend: "firewalld"; scope: FirewalldScope }
);

/** firewalld is changed one store at a time: saved configuration first, then the running one. */
const FIREWALLD_ADD_STORES: readonly FirewalldScope[] = ["permanent", "runtime"];

// The IPv4 peer ranges SSDP answers, excluding loopback.
const FALLBACK_SUBNETS = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16", "100.64.0.0/10"];

function validSubnet(cidr: string): boolean {
  const parts = /^([0-9.]+)\/([1-9]|[12][0-9]|3[0-2])$/.exec(cidr);
  return parts !== null && isIPv4(parts[1]!);
}

export const FIREWALL_RULES_DIR = "firewall-rules";
export const LEGACY_FIREWALL_NOTE = "No recorded rules. To review matching older rules separately, run `castable firewall -D --legacy`.";
export const TRACKED_FIREWALL_NOTE = "Cleanup covers recorded rules. To review matching older rules separately, run `castable firewall -D --legacy`.";

export const validFirewallZone = (zone: string) => /^[A-Za-z0-9_][A-Za-z0-9_-]*$/.test(zone);

export function ruleKey(rule: LinuxFirewallRule): string {
  const key = rule.backend === "firewalld"
    ? `firewalld-${rule.scope ? `${rule.scope}-` : ""}${rule.port}-${rule.zone}`
    : `ufw-${rule.port}`;
  // Older versions ignore v2 records rather than misreading them as bare-port rules.
  return rule.cidr ? `v2-${key}@${rule.cidr.replace("/", "-")}` : key;
}

export function parseRuleKey(key: string): LinuxFirewallRule | null {
  if (key.startsWith("v2-")) {
    const parts = /^v2-([^@]+)@([0-9.]+)-([0-9]+)$/.exec(key);
    if (!parts) return null;
    const cidr = `${parts[2]}/${parts[3]}`;
    const rule = parseLegacyRuleKey(parts[1]!);
    return rule && validSubnet(cidr) ? { ...rule, cidr } : null;
  }
  return parseLegacyRuleKey(key);
}

function parseLegacyRuleKey(key: string): LinuxFirewallRule | null {
  const match = /^(ufw|firewalld)-(?:(permanent|runtime)-)?(0|[1-9][0-9]{0,4})(?:-(.+))?$/.exec(key);
  if (!match) return null;
  const [, backend, scope, value, zone] = match;
  const port = Number(value);
  if (port > 65535) return null;
  if (backend === "ufw" && zone === undefined && scope === undefined) return { backend, port };
  if (backend === "firewalld" && zone && validFirewallZone(zone)) {
    return { backend, port, zone, ...(scope ? { scope: scope as FirewalldScope } : {}) };
  }
  return null;
}

function mediaPort(port: number) {
  return port ? { number: port, protocol: "tcp" } : { number: 1900, protocol: "udp" };
}

export function ufwRuleArgs({ port, cidr }: MediaRule): string[] {
  const media = mediaPort(port);
  return cidr
    ? ["from", cidr, "to", "any", "port", String(media.number), "proto", media.protocol]
    : [`${media.number}/${media.protocol}`];
}

export function firewalldRuleArg(action: "add" | "query" | "remove", { port, cidr, legacySsdpPort }: MediaRule & { legacySsdpPort?: true }): string {
  const media = mediaPort(port);
  if (cidr) return `--${action}-rich-rule=rule family="ipv4" source address="${cidr}" port port="${media.number}" protocol="${media.protocol}" accept`;
  return port || legacySsdpPort ? `--${action}-port=${media.number}/${media.protocol}` : `--${action}-service=ssdp`;
}

/** One command to run, with what it does in plain words. */
export interface Step {
  say: string;
  program: string;
  args: string[];
  /** Unencoded elevated commands shown before consent. */
  preview?: readonly string[];
  linux?: { readonly kind: "add"; readonly target: LinuxFirewallTarget }
    | { readonly kind: "remove"; readonly target: LinuxFirewallRemoval };
}

export interface Plan {
  steps: Step[];
  /** Said after the steps run: what's left to the person. */
  notes: string[];
  /** Validated interface CIDRs only; absent when planning fallback rules. */
  detectedSubnets?: ReadonlySet<string>;
}

/** PowerShell reads all of these as single quotes; doubling one inside '...' keeps it literal. */
const PS_SINGLE_QUOTES = /['\u2018\u2019\u201A\u201B]/g;

/** A PowerShell string literal. */
const psQuote = (s: string) => `'${s.replace(PS_SINGLE_QUOTES, "$&$&")}'`;

/** What `-EncodedCommand` takes: the script in UTF-16LE, base64. */
export const encodePs = (script: string) => Buffer.from(script, "utf16le").toString("base64");

/** Quote each argument for POSIX shells. Windows previews show PowerShell directly. */
export const shellLine = (step: Step): string =>
  [step.program, ...step.args].map((arg) => /^[\w%+,./:@=-]+$/.test(arg) ? arg : `'${arg.replaceAll("'", "'\\''")}'`).join(" ");

/** Exit codes of the Windows step. */
export const WIN_DECLINED = 2;

/** Every Windows Firewall rule for castable-receiver.exe, any copy (help.ts / system.ts read them too). */
export const WIN_RULES = "Get-NetFirewallApplicationFilter | Where-Object Program -like '*castable-receiver.exe' | Get-NetFirewallRule";
type WindowsRules = { readonly path: string; readonly ssdp: string; readonly http: string };

/** Rule IDs are per executable path, so two copies of Castable keep independent rules. */
function windowsRules(receiver: string): WindowsRules {
  const path = win32.resolve(receiver);
  const suffix = createHash("sha256").update(path.toLowerCase()).digest("hex").slice(0, 24);
  return { path, ssdp: `Castable.DLNA.SSDP.${suffix}`, http: `Castable.DLNA.HTTP.${suffix}` };
}

function removeWindowsRules({ ssdp, http }: WindowsRules): string {
  return `Get-NetFirewallRule -PolicyStore PersistentStore -Name ${psQuote(ssdp)},${psQuote(http)} -ErrorAction SilentlyContinue | Remove-NetFirewallRule`;
}

/** Runs `body` as administrator (one UAC prompt); exit 0 done, 1 failed, WIN_DECLINED when the prompt is declined. */
function windowsElevated(say: string, body: string[]): Step {
  const admin = ["$ErrorActionPreference = 'Stop'", "try {", ...body.map((l) => `  ${l}`), "  exit 0", "} catch { exit 1 }"].join("\n");
  const outer = [
    "try {",
    `  $p = Start-Process powershell.exe -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile','-NonInteractive','-EncodedCommand','${encodePs(admin)}'`,
    "  exit $p.ExitCode",
    `} catch { exit ${WIN_DECLINED} }`,
  ].join("\n");
  return { say, program: "powershell.exe", args: ["-NoProfile", "-NonInteractive", "-EncodedCommand", encodePs(outer)], preview: body };
}

/** Only these media-listener rules belong to this command; leave admin policy alone. */
export function windowsAdminLines(receiver: string, port: number | undefined): string[] {
  const rules = windowsRules(receiver);
  const scope = `-Direction Inbound -Action Allow -Profile Private -RemoteAddress LocalSubnet -Program ${psQuote(rules.path)}`;
  return [
    removeWindowsRules(rules),
    `New-NetFirewallRule -Name ${psQuote(rules.ssdp)} -DisplayName 'Castable DLNA discovery' -Protocol UDP -LocalPort 1900 ${scope} | Out-Null`,
    ...(port === 0 ? [] : [
      `New-NetFirewallRule -Name ${psQuote(rules.http)} -DisplayName 'Castable DLNA control' -Protocol TCP -LocalPort ${port ?? 49494} ${scope} | Out-Null`,
    ]),
  ];
}

function windows(f: FirewallFacts): Plan {
  return {
    steps: [
      windowsElevated(
        "Allowing Castable DLNA on directly connected Private networks (Windows asks for permission)",
        windowsAdminLines(f.receiver, f.port),
      ),
    ],
    notes: [
      ...(f.port === 0 ? ["Only SSDP was allowed. Pick a fixed TCP port in Castable setup before adding an inbound TCP rule."] : []),
      "Review legacy Castable rules separately. This command does not remove pre-existing Allow or Block rules.",
      "Another firewall or antivirus (Norton, McAfee, Kaspersky, ESET...) needs castable-receiver allowed in its own settings too.",
    ],
  };
}

const SOCKETFILTERFW = "/usr/libexec/ApplicationFirewall/socketfilterfw";

function macos(f: FirewallFacts): Plan {
  return {
    steps: [
      { say: "Adding castable-receiver to the macOS firewall", program: "sudo", args: [SOCKETFILTERFW, "--add", f.receiver] },
      { say: "Allowing it incoming connections", program: "sudo", args: [SOCKETFILTERFW, "--unblockapp", f.receiver] },
    ],
    notes: [
      '"Block all incoming connections" (System Settings › Network › Firewall › Options) must be off.',
      "macOS 15 and later: let your terminal app find devices on the local network (System Settings › Privacy & Security › Local Network).",
    ],
  };
}

/** Prefer a confirmed active Linux firewall, then an installed one whose status is unknown. */
function linuxFirewall(f: Pick<FirewallFacts, "has" | "active">) {
  const programs = { ufw: "ufw", firewalld: "firewall-cmd" } as const;
  const backends: LinuxFirewallTarget["backend"][] = ["ufw", "firewalld"];
  const installed = backends.filter((backend) => f.has(programs[backend]));
  const status = installed.map((backend) => ({ backend, active: f.active?.(programs[backend]) }));
  const off = status.filter((item) => item.active === false).map((item) => item.backend);
  const unknown = status.filter((item) => item.active === undefined).map((item) => item.backend);
  const which = status.find((item) => item.active === true)?.backend ?? unknown[0];
  return { which, installed, off, unknown };
}

function linuxPorts(port: number | undefined): number[] {
  return port === 0 ? [0] : [0, port ?? 49494];
}

function linux(f: FirewallFacts): Plan {
  const { which, installed, off, unknown } = linuxFirewall(f);
  if (!which) {
    const offText = `${off.join(" and ")} ${off.length > 1 ? "are" : "is"} installed but not running`;
    const port = f.port === 0 ? "(your port)" : f.port ?? 49494;
    return {
      steps: [],
      notes: installed.length
        ? [`${offText}, so no rules were added. If a different firewall is blocking Castable, check its settings.`]
        : [`No ufw or firewalld here. If another firewall is on, allow UDP 1900 and TCP ${port} only from the trusted LAN; with none, there's nothing to allow.`],
    };
  }

  const notes = [];
  if (f.port === 0) {
    notes.push('Your port changes every run ("a free one each time"), so these rules only cover UDP 1900. Pick 49494 in `castable setup`, then run `castable firewall` again.');
  }
  if (f.active && unknown.includes(which)) {
    notes.push(`Couldn't verify that ${which} is running. If discovery is still blocked, check its status.`);
  }
  const detectedSubnets = new Set(f.lanSubnets?.filter(validSubnet));
  const subnets = detectedSubnets.size ? [...detectedSubnets] : FALLBACK_SUBNETS;
  notes.push(`Scope: LAN IPv4 source ranges${detectedSubnets.size ? "" : " (private and local fallback; no LAN subnet detected)"}: ${subnets.join(", ")}.`);
  notes.push("Continue only on a trusted network. Other firewall rules or zone policies can still allow access.");

  const steps = linuxPorts(f.port).flatMap((port) => subnets.flatMap((cidr): Step[] => {
    const { number, protocol } = mediaPort(port);
    const what = `${protocol.toUpperCase()} ${number} from ${cidr}`;
    const rule = { port, cidr };
    if (which === "ufw") return [{
      say: `Allowing ${what} in ufw`,
      program: "sudo",
      args: ["ufw", "allow", ...ufwRuleArgs(rule)],
      linux: { kind: "add", target: { backend: "ufw", ...rule } },
    }];
    // No reload: it would replace runtime-only administrator rules.
    return FIREWALLD_ADD_STORES.map((scope): Step => ({
      say: `Allowing ${what} in firewalld (${scope === "permanent" ? "saved configuration" : "running configuration"})`,
      program: "sudo",
      args: [...firewalldCommand(scope), firewalldRuleArg("add", rule)],
      linux: { kind: "add", target: { backend: "firewalld", ...rule, scope } },
    }));
  }));
  return { steps, notes, ...(detectedSubnets.size ? { detectedSubnets } : {}) };
}

export function firewallPlan(f: FirewallFacts): Plan {
  return { win32: windows, darwin: macos, linux }[f.os](f);
}

export type FirewallUndo =
  | { readonly os: "win32" | "darwin"; readonly receiver: string }
  | { readonly os: "linux"; readonly rules: readonly LinuxFirewallRule[]; readonly offline: boolean };

export function undoFirewallPlan(f: FirewallUndo): Step[] {
  switch (f.os) {
    case "win32":
      return [windowsElevated("Removing Castable's Windows Firewall rules (Windows asks for permission)", [removeWindowsRules(windowsRules(f.receiver))])];
    case "darwin":
      return [{ say: "Removing castable-receiver from the macOS firewall", program: "sudo", args: [SOCKETFILTERFW, "--remove", f.receiver] }];
    case "linux":
      return linuxRemovalTargets(f.rules, f.offline).map(linuxRemovalStep);
  }
}

/** Scoped to this exact executable in the local policy store. */
function windowsLegacyRules(receiver: string): string {
  const { path, ssdp, http } = windowsRules(receiver);
  return "Get-NetFirewallApplicationFilter -PolicyStore PersistentStore | " +
    `Where-Object { [Environment]::ExpandEnvironmentVariables($_.Program) -eq ${psQuote(path)} } | ` +
    `Get-NetFirewallRule | Where-Object { $_.Name -notin ${psQuote(ssdp)},${psQuote(http)} }`;
}

export function windowsLegacyQuery(receiver: string): string {
  return `ConvertTo-Json -InputObject @(${windowsLegacyRules(receiver)} | Select-Object Name,DisplayName) -Compress`;
}

export function legacyWindowsFirewallPlan(receiver: string, names: readonly string[]): Step {
  const line = `${windowsLegacyRules(receiver)} | ` +
    `Where-Object { $_.Name -in @(${names.map(psQuote).join(",")}) } | Remove-NetFirewallRule`;
  return windowsElevated("Removing the selected older firewall rules for this executable", [line]);
}

/**
 * Read-only: the local rules this command could have named, with the program each points at.
 * Narrowed by name first, so only a handful of rules are looked up, not every application filter.
 */
export const WINDOWS_OWNED_QUERY =
  "ConvertTo-Json -InputObject @(Get-NetFirewallRule -PolicyStore PersistentStore -Name 'Castable.DLNA.*' -ErrorAction SilentlyContinue | " +
  "ForEach-Object { $rule = $_; $filter = $rule | Get-NetFirewallApplicationFilter; " +
  "[pscustomobject]@{ Name = $rule.Name; DisplayName = $rule.DisplayName; Program = [Environment]::ExpandEnvironmentVariables($filter.Program) } }) -Compress";

export interface WindowsOwnedRule { readonly Name: string; readonly DisplayName: string; readonly Program: string }

/**
 * Rules this command made for a copy of Castable whose executable is gone (moved or deleted).
 * The ID must be the hash of the rule's own program path, so a lookalike name is never picked.
 * A live copy, which keeps its own pair, is never listed.
 */
export function staleWindowsRules(rules: readonly WindowsOwnedRule[], exists: (path: string) => boolean): WindowsOwnedRule[] {
  return rules.filter((rule) => {
    const { ssdp, http } = windowsRules(rule.Program);
    return (rule.Name === ssdp || rule.Name === http) && !exists(rule.Program);
  });
}

export function staleWindowsFirewallPlan(names: readonly string[]): Step {
  const line = `Get-NetFirewallRule -PolicyStore PersistentStore -Name ${names.map(psQuote).join(",")} -ErrorAction SilentlyContinue | Remove-NetFirewallRule`;
  return windowsElevated("Removing Castable's firewall rules for copies that no longer exist (Windows asks for permission)", [line]);
}

/** Candidate wide-open rules have no ownership marker. Only exact matches should be offered. */
export function legacyLinuxRemovalTargets(port: number | undefined, hasUfw: boolean, zone: string | undefined, offline: boolean): LinuxFirewallRemoval[] {
  const ports = linuxPorts(port);
  const targets = linuxRemovalTargets([
    ...(hasUfw ? ports.map((port) => ({ backend: "ufw" as const, port })) : []),
    ...(zone ? ports.map((port) => ({ backend: "firewalld" as const, port, zone })) : []),
  ], offline);
  const udpPorts = targets.flatMap((target): FirewalldRemoval[] =>
    target.backend === "firewalld" && target.port === 0 ? [{ ...target, legacySsdpPort: true }] : []);
  return [...targets, ...udpPorts];
}

/** Replace unrestricted rules and owned rules for source ranges no longer selected. */
export function linuxMigrationPlan(
  recorded: readonly LinuxFirewallRule[], candidates: readonly LinuxFirewallRemoval[], offline: boolean, subnets: ReadonlySet<string> | undefined,
): { steps: Step[]; records: LinuxFirewallRule[] } {
  const records = recorded.filter((rule) => !rule.cidr || (subnets !== undefined && !subnets.has(rule.cidr)));
  const targets = linuxRemovalTargets(records, offline);
  const unique = new Map([...targets, ...candidates].map((target) => [removalKey(target), target]));
  return { steps: [...unique.values()].map(linuxRemovalStep), records };
}

/**
 * What to remove for a record. A firewalld record from an older release has no scope and
 * covers both stores; a scoped one covers only the store it added to, so a rule an
 * administrator already had in the other store stays.
 */
export function linuxRemovalTargets(rules: readonly LinuxFirewallRule[], offline: boolean): LinuxFirewallRemoval[] {
  const seen = new Set<string>();
  return rules.flatMap((rule): LinuxFirewallRemoval[] => {
    if (rule.backend === "ufw") return [rule];
    const stores: readonly FirewalldStore[] = offline
      ? rule.scope === "runtime" ? [] : ["offline"]
      : rule.scope ? [rule.scope] : ["permanent", "runtime"];
    return stores.map((store): FirewalldRemoval => {
      const { scope: _, ...target } = rule;
      return { ...target, store };
    });
  }).filter((target) => {
    const key = removalKey(target);
    return !seen.has(key) && seen.add(key);
  });
}

/** Identity of one removal: records and candidates that cover it agree on this. */
export const removalKey = (target: LinuxFirewallRemoval): string =>
  target.backend === "ufw" ? ruleKey(target) : `${ruleKey(target)}:${target.store}${target.legacySsdpPort ? ":udp" : ""}`;

export function linuxRemovalStep(target: LinuxFirewallRemoval): Step {
  const args = target.backend === "ufw"
    ? ["ufw", "delete", "allow", ...ufwRuleArgs(target)]
    : [...firewalldCommand(target.store), `--zone=${target.zone}`, firewalldRuleArg("remove", target)];
  return {
    say: `Removing a firewall rule (${args.join(" ")})`,
    program: "sudo",
    args,
    linux: { kind: "remove", target },
  };
}

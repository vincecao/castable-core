// `castable firewall`: lets phones through this OS's firewall, with the
// receiver's real path and port filled in; `undoFirewallPlan` takes it back
// out for `castable uninstall`. Pure: it plans the commands; the CLI
// (cli.tsx) runs them. The commands are the ones `castable help` shows.

import { createHash } from "node:crypto";
import { win32 } from "node:path";
import type { Os } from "./help.ts";

export interface FirewallFacts {
  os: Os;
  receiver: string;
  /** The saved port: undefined for the default (49494), 0 for "a free one each time". */
  port: number | undefined;
  /** Whether a program is on the PATH (ufw, firewall-cmd). */
  has: (program: string) => boolean;
  /**
   * Whether a firewall is actually enabled (`ufw status`, `firewall-cmd
   * --state`): true on, false off, undefined when the check couldn't run.
   * Optional: without it, what's installed is what's planned, as before.
   */
  active?: (program: string) => boolean | undefined;
}

type UfwRule = { backend: "ufw"; port: number; zone?: never };
type FirewalldRule = { backend: "firewalld"; port: number; zone: string };

/** Saved rules have a backend-specific identity. Port zero identifies SSDP. */
export type LinuxFirewallRule = UfwRule | FirewalldRule;

export type FirewalldStore = "permanent" | "runtime" | "offline";
export type LinuxFirewallRemoval = UfwRule | (FirewalldRule & { readonly store: FirewalldStore });

export function firewalldCommand(store: FirewalldStore): string[] {
  switch (store) {
    case "permanent": return ["firewall-cmd", "--permanent"];
    case "runtime": return ["firewall-cmd"];
    case "offline": return ["firewall-offline-cmd"];
  }
}

/** A planned add has a backend and port. The CLI resolves the firewalld zone before execution. */
type LinuxFirewallTarget = { backend: LinuxFirewallRule["backend"]; port: number };

export const FIREWALL_RULES_DIR = "firewall-rules";
export const LEGACY_FIREWALL_NOTE = "No recorded rules. To review matching older rules separately, run `castable firewall -D --legacy`.";
export const TRACKED_FIREWALL_NOTE = "Cleanup covers recorded rules. To review matching older rules separately, run `castable firewall -D --legacy`.";

export const validFirewallZone = (zone: string) => /^[A-Za-z0-9_][A-Za-z0-9_-]*$/.test(zone);

export function ruleKey(rule: LinuxFirewallRule): string {
  const key = `${rule.backend}-${rule.port}`;
  return rule.backend === "firewalld" ? `${key}-${rule.zone}` : key;
}

export function parseRuleKey(key: string): LinuxFirewallRule | null {
  const match = /^(ufw|firewalld)-(0|[1-9][0-9]{0,4})(?:-(.+))?$/.exec(key);
  if (!match) return null;
  const [, backend, value, zone] = match;
  const port = Number(value);
  if (port > 65535) return null;
  if (backend === "ufw" && zone === undefined) return { backend, port };
  if (backend === "firewalld" && zone && validFirewallZone(zone)) return { backend, port, zone };
  return null;
}

export const ufwPort = (port: number) => port ? `${port}/tcp` : "1900/udp";

export function firewalldRuleArg(action: "add" | "query" | "remove", port: number): string {
  return port ? `--${action}-port=${port}/tcp` : `--${action}-service=ssdp`;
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
}

/** A PowerShell string literal. */
const psQuote = (s: string) => `'${s.replaceAll("'", "''")}'`;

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

function windowsRules(receiver: string): WindowsRules {
  const path = win32.resolve(receiver);
  const suffix = createHash("sha256").update(path.toLowerCase()).digest("hex").slice(0, 24);
  return {
    path,
    ssdp: `'Castable.DLNA.SSDP.${suffix}'`,
    http: `'Castable.DLNA.HTTP.${suffix}'`,
  };
}

function removeWindowsRules({ ssdp, http }: WindowsRules): string {
  return `Get-NetFirewallRule -PolicyStore PersistentStore -Name ${ssdp},${http} -ErrorAction SilentlyContinue | Remove-NetFirewallRule`;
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
    `New-NetFirewallRule -Name ${rules.ssdp} -DisplayName 'Castable DLNA discovery' -Protocol UDP -LocalPort 1900 ${scope} | Out-Null`,
    ...(port === 0 ? [] : [
      `New-NetFirewallRule -Name ${rules.http} -DisplayName 'Castable DLNA control' -Protocol TCP -LocalPort ${port ?? 49494} ${scope} | Out-Null`,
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

const reloadFirewalld = (): Step => ({ say: "Reloading firewalld", program: "sudo", args: ["firewall-cmd", "--reload"] });

function linux(f: FirewallFacts): Plan {
  const { which, installed, off, unknown } = linuxFirewall(f);
  if (!which) {
    const offText = `${off.join(" and ")} ${off.length > 1 ? "are" : "is"} installed but not running`;
    const port = f.port === 0 ? "(your port)" : f.port ?? 49494;
    return {
      steps: [],
      notes: installed.length
        ? [`${offText}, so no rules were added. Turn on the firewall you use, then run \`castable firewall\` again.`]
        : [`No ufw or firewalld here. If another firewall is on, allow UDP 1900 and TCP ${port} in it; with none, there's nothing to allow.`],
    };
  }

  const notes = [];
  if (f.port === 0) {
    notes.push('Your port changes every run ("a free one each time"), so only UDP 1900 was allowed. Pick 49494 in `castable setup`, then run `castable firewall` again.');
  }
  if (f.active && unknown.includes(which)) {
    notes.push(`Couldn't verify that ${which} is running. If discovery is still blocked, check its status.`);
  }

  const steps = linuxPorts(f.port).map((port): Step => ({
    say: `Allowing ${port ? `TCP ${port}` : "UDP 1900"} in ${which}`,
    program: "sudo",
    args: which === "ufw" ? ["ufw", "allow", ufwPort(port)] : ["firewall-cmd", "--permanent", firewalldRuleArg("add", port)],
    linux: { kind: "add", target: { backend: which, port } },
  }));
  if (which === "firewalld") steps.push(reloadFirewalld());
  return { steps, notes };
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
    `Get-NetFirewallRule | Where-Object { $_.Name -notin ${ssdp},${http} }`;
}

export function windowsLegacyQuery(receiver: string): string {
  return `ConvertTo-Json -InputObject @(${windowsLegacyRules(receiver)} | Select-Object Name,DisplayName) -Compress`;
}

export function legacyWindowsFirewallPlan(receiver: string, names: readonly string[]): Step {
  const line = `${windowsLegacyRules(receiver)} | ` +
    `Where-Object { $_.Name -in @(${names.map(psQuote).join(",")}) } | Remove-NetFirewallRule`;
  return windowsElevated("Removing the selected older firewall rules for this executable", [line]);
}

/** Candidate port rules have no ownership marker. The caller must show and confirm actual matches. */
export function legacyLinuxFirewallRules(port: number | undefined, hasUfw: boolean, zone: string | undefined): LinuxFirewallRule[] {
  const ports = linuxPorts(port);
  return [
    ...(hasUfw ? ports.map((port) => ({ backend: "ufw" as const, port })) : []),
    ...(zone ? ports.map((port) => ({ backend: "firewalld" as const, port, zone })) : []),
  ];
}

export function linuxRemovalTargets(rules: readonly LinuxFirewallRule[], offline: boolean): LinuxFirewallRemoval[] {
  const stores: readonly FirewalldStore[] = offline ? ["offline"] : ["permanent", "runtime"];
  return rules.flatMap((rule): LinuxFirewallRemoval[] =>
    rule.backend === "ufw" ? [rule] : stores.map((store) => ({ ...rule, store })));
}

export function linuxRemovalStep(target: LinuxFirewallRemoval): Step {
  const args = target.backend === "ufw"
    ? ["ufw", "delete", "allow", ufwPort(target.port)]
    : [...firewalldCommand(target.store), `--zone=${target.zone}`, firewalldRuleArg("remove", target.port)];
  return {
    say: `Removing a firewall rule (${args.join(" ")})`,
    program: "sudo",
    args,
    linux: { kind: "remove", target },
  };
}

// `castable firewall`: lets phones through this OS's firewall, with the
// receiver's real path and port filled in; `undoFirewallPlan` takes it back
// out for `castable uninstall`. Pure: it plans the commands; the CLI
// (cli.tsx) runs them. The commands are the ones `castable help` shows.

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
  /** Windows: also set Public networks to Private. */
  makePrivate: boolean;
}

/** One command to run, with what it does in plain words. */
export interface Step {
  say: string;
  program: string;
  args: string[];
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

/** A step as someone would type it in a shell (for `castable help`). */
export const shellLine = (step: Step): string =>
  [step.program, ...step.args].map((a) => (/[\s'"$`\\]/.test(a) ? `"${a.replace(/(["$`\\])/g, "\\$1")}"` : a)).join(" ");

/** Exit codes of the Windows step. */
export const WIN_DECLINED = 2;

/** Every Windows Firewall rule for castable-receiver.exe, any copy (help.ts / system.ts read them too). */
export const WIN_RULES = "Get-NetFirewallApplicationFilter | Where-Object Program -like '*castable-receiver.exe' | Get-NetFirewallRule";
const REMOVE_WIN_RULES = `${WIN_RULES} | Remove-NetFirewallRule`;

/** Runs `body` as administrator (one UAC prompt); exit 0 done, 1 failed, WIN_DECLINED when the prompt is declined. */
function windowsElevated(say: string, body: string[]): Step {
  const admin = ["$ErrorActionPreference = 'Stop'", "try {", ...body.map((l) => `  ${l}`), "  exit 0", "} catch { exit 1 }"].join("\n");
  const outer = [
    "try {",
    `  $p = Start-Process powershell.exe -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile','-NonInteractive','-EncodedCommand','${encodePs(admin)}'`,
    "  exit $p.ExitCode",
    `} catch { exit ${WIN_DECLINED} }`,
  ].join("\n");
  return { say, program: "powershell.exe", args: ["-NoProfile", "-NonInteractive", "-EncodedCommand", encodePs(outer)] };
}

/**
 * The elevated part: removes every rule for castable-receiver.exe (a Block
 * rule from a cancelled prompt beats any Allow), then allows this copy on
 * private networks, and optionally makes Public networks Private.
 */
export function windowsAdminLines(receiver: string, makePrivate: boolean): string[] {
  return [
    REMOVE_WIN_RULES,
    `New-NetFirewallRule -DisplayName 'Castable receiver' -Direction Inbound -Action Allow -Profile Private -Program ${psQuote(receiver)} | Out-Null`,
    ...(makePrivate
      ? ["Get-NetConnectionProfile | Where-Object NetworkCategory -eq 'Public' | Set-NetConnectionProfile -NetworkCategory Private"]
      : []),
  ];
}

function windows(f: FirewallFacts): Plan {
  return {
    steps: [
      windowsElevated(
        f.makePrivate
          ? "Allowing castable-receiver in Windows Firewall and setting Public networks to Private (Windows asks for permission)"
          : "Allowing castable-receiver in Windows Firewall on private networks (Windows asks for permission)",
        windowsAdminLines(f.receiver, f.makePrivate),
      ),
    ],
    notes: [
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

/**
 * The Linux firewall to plan rules for: one actually running, not merely
 * installed. `which` is null when none is running (or none could be shown
 * to be); `off` names the installed ones known to be off, `unknown` the
 * installed ones whose state couldn't be told. When no status check is
 * given — or it couldn't run for either — what's installed is what's
 * planned, as before, so help text and old callers keep working.
 */
function linuxFirewall(f: Pick<FirewallFacts, "has" | "active">): {
  which: "ufw" | "firewalld" | null;
  off: ("ufw" | "firewalld")[];
  unknown: ("ufw" | "firewalld")[];
} {
  const status = (program: "ufw" | "firewall-cmd"): boolean | undefined =>
    f.has(program) ? f.active?.(program) : undefined;
  const ufw = status("ufw");
  const fwd = status("firewall-cmd");
  const off: ("ufw" | "firewalld")[] = [];
  const unknown: ("ufw" | "firewalld")[] = [];
  if (ufw === false) off.push("ufw");
  if (fwd === false) off.push("firewalld");
  if (f.has("ufw") && ufw === undefined) unknown.push("ufw");
  if (f.has("firewall-cmd") && fwd === undefined) unknown.push("firewalld");
  const which: "ufw" | "firewalld" | null =
    ufw === true ? "ufw" : fwd === true ? "firewalld" : off.length === 0 ? (f.has("ufw") ? "ufw" : f.has("firewall-cmd") ? "firewalld" : null) : null;
  return { which, off, unknown };
}

function linux(f: FirewallFacts): Plan {
  const fixed = f.port !== 0;
  const port = f.port ?? 49494;
  const portNote = fixed
    ? []
    : ['Your port changes every run ("a free one each time"), so only UDP 1900 was allowed. Pick 49494 in `castable setup`, then run `castable firewall` again.'];
  const { which, off, unknown } = linuxFirewall(f);
  if (which === "ufw") {
    return {
      steps: [
        { say: "Allowing UDP 1900 (finding the receiver) in ufw", program: "sudo", args: ["ufw", "allow", "1900/udp"] },
        ...(fixed ? [{ say: `Allowing TCP ${port} (playing) in ufw`, program: "sudo", args: ["ufw", "allow", `${port}/tcp`] }] : []),
      ],
      notes: portNote,
    };
  }
  if (which === "firewalld") {
    return {
      steps: [
        {
          say: fixed ? `Allowing UDP 1900 and TCP ${port} in firewalld` : "Allowing UDP 1900 in firewalld",
          program: "sudo",
          args: ["firewall-cmd", "--permanent", "--add-service=ssdp", ...(fixed ? [`--add-port=${port}/tcp`] : [])],
        },
        { say: "Reloading firewalld", program: "sudo", args: ["firewall-cmd", "--reload"] },
      ],
      notes: portNote,
    };
  }
  // Nothing is on (or nothing could be shown to be on): say so, instead of
  // planning rules for a firewall that isn't enforcing them.
  const installed = (["ufw", "firewall-cmd"] as const).filter((p) => f.has(p));
  const offText = off.length ? `${off.join(" and ")} ${off.length > 1 ? "are" : "is"} installed but not running` : "";
  const unknownText = unknown.length ? `couldn't tell whether ${unknown.join(" and ")} is running` : "";
  const why = [offText, unknownText].filter(Boolean).join(", and ") || "no firewall is running";
  return {
    steps: [],
    notes: installed.length
      ? [`${why}, so no rules were added. Turn on the firewall you use, then run \`castable firewall\` again.`]
      : [`No ufw or firewalld here. If another firewall is on, allow UDP 1900 and TCP ${fixed ? port : "(your port)"} in it; with none, there's nothing to allow.`],
  };
}

export function firewallPlan(f: FirewallFacts): Plan {
  return { win32: windows, darwin: macos, linux }[f.os](f);
}

/**
 * Takes out what `firewallPlan` put in. Linux rules are by port, so another
 * app that needs UDP 1900 (another DLNA app) loses it too: said in a note.
 */
export function undoFirewallPlan(f: Omit<FirewallFacts, "makePrivate">): Step[] {
  const port = f.port ?? 49494;
  const fixed = f.port !== 0;
  switch (f.os) {
    case "win32":
      return [windowsElevated("Removing Castable's Windows Firewall rules (Windows asks for permission)", [REMOVE_WIN_RULES])];
    case "darwin":
      return [{ say: "Removing castable-receiver from the macOS firewall", program: "sudo", args: [SOCKETFILTERFW, "--remove", f.receiver] }];
    case "linux": {
      const { which, off } = linuxFirewall(f);
      // The rules are persistent. A disabled backend can still have them.
      const backend = which ?? (f.has("ufw") ? "ufw" : f.has("firewall-cmd") ? "firewalld" : null);
      if (backend === "ufw") {
        return [
          { say: "Removing the UDP 1900 rule from ufw", program: "sudo", args: ["ufw", "delete", "allow", "1900/udp"] },
          ...(fixed ? [{ say: `Removing the TCP ${port} rule from ufw`, program: "sudo", args: ["ufw", "delete", "allow", `${port}/tcp`] }] : []),
        ];
      }
      if (backend === "firewalld") {
        const rules = ["--remove-service=ssdp", ...(fixed ? [`--remove-port=${port}/tcp`] : [])];
        if (off.includes("firewalld")) {
          return [{ say: "Removing Castable's saved firewalld rules", program: "sudo", args: ["firewall-offline-cmd", ...rules] }];
        }
        return [
          {
            say: "Removing Castable's rules from firewalld",
            program: "sudo",
            args: ["firewall-cmd", "--permanent", ...rules],
          },
          { say: "Reloading firewalld", program: "sudo", args: ["firewall-cmd", "--reload"] },
        ];
      }
      return [];
    }
  }
}

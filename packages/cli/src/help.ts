// `castable help`: the commands, and what to check when phones can't find
// this computer, for this OS. Pure text from a few facts, so it can be tested
// on any OS; the README's "Phones can't find it" says the same for all of them.

import { commandsText, statusKeys, USAGE } from "./commands/meta.ts";
import { firewallPlan, shellLine, windowsAdminLines } from "./firewall.ts";
import type { FirewallFacts } from "./firewall.ts";

export type Os = "win32" | "darwin" | "linux";

/** This computer's OS; other Unixes get the Linux steps. */
export const thisOs: Os = process.platform === "win32" || process.platform === "darwin" ? process.platform : "linux";

export interface HelpFacts {
  os: Os;
  /** The receiver program firewalls must allow, when it was found. */
  receiver: string | null;
  /** The saved port: undefined for the default (49494), 0 for "a free one each time". */
  port: number | undefined;
}

const COMMANDS = () => `Usage: ${USAGE}

${commandsText()}

While \`castable start\` runs: space play/pause · ←→ seek 5 s (shift 1 s) · J / L 10 s · ↑↓ volume ·
m mute · < > speed · o reopen a closed player (where it was) · esc back to waiting · q quit.
Every command is a key there too: ${statusKeys()} · n rename · l open the log · r write a report.`;

/** The OS name as people know it. */
export const osName = (os: Os): string => ({ win32: "Windows", darwin: "macOS", linux: "Linux" })[os];

/**
 * What phones need to reach: UDP 1900 (discovery: the phone asks "who's there?")
 * and the receiver's TCP port (the phone fetches its description and sends the video).
 */
function portText(port: number | undefined): string {
  if (port === 0) {
    return "a new TCP port each run (you chose \"a free one each time\"; pick 49494 in `castable setup` so a port rule keeps working)";
  }
  return `TCP ${port ?? 49494}`;
}

/** Shell examples share the command planner; the Linux example CIDR is replaced by the real subnet. */
function commands(f: Pick<FirewallFacts, "os" | "receiver" | "port" | "lanSubnets">, has: (p: string) => boolean, indent: string): string {
  return firewallPlan({ ...f, has })
    .steps.map((s) => indent + shellLine(s))
    .join("\n");
}

function windows(f: HelpFacts): string {
  const program = f.receiver ?? "C:\\path\\to\\castable-receiver.exe";
  return `On Windows, two settings block phones most often:

  1. The network is "Public". Only on a network you trust, change that specific Wi-Fi or Ethernet
     connection in Settings › Network & internet › your network › Network profile type: Private.

  2. If Windows Defender Firewall is blocking castable-receiver, check its app permissions.
     At the first-run prompt, tick "Private networks" and choose Allow. If it's still blocked
     (for example, after moving the executable to a new folder), you can run:

       castable firewall

     Accept the Windows administrator prompt. The command adds only Castable's DLNA ports on
     Private networks, from the directly connected subnet. It does not change network profiles,
     remove administrator Block rules, or clean up legacy rules. PowerShell as administrator:

${windowsAdminLines(program, f.port).map((l) => `       ${l}`).join("\n")}

     Another firewall or antivirus (Norton, McAfee, Kaspersky, ESET...) has its own rules: allow
     castable-receiver there too.`;
}

function macos(f: HelpFacts): string {
  const program = f.receiver ?? "/path/to/castable-receiver";
  return `On macOS:

  1. Firewall (System Settings › Network › Firewall). If it's on and macOS asks whether
     castable-receiver may accept incoming connections, choose Allow. If the firewall is still
     blocking it, \`castable firewall\` asks for your password and runs:

${commands({ os: "darwin", receiver: program, port: f.port }, () => false, "       ")}

     "Block all incoming connections" (Firewall › Options) must be off.

  2. Local Network (macOS 15 and later). If macOS asks whether your terminal app (Terminal, iTerm,
     VS Code...) may find devices on your local network, choose Allow. To change it later:
     System Settings › Privacy & Security › Local Network, then quit and reopen the terminal app.`;
}

function linux(f: HelpFacts): string {
  const port = f.port === 0 ? 49494 : (f.port ?? 49494);
  return `On Linux, if the firewall is blocking Castable, allow UDP 1900 and TCP ${port}
only from the trusted LAN. \`castable firewall\` previews IPv4 source ranges for ufw or for
firewalld's default zone. If configuring by hand, replace 192.0.2.0/24 in these examples with
your trusted IPv4 LAN subnet, and remove any existing unrestricted rules for those ports.

  ufw (Ubuntu, Mint, Debian):
${commands({ os: "linux", receiver: "", port: f.port, lanSubnets: ["192.0.2.0/24"] }, (p) => p === "ufw", "    ")}

  firewalld (Fedora, RHEL, openSUSE):
${commands({ os: "linux", receiver: "", port: f.port, lanSubnets: ["192.0.2.0/24"] }, (p) => p === "firewall-cmd", "    ")}

  Inside WSL 2 on Windows, phones can't reach Linux: run the Windows build instead.`;
}

/** What to check when phones can't find this computer, this OS's part first. */
export function networkHelp(f: HelpFacts): string {
  const os = { win32: windows, darwin: macos, linux }[f.os](f);
  return `Phones can't find this computer?

Phones need to reach it on UDP 1900 (finding it) and ${portText(f.port)} (playing).

Only run \`castable firewall\` if the receiver's firewall is blocking DLNA on a trusted LAN.
Skip it if casting already works. Review the printed commands and scope before confirming.

${os}

On every computer:

  - Phone and computer on the same network, not a guest network, with the phone's VPN off.
    Their addresses usually share the first three numbers (192.168.1.20 and 192.168.1.35).
  - iPhone: the cast app needs Local Network access (Settings › Privacy & Security › Local Network).
  - The router may keep devices apart ("AP isolation", "client isolation", "wireless isolation"):
    turn it off in the router's settings, or try another network.
  - A VPN on the computer can route discovery away from the Wi-Fi: turn it off and try again.

From the phone's browser, open the address \`castable start\` shows (http://…/desc.xml).
If it loads, HTTP is reachable. Check the sender's DLNA support, its local-network permission,
and SSDP multicast; try manual entry if the sender supports it. If it doesn't load, check the
address, network isolation, and the receiver's local-network permission and firewall.

Still stuck? \`castable report\` writes a report to attach to an issue:
https://github.com/vincecao/castable-core/issues/new`;
}

export function helpText(f: HelpFacts): string {
  return `${COMMANDS()}\n\n${networkHelp(f)}`;
}

/** One line for the live status screen, pointing at the full help. */
export function notFoundHint(os: Os): string {
  const first = {
    win32: "check that this trusted network is Private",
    darwin: "check your terminal's Local Network permission",
    linux: "check multicast and the port above",
  }[os];
  return `Not on your phone? Check the same trusted LAN, then ${first}. More: \`castable help\``;
}

/** The Public networks among those lines (`profile <alias>=Public`). */
export function publicNetworks(lines: string[]): string[] {
  return lines.flatMap((l) => {
    const m = /^profile (.+)=Public$/.exec(l.trim());
    return m ? [m[1]!] : [];
  });
}

/**
 * Reads `Get-NetConnectionProfile` / firewall lines (from the PowerShell in
 * system.ts) into warnings. Lines: `profile <alias>=<category>` and
 * `rule <action> <enabled> <profiles>`.
 */
export function windowsWarnings(lines: string[]): string[] {
  const out: string[] = [];
  for (const line of lines) {
    const profile = /^profile (.+)=(\w+)$/.exec(line.trim());
    if (profile && profile[2] === "Public") {
      out.push(`"${profile[1]}" is a Public network: set it to Private only if you trust it (step 1 below).`);
    }
    const rule = /^rule (\w+) (\w+) (.*)$/.exec(line.trim());
    if (rule && rule[1] === "Block" && rule[2] === "True") {
      out.push(`A firewall rule blocks castable-receiver (${rule[3]}): ask the administrator to review it.`);
    }
  }
  return [...new Set(out)];
}

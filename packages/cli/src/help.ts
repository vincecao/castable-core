// `castable help`: the commands, and what to check when phones can't find
// this computer, for this OS. Pure text from a few facts, so it can be tested
// on any OS; the README's "Phones can't find it" says the same for all of them.

import { firewallPlan, shellLine, windowsAdminLines } from "./firewall.ts";
import type { PlayerInfo } from "./wizard.ts";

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

export const USAGE = "castable [setup | start | players | report [FILE] | firewall [--private] | uninstall [--yes] | help | --version]";

const COMMANDS = `Usage: ${USAGE}

  castable                 start (or set up, the first time)
  castable setup           change the name, player or port
  castable start           run the receiver with a live status screen
  castable players         which players this computer has
  castable report [FILE]   write a report to attach to an issue
  castable firewall        let phones through this computer's firewall (asks for permission)
  castable uninstall       undo the firewall rules, delete settings, logs and the programs
  castable help            this help, and what to check when phones can't find this computer
  castable --version       the version

While \`castable start\` runs: space play/pause · ←→ seek 5 s (shift 1 s) · J / L 10 s · ↑↓ volume ·
m mute · < > speed · o reopen a closed player (where it was) · esc back to waiting · q quit.
Every command is a key there too: s setup · p players · h help · f firewall · u uninstall ·
n rename · l open the log · r write a report.`;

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

/** `castable firewall`'s own commands, as shell lines: help shows exactly what it runs. */
function commands(f: Omit<HelpFacts, "receiver"> & { receiver: string }, has: (p: string) => boolean, indent: string): string {
  return firewallPlan({ ...f, has, makePrivate: false })
    .steps.map((s) => indent + shellLine(s))
    .join("\n");
}

function windows(f: HelpFacts): string {
  const program = f.receiver ?? "C:\\path\\to\\castable-receiver.exe";
  return `On Windows, two settings block phones most often:

  1. The network is "Public". Windows hides this computer on public networks.
     Settings › Network & internet › Wi-Fi (or Ethernet) › your network › Network profile type: Private.

  2. Windows Defender Firewall blocks castable-receiver. The first time it starts, Windows asks:
     tick "Private networks" and choose Allow. If you chose Cancel, the prompt didn't show, or you
     moved or updated Castable (a new folder is a new program to Windows), run

       castable firewall

     and say Yes when Windows asks for permission. It removes old rules for castable-receiver (a
     "Block" rule beats an "Allow" rule), allows this copy, and offers to set Public networks to
     Private (step 1). By hand, the same in PowerShell as administrator:

${windowsAdminLines(program, false).map((l) => `       ${l}`).join("\n")}

     Another firewall or antivirus (Norton, McAfee, Kaspersky, ESET...) has its own rules: allow
     castable-receiver there too.`;
}

function macos(f: HelpFacts): string {
  const program = f.receiver ?? "/path/to/castable-receiver";
  return `On macOS:

  1. Firewall (System Settings › Network › Firewall). If it's on and macOS asks whether
     castable-receiver may accept incoming connections, choose Allow. Or run \`castable firewall\`
     (it asks for your password), which runs:

${commands({ os: "darwin", receiver: program, port: f.port }, () => false, "       ")}

     "Block all incoming connections" (Firewall › Options) must be off.

  2. Local Network (macOS 15 and later). If macOS asks whether your terminal app (Terminal, iTerm,
     VS Code...) may find devices on your local network, choose Allow. To change it later:
     System Settings › Privacy & Security › Local Network, then quit and reopen the terminal app.`;
}

function linux(f: HelpFacts): string {
  const port = f.port === 0 ? 49494 : (f.port ?? 49494);
  return `On Linux, allow UDP 1900 and TCP ${port} in the firewall, if one is on. \`castable firewall\`
does it for ufw or firewalld (it asks for your password); by hand:

  ufw (Ubuntu, Mint, Debian):
${commands({ os: "linux", receiver: "", port: f.port }, (p) => p === "ufw", "    ")}

  firewalld (Fedora, RHEL, openSUSE):
${commands({ os: "linux", receiver: "", port: f.port }, (p) => p === "firewall-cmd", "    ")}

  Inside WSL 2 on Windows, phones can't reach Linux: run the Windows build instead.`;
}

/** What to check when phones can't find this computer, this OS's part first. */
export function networkHelp(f: HelpFacts): string {
  const os = { win32: windows, darwin: macos, linux }[f.os](f);
  return `Phones can't find this computer?

Phones need to reach it on UDP 1900 (finding it) and ${portText(f.port)} (playing).

${os}

On every computer:

  - Phone and computer on the same network, not a guest network, with the phone's VPN off.
    Their addresses usually share the first three numbers (192.168.1.20 and 192.168.1.35).
  - iPhone: the cast app needs Local Network access (Settings › Privacy & Security › Local Network).
  - The router may keep devices apart ("AP isolation", "client isolation", "wireless isolation"):
    turn it off in the router's settings, or try another network.
  - A VPN on the computer can route discovery away from the Wi-Fi: turn it off and try again.

To tell which part is blocked, open the address \`castable start\` shows (http://…/desc.xml) in the
phone's browser. If it loads, the phone reaches this computer and only finding it (UDP 1900) is
blocked: add the receiver by its address in the cast app if it has that option. If it doesn't load,
a firewall or the network is in the way.

Still stuck? \`castable report\` writes a report to attach to an issue:
https://github.com/vincecao/castable-core/issues/new`;
}

export function helpText(f: HelpFacts): string {
  return `${COMMANDS}\n\n${networkHelp(f)}`;
}

/** The players list as `castable players` prints it, for the live status's `p` panel. */
export function playersText(players: PlayerInfo[]): string {
  const here = players.filter((p) => p.availableHere);
  const rows = here.map((p) => {
    const state = p.installed ? "installed" : "not installed";
    const mark = p.recommended ? " (recommended)" : "";
    return `  ${p.name.padEnd(10)} ${state.padEnd(14)} ${p.control === "full" ? "full control" : "starts only"}${mark}`;
  });
  return `${rows.join("\n")}\n\nChange the player with s (setup).`;
}

/** One line for the live status screen, pointing at the full help. */
export function notFoundHint(os: Os): string {
  const first = {
    win32: "set this Wi-Fi to Private",
    darwin: "your terminal allowed under Local Network",
    linux: "UDP 1900 and the port above open",
  }[os];
  return `Not on your phone? Same Wi-Fi, ${first}, then \`castable firewall\`. More: \`castable help\``;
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
      out.push(`"${profile[1]}" is a Public network: set it to Private (step 1 below).`);
    }
    const rule = /^rule (\w+) (\w+) (.*)$/.exec(line.trim());
    if (rule && rule[1] === "Block" && rule[2] === "True") {
      out.push(`A firewall rule blocks castable-receiver (${rule[3]}): remove it (step 2 below).`);
    }
  }
  return [...new Set(out)];
}

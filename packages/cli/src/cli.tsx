// castable: set up and run the receiver from the terminal.
//
//   castable            set up if there are no settings yet, else start
//   castable setup      the setup wizard (keyboard only)
//   castable start      run the receiver with a live status screen
//   castable players    list the players this computer has
//   castable report     write a report to attach to an issue
//   castable help       the commands, and what to check when phones can't find this computer
//   castable --version  the version

import { execFileSync } from "node:child_process";
import { render } from "ink";
import { helpText, osName, thisOs as os, USAGE, windowsWarnings } from "./help.ts";
import App, { type Mode } from "./screens/App.tsx";
import * as sys from "./system.ts";

function help() {
  const receiver = sys.findReceiver();
  let port: number | undefined;
  try {
    port = receiver ? sys.readSettings(sys.settingsPath(receiver)).port : undefined;
  } catch {
    port = undefined;
  }
  const warnings = windowsWarnings(sys.windowsNetworkLines());
  if (warnings.length) {
    console.log(`Found on this ${osName(os)} computer:\n${warnings.map((w) => `  ! ${w}`).join("\n")}\n`);
  }
  console.log(helpText({ os, receiver, port }));
}

/** The built receiver, or a message and exit. */
function requireReceiver(): string {
  const bin = sys.findReceiver();
  if (bin) return bin;
  console.error(sys.missingReceiver);
  process.exit(1);
}

/** One handler per command. */
const COMMANDS: Record<string, (args: string[]) => Promise<void> | void> = {
  players: () => {
    execFileSync(requireReceiver(), ["--players"], { stdio: "inherit" });
  },
  // The receiver gathers it (it knows this OS's paths); this says where it went.
  report: (args) => {
    const file = execFileSync(requireReceiver(), ["--report", ...args], { encoding: "utf8" }).trim();
    console.log(`Report written to ${file}`);
    console.log("Check it, then attach it to an issue: https://github.com/vincecao/castable-core/issues/new");
  },
  "--version": () => console.log(`castable ${sys.version}`),
  help,
  "--help": help,
  "-h": help,
  setup: () => screens("setup"),
  start: () => screens("start"),
  "": () => {
    const bin = sys.findReceiver();
    const configured = bin !== null && sys.readSettings(sys.settingsPath(bin)).name !== undefined;
    return screens(configured ? "start" : "setup");
  },
};

async function screens(mode: Mode) {
  if (!process.stdin.isTTY) {
    console.error("castable needs a terminal for its keyboard screens: run it directly, not piped.");
    process.exit(1);
  }
  let saved = false;
  // Ctrl+C is handled by the screens, so the receiver can say goodbye first.
  const app = render(<App mode={mode} onSaved={() => (saved = true)} />, { exitOnCtrlC: mode === "setup" });
  await app.waitUntilExit();
  if (saved) console.log(" Saved. Run `castable start` when you want phones to find this computer.");
}

const [command = "", ...args] = process.argv.slice(2);
const run = COMMANDS[command];
if (run) await run(args);
else {
  console.error(`Unknown command: ${command}\n${USAGE}\nRun \`castable help\` for what each one does.`);
  process.exit(1);
}

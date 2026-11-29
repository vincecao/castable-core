// castable: set up and run the receiver from the terminal.
//
//   castable            set up if there are no settings yet, else start
//   castable setup      the setup wizard (keyboard only)
//   castable start      run the receiver with a live status screen
//   castable players    list the players this computer has
//   castable report     write a report to attach to an issue
//   castable firewall   let phones through the firewall (asks for permission)
//   castable uninstall  undo the firewall rules, delete settings, logs and the programs
//   castable help       the commands, and what to check when phones can't find this computer
//   castable --version  the version

import { execFileSync, spawnSync } from "node:child_process";
import { createInterface } from "node:readline/promises";
import { render } from "ink";
import { existsSync } from "node:fs";
import { firewallPlan, WIN_DECLINED, type Step } from "./firewall.ts";
import { helpText, osName, publicNetworks, thisOs as os, USAGE, windowsWarnings } from "./help.ts";
import App, { type Mode } from "./screens/App.tsx";
import * as sys from "./system.ts";
import { uninstallPlan } from "./uninstall.ts";

/** The saved port, if the receiver can say where settings are. */
function savedPort(receiver: string | null): number | undefined {
  try {
    return receiver ? sys.readSettings(sys.settingsPath(receiver)).port : undefined;
  } catch {
    return undefined;
  }
}

async function askYes(question: string): Promise<boolean> {
  if (!process.stdin.isTTY) return false;
  const rl = createInterface({ input: process.stdin, output: process.stdout });
  const answer = (await rl.question(`${question} [y/N] `)).trim().toLowerCase();
  rl.close();
  return answer === "y" || answer === "yes";
}

/** Runs one planned command, showing what it does. Null when it worked, else why not. */
function runStep(step: Step, again: string): string | null {
  console.log(`→ ${step.say}`);
  const r = spawnSync(step.program, step.args, { stdio: "inherit", windowsHide: true });
  if (r.status === 0) return null;
  if (os === "win32" && r.status === WIN_DECLINED) {
    return `Windows didn't get permission, so that didn't change. Run \`${again}\` again and choose Yes.`;
  }
  return `That didn't work (${r.error?.message ?? `exit ${r.status}`}).`;
}

/** Undoes `castable firewall`, deletes Castable's folder and leftovers, then the programs. */
async function uninstall(args: string[]) {
  const receiver = requireReceiver();
  const plan = uninstallPlan({
    os,
    receiver,
    cli: sys.standalone ? process.execPath : null,
    paths: sys.receiverPaths(receiver),
    port: savedPort(receiver),
    has: sys.onPath,
    exists: existsSync,
    list: sys.listDir,
    mine: sys.ownedByMe,
  });
  console.log("castable uninstall will:");
  for (const step of plan.firewall) console.log(`  · ${step.say.replace(/^\w/, (c) => c.toLowerCase())}`);
  for (const path of [...plan.remove, ...plan.programs]) console.log(`  · delete ${path}`);
  if (plan.folder) console.log(`  · delete ${plan.folder} once it's empty`);
  if (!args.includes("--yes") && !(await askYes("Go ahead?"))) {
    console.log("Nothing changed.");
    return;
  }
  const problems: string[] = [];
  for (const step of plan.firewall) {
    const failed = runStep(step, "castable uninstall");
    if (failed) problems.push(failed);
  }
  for (const path of plan.remove) {
    const failed = sys.removePath(path);
    if (failed) problems.push(`${path}: ${failed}`);
  }
  if (os === "win32" && plan.programs.length) {
    sys.removeAfterExit(plan.programs, plan.folder);
  } else {
    for (const path of plan.programs) {
      const failed = sys.removePath(path, true);
      if (failed) problems.push(`${path}: ${failed}`);
    }
    if (plan.folder) sys.removeIfEmpty(plan.folder);
  }
  for (const note of plan.notes) console.log(`  · ${note}`);
  if (problems.length) {
    console.error(`Not everything was removed:\n${problems.map((p) => `  ! ${p}`).join("\n")}`);
    process.exit(1);
  }
  console.log(
    os === "win32" && plan.programs.length
      ? "Castable is uninstalled. Its programs are deleted a moment after this window's command ends."
      : "Castable is uninstalled.",
  );
}

/** Runs the firewall commands for this OS, asking for administrator rights once. */
async function firewall(args: string[]) {
  const receiver = requireReceiver();
  let makePrivate = args.includes("--private");
  if (os === "win32" && !makePrivate) {
    const nets = publicNetworks(sys.windowsNetworkLines());
    if (nets.length) {
      const names = nets.map((n) => `"${n}"`).join(", ");
      console.log(`${names} ${nets.length > 1 ? "are" : "is"} set to Public, so Windows hides this computer there.`);
      makePrivate = await askYes("Set it to Private too? Only do this on a home or work network you trust.");
    }
  }
  const plan = firewallPlan({ os, receiver, port: savedPort(receiver), has: sys.onPath, makePrivate });
  for (const step of plan.steps) {
    const failed = runStep(step, "castable firewall");
    if (failed) {
      console.error(`${failed} \`castable help\` shows the commands to run by hand.`);
      process.exit(1);
    }
  }
  if (plan.steps.length) console.log("Done. Phones on this network can find the receiver now: no restart needed.");
  for (const note of plan.notes) console.log(`  · ${note}`);
}

function help() {
  const receiver = sys.findReceiver();
  const port = savedPort(receiver);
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
  firewall,
  uninstall,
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
  if (saved) {
    console.log(" Saved. Run `castable start` when you want phones to find this computer.");
    console.log(" If phones can't find it, run `castable firewall`.");
  }
}

const [command = "", ...args] = process.argv.slice(2);
const run = COMMANDS[command];
if (run) await run(args);
else {
  console.error(`Unknown command: ${command}\n${USAGE}\nRun \`castable help\` for what each one does.`);
  process.exit(1);
}

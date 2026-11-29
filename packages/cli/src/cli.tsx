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
import App, { type After, type Mode } from "./screens/App.tsx";
import * as sys from "./system.ts";
import { uninstallPlan } from "./uninstall.ts";

/** A readline on stdin that keeps the process alive: after the screens close, Ink has unref'd stdin. */
function ask() {
  (process.stdin as { ref?: () => void }).ref?.();
  return createInterface({ input: process.stdin, output: process.stdout });
}

async function pressEnter(prompt: string): Promise<void> {
  const rl = ask();
  await rl.question(prompt);
  rl.close();
}

async function askYes(question: string): Promise<boolean> {
  if (!process.stdin.isTTY) return false;
  const rl = ask();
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
  const paths = sys.receiverPaths(receiver);
  if (!paths) {
    console.error(
      `${receiver} is older than this castable and can't say where Castable keeps its files, so nothing was removed. ` +
        (sys.standalone
          ? "Download the release again, keep both files together, and run its `castable uninstall`."
          : "Rebuild it (`cargo build --release -p castable-players --bin castable-receiver`), or unset $CASTABLE_RECEIVER, then try again."),
    );
    process.exitCode = 1;
    return;
  }
  const plan = uninstallPlan({
    os,
    receiver,
    cli: sys.standalone ? process.execPath : null,
    paths,
    port: sys.savedPort(receiver),
    has: sys.onPath,
    exists: existsSync,
    list: sys.listDir,
    mine: sys.ownedByMe,
  });
  console.log("castable uninstall will:");
  for (const step of plan.firewall) console.log(`  · ${step.say.replace(/^\w/, (c) => c.toLowerCase())}`);
  for (const path of [...plan.remove, ...plan.programs]) console.log(`  · delete ${path}`);
  if (plan.folder) console.log(`  · delete ${plan.folder} once it's empty`);
  // Before the question: a note can change the answer (Linux rules are by port, so another app loses UDP 1900 too).
  for (const note of plan.notes) console.log(`  note: ${note}`);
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
  if (problems.length) {
    console.error(`Not everything was removed:\n${problems.map((p) => `  ! ${p}`).join("\n")}`);
    process.exitCode = 1;
    return;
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
  const plan = firewallPlan({ os, receiver, port: sys.savedPort(receiver), has: sys.onPath, makePrivate });
  for (const step of plan.steps) {
    const failed = runStep(step, "castable firewall");
    if (failed) {
      console.error(`${failed} \`castable help\` shows the commands to run by hand.`);
      process.exitCode = 1;
      return;
    }
  }
  if (plan.steps.length) console.log("Done. Phones on this network can find the receiver now: no restart needed.");
  for (const note of plan.notes) console.log(`  · ${note}`);
}

function help() {
  const receiver = sys.findReceiver();
  const port = sys.savedPort(receiver);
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
  // `f` and `u` in the live status close the screens; their command runs here, in the plain
  // terminal (sudo and the yes/no question need it), then firewall goes back to the status.
  for (let next: Mode | null = mode; next; ) {
    let saved = false;
    let after: After | null = null;
    // Ctrl+C is handled by the screens, so the receiver can say goodbye first.
    const app = render(<App mode={next} onSaved={() => (saved = true)} onAfter={(a) => (after = a)} />, { exitOnCtrlC: false });
    await app.waitUntilExit();
    next = null;
    if (saved) {
      console.log(" Saved. Run `castable start` when you want phones to find this computer.");
      console.log(" If phones can't find it, run `castable firewall`.");
    }
    if (after) console.log(""); // the last frame stays on screen: start below it
    if (after === "firewall") {
      await firewall([]);
      await pressEnter("Press Enter to go back to Castable.");
      next = "start";
    } else if (after === "uninstall") {
      await uninstall([]);
    }
  }
}

const [command = "", ...args] = process.argv.slice(2);
const run = COMMANDS[command];
if (run) await run(args);
else {
  console.error(`Unknown command: ${command}\n${USAGE}\nRun \`castable help\` for what each one does.`);
  process.exit(1);
}

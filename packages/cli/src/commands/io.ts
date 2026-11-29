// What every terminal command shares: questions, running a planned step, and
// finding the receiver. Commands return an exit code instead of exiting, so
// the live status can run one and come back.

import { spawnSync } from "node:child_process";
import { createInterface } from "node:readline/promises";
import { WIN_DECLINED, type Step } from "../firewall.ts";
import { thisOs } from "../help.ts";
import * as sys from "../system.ts";

/** A command's run: its arguments in, an exit code out (0 done, 1 failed). */
export type Run = (args: string[]) => Promise<number> | number;

/** A readline on stdin that keeps the process alive: after the screens close, Ink has unref'd stdin. */
function prompt() {
  (process.stdin as { ref?: () => void }).ref?.();
  return createInterface({ input: process.stdin, output: process.stdout });
}

export async function pressEnter(text: string): Promise<void> {
  const rl = prompt();
  await rl.question(text);
  rl.close();
}

/** Yes only when someone types y; no terminal means no. */
export async function askYes(question: string): Promise<boolean> {
  if (!process.stdin.isTTY) return false;
  const rl = prompt();
  const answer = (await rl.question(`${question} [y/N] `)).trim().toLowerCase();
  rl.close();
  return answer === "y" || answer === "yes";
}

/** Asks unless --yes was given. */
export const confirm = (yes: boolean, question = "Go ahead?"): Promise<boolean> =>
  yes ? Promise.resolve(true) : askYes(question);

/** Runs one planned command, showing what it does. Null when it worked, else why not. */
export function runStep(step: Step, again: string): string | null {
  console.log(`→ ${step.say}`);
  const r = spawnSync(step.program, step.args, { stdio: "inherit", windowsHide: true });
  if (r.status === 0) return null;
  if (thisOs === "win32" && r.status === WIN_DECLINED) {
    return `Windows didn't get permission, so that didn't change. Run \`${again}\` again and choose Yes.`;
  }
  return `That didn't work (${r.error?.message ?? `exit ${r.status}`}).`;
}

/** Runs a package command (a player's install or removal), its output shown as it goes. */
export async function runPackage(command: string): Promise<string | null> {
  console.log(`→ ${command}`);
  const { ok, reason } = await sys.runPackage(command, (line) => console.log(`  ${line}`)).done;
  return ok ? null : `${command} ${reason ?? "failed"}`;
}

/** The receiver, or null after saying why there isn't one. */
export function receiver(): string | null {
  const bin = sys.findReceiver();
  if (!bin) console.error(sys.missingReceiver);
  return bin;
}

/** Problems as a list, and the exit code they mean. */
export function report(problems: string[], done: string): number {
  if (!problems.length) {
    console.log(done);
    return 0;
  }
  console.error(`Not everything worked:\n${problems.map((p) => `  ! ${p}`).join("\n")}`);
  return 1;
}

export const lower = (s: string) => s.replace(/^\w/, (c) => c.toLowerCase());

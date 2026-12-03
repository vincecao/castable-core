// castable reset [--yes]       players -D (what Castable installed) + settings, logs, temp files
// castable uninstall [--yes]   firewall -D + reset + the programs and their release folder
//
// Both are compositions of the other commands' primitives: removeInstalled
// (players), removeFirewallRules (firewall), and the plans in ../cleanup.ts.

import { existsSync } from "node:fs";
import { resetPlan, uninstallPlan, type ResetFacts, type ResetPlan } from "../cleanup.ts";
import { removalLine, removalsOf } from "../players.ts";
import { thisOs as os } from "../help.ts";
import * as sys from "../system.ts";
import { firewalldOffline, removeFirewallRules, reviewLeftovers, showFirewallCommands } from "./firewall.ts";
import { confirm, receiver, report, type Run } from "./io.ts";
import { parseFlags } from "./meta.ts";
import { removeInstalled } from "./players.ts";

/** What reset and uninstall need to know, or null (and why) when the receiver can't say. */
function facts(bin: string): ResetFacts | null {
  const paths = sys.receiverPaths(bin);
  if (!paths) {
    console.error(
      `${bin} is older than this castable and can't say where Castable keeps its files, so nothing was removed. ` +
        (sys.standalone
          ? "Download the release again, keep both files together, and run its castable again."
          : "Rebuild it (`cargo build --release -p castable-players --bin castable-receiver`), or unset $CASTABLE_RECEIVER, then try again."),
    );
    return null;
  }
  return { os, paths, installed: sys.readLedger(bin), exists: existsSync, isFile: sys.isFile, isDirectory: sys.isDirectory, list: sys.listDir, mine: sys.ownedByMe };
}

function showReset(plan: ResetPlan) {
  for (const p of plan.players) console.log(`  · ${removalLine(p)}`);
  for (const path of [...plan.remove, ...plan.files]) console.log(`  · delete ${path}`);
}

/**
 * Runs a reset plan: players first (their ledger is in the folder deleted
 * next). A player that couldn't be removed is said with its command; reset
 * (castable stays) writes it back to a fresh ledger so `castable players -D`
 * can retry, uninstall (castable goes) doesn't, so no folder is left behind.
 * The problems.
 */
async function runReset(bin: string, plan: ResetPlan, keepRecord: boolean): Promise<string[]> {
  const problems = await removeInstalled(bin, plan.players);
  const left = sys.readLedger(bin);
  for (const path of plan.remove) {
    const failed = sys.removePath(path);
    if (failed) problems.push(`${path}: ${failed}`);
  }
  for (const path of plan.files) {
    const failed = sys.removeFile(path);
    if (failed) problems.push(`${path}: ${failed}`);
  }
  if (!left.length) return problems;
  if (keepRecord) {
    sys.writeLedger(bin, left);
    problems.push(`kept the record of ${left.map((e) => e.name).join(", ")}: \`castable players -D\` tries again`);
  } else {
    const how = removalsOf(left).map((r) => (r.command ? `${r.name} (${r.command})` : r.name));
    problems.push(`still installed, remove by hand: ${how.join(", ")}`);
  }
  return problems;
}

export const reset: Run = async (args) => {
  const bin = receiver();
  const f = parseFlags(args);
  const known = bin && facts(bin);
  if (!bin || !known) return 1;
  const plan = resetPlan(known);
  if (!plan.players.length && !plan.remove.length && !plan.files.length) {
    console.log("No reset changes planned.");
    for (const note of plan.notes) console.log(`  note: ${note}`);
    return 0;
  }
  console.log("castable reset will:");
  showReset(plan);
  for (const note of plan.notes) console.log(`  note: ${note}`);
  if (!(await confirm(f.yes))) {
    console.log("Nothing changed.");
    return 0;
  }
  return report(await runReset(bin, plan, true), "Reset. Run `castable` to set up again.");
};

export const uninstall: Run = async (args) => {
  const bin = receiver();
  const f = parseFlags(args);
  const known = bin && facts(bin);
  if (!bin || !known) return 1;
  const recorded = os === "linux" ? sys.readFirewallRules(bin) : undefined;
  const plan = uninstallPlan({
    ...known,
    receiver: bin,
    cli: sys.standalone ? process.execPath : null,
    firewalldOffline: recorded ? firewalldOffline(recorded) : false,
    ...(recorded ? { recorded } : {}),
  });
  console.log("castable uninstall will:");
  if (plan.firewall.length) showFirewallCommands(plan.firewall);
  showReset(plan.reset);
  for (const path of [...plan.extras, ...plan.programs]) console.log(`  · delete ${path}`);
  if (plan.folder) console.log(`  · delete ${plan.folder} once it's empty`);
  // Before the question: a note can change the answer (Linux rules are by port, so another app loses UDP 1900 too).
  for (const note of [...plan.reset.notes, ...plan.notes]) console.log(`  note: ${note}`);
  if (!(await confirm(f.yes && !plan.firewall.length, "Apply the uninstall plan shown above?"))) {
    console.log("Nothing changed.");
    return 0;
  }
  const problems = removeFirewallRules(bin, plan.firewall, recorded ?? [], "castable uninstall");
  // Before the records go: a pending Linux add or a stale Windows copy is offered once, apart from the owned rules.
  if (!problems.length) problems.push(...await reviewLeftovers(bin, recorded ?? [], "castable uninstall"));
  if (problems.length) return report(problems, "");
  problems.push(...await runReset(bin, plan.reset, false));
  for (const path of plan.extras) {
    const failed = sys.removeFile(path);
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
  return report(
    problems,
    os === "win32" && plan.programs.length
      ? "Castable is uninstalled. Its programs are deleted a moment after this window's command ends."
      : "Castable is uninstalled.",
  );
};

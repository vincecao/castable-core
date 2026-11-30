// castable firewall [--private]: let phones through this computer's firewall.
// castable firewall -D: take those rules out again (uninstall runs this too).

import { firewallPlan, undoFirewallPlan, type Step } from "../firewall.ts";
import { publicNetworks, thisOs as os } from "../help.ts";
import * as sys from "../system.ts";
import { askYes, confirm, lower, receiver, report, runStep, type Run } from "./io.ts";
import { parseFlags } from "./meta.ts";

/** The steps that take Castable's firewall rules out (for -D and uninstall). */
export const removeSteps = (bin: string): Step[] =>
  undoFirewallPlan({ os, receiver: bin, port: sys.savedPort(bin), has: sys.onPath, active: sys.firewallActive });

/**
 * What to say after the steps ran, when some networks are still Public:
 * the rule only covers Private networks, so no "Done" — phones there still
 * can't find the receiver. Points at step 1 in `castable help` (Windows:
 * the network is "Public"...). Null when every network is covered.
 */
export function publicLeftMessage(nets: string[]): string | null {
  if (!nets.length) return null;
  const names = nets.map((n) => `"${n}"`).join(", ");
  return (
    `${names} ${nets.length > 1 ? "are" : "is"} still set to Public, so phones on ${nets.length > 1 ? "those networks" : "that network"} ` +
    `still can't find the receiver: the firewall rule only covers Private networks. ` +
    `Set it to Private — step 1 in \`castable help\` (Settings › Network & internet › Wi-Fi (or Ethernet) › your network › Network profile type: Private).`
  );
}

/** Runs `steps`; the problems, if any. */
export const runSteps = (steps: Step[], again: string): string[] =>
  steps.flatMap((s) => {
    const failed = runStep(s, again);
    return failed ? [failed] : [];
  });

async function allow(bin: string, makePrivate: boolean): Promise<number> {
  // Networks still Public after the question: the Private-only rule doesn't
  // cover them, so "Done" would be the opposite of the truth.
  let stillPublic: string[] = [];
  if (os === "win32" && !makePrivate) {
    const nets = publicNetworks(sys.windowsNetworkLines());
    if (nets.length) {
      const names = nets.map((n) => `"${n}"`).join(", ");
      console.log(`${names} ${nets.length > 1 ? "are" : "is"} set to Public, so Windows hides this computer there.`);
      makePrivate = await askYes("Set it to Private too? Only do this on a home or work network you trust.");
      if (!makePrivate) stillPublic = nets;
    }
  }
  const plan = firewallPlan({ os, receiver: bin, port: sys.savedPort(bin), has: sys.onPath, active: sys.firewallActive, makePrivate });
  for (const step of plan.steps) {
    const failed = runStep(step, "castable firewall");
    if (failed) {
      console.error(`${failed} \`castable help\` shows the commands to run by hand.`);
      return 1;
    }
  }
  if (plan.steps.length) console.log(publicLeftMessage(stillPublic) ?? "Done. Phones on this network can find the receiver now: no restart needed.");
  for (const note of plan.notes) console.log(`  · ${note}`);
  return 0;
}

async function remove(bin: string, yes: boolean): Promise<number> {
  const steps = removeSteps(bin);
  if (!steps.length) {
    console.log("No firewall rules to remove here.");
    return 0;
  }
  console.log("castable firewall -D will:");
  for (const s of steps) console.log(`  · ${lower(s.say)}`);
  if (os === "linux") console.log("  note: the rules are by port, so another app that needs UDP 1900 loses it too.");
  if (!(await confirm(yes))) {
    console.log("Nothing changed.");
    return 0;
  }
  return report(runSteps(steps, "castable firewall -D"), "Castable's firewall rules are removed.");
}

export const firewall: Run = async (args) => {
  const bin = receiver();
  if (!bin) return 1;
  const f = parseFlags(args);
  return f.undo ? remove(bin, f.yes) : allow(bin, f.private);
};

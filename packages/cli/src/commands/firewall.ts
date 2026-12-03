// castable firewall: let phones through this computer's firewall.
// castable firewall -D: take those rules out again (uninstall runs this too).

import { firewallPlan, legacyLinuxFirewallRules, legacyWindowsFirewallPlan, LEGACY_FIREWALL_NOTE, linuxRemovalStep, linuxRemovalTargets, ruleKey, shellLine, TRACKED_FIREWALL_NOTE, undoFirewallPlan, type LinuxFirewallRemoval, type LinuxFirewallRule, type Step } from "../firewall.ts";
import { publicNetworks, thisOs as os } from "../help.ts";
import * as sys from "../system.ts";
import { confirm, receiver, report, runStep, type Run } from "./io.ts";
import { parseFlags } from "./meta.ts";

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
    `Only on a network you trust, set that specific connection to Private — step 1 in \`castable help\` (Settings › Network & internet › Wi-Fi (or Ethernet) › your network › Network profile type: Private).`
  );
}

export function showFirewallCommands(steps: readonly Step[]) {
  console.log("Review these firewall commands carefully before confirming:");
  for (const step of steps) {
    for (const command of step.preview ?? [shellLine(step)]) console.log(`  ${command}`);
  }
}

function removalExists(target: LinuxFirewallRemoval): boolean {
  return sys.firewallRuleExists(target, target.backend === "firewalld" ? target.store : undefined);
}

function alreadyAllowed(rule: LinuxFirewallRule): boolean {
  return sys.firewallRuleExists(rule) || (rule.backend === "firewalld" && sys.firewallRuleExists(rule, "runtime"));
}

export function firewalldOffline(rules: readonly LinuxFirewallRule[]): boolean {
  return rules.some((rule) => rule.backend === "firewalld") && sys.firewallActive("firewall-cmd") === false;
}

function runSteps(steps: Step[], again: string): string[] {
  return steps.flatMap((step) => {
    try {
      if (step.linux?.kind === "remove" && !removalExists(step.linux.target)) return [];
      const failed = runStep(step, again);
      return failed ? [`${step.say}: ${failed}`] : [];
    } catch (error) {
      return [`${step.say}: ${error}`];
    }
  });
}

/** Keep the record on failure so cleanup can be retried. */
export function removeFirewallRules(bin: string, steps: Step[], recorded: LinuxFirewallRule[], again: string): string[] {
  const problems = runSteps(steps, again);
  return problems.length ? problems : sys.forgetFirewallRules(bin, recorded);
}

async function allow(bin: string): Promise<number> {
  const stillPublic = os === "win32" ? publicNetworks(sys.windowsNetworkLines()) : [];
  const plan = firewallPlan({ os, receiver: bin, port: sys.savedPort(bin), has: sys.onPath, active: sys.firewallActive });
  let zone: string | undefined;
  const steps: { command: Step; rule?: LinuxFirewallRule }[] = [];
  if (plan.steps.some((step) => step.linux?.kind === "add")) console.log("Checking current firewall settings (read-only; may ask for your password).");
  for (const step of plan.steps) {
    if (step.linux?.kind !== "add") {
      steps.push({ command: step });
      continue;
    }
    const { backend, port } = step.linux.target;
    const rule: LinuxFirewallRule = backend === "ufw" ? { backend, port } : { backend, port, zone: zone ??= sys.firewalldZone() };
    if (alreadyAllowed(rule)) {
      console.log(`Already configured: ${step.say}.`);
      continue;
    }
    const command = rule.backend === "firewalld" ? { ...step, args: [...step.args, `--zone=${rule.zone}`] } : step;
    steps.push({ command, rule });
  }
  for (const note of plan.notes) console.log(`  · ${note}`);
  if (!steps.length) return 0;
  if (os === "linux") {
    console.log(zone ? `Scope: firewalld zone ${zone}. Confirm it covers only the trusted LAN.` :
      "Scope: all interfaces in UFW. Continue only if all attached networks are trusted; otherwise scope rules manually.");
  }
  showFirewallCommands(steps.map(({ command }) => command));
  if (!(await confirm(false, "Apply the firewall commands shown above?"))) {
    console.log("Nothing changed.");
    return 0;
  }
  for (const { command, rule } of steps) {
    // Recheck after the confirmation prompt so we never claim a rule an admin just added.
    if (rule && alreadyAllowed(rule)) continue;
    const finish = rule && sys.prepareFirewallRule(bin, rule);
    const failed = runStep(command, "castable firewall");
    finish?.(!failed);
    if (failed) {
      console.error(`${failed} \`castable help\` shows the commands to run by hand.`);
      return 1;
    }
  }
  console.log(publicLeftMessage(stillPublic) ?? "Firewall rules saved. Test discovery from the sender.");
  return 0;
}

async function remove(bin: string): Promise<number> {
  const recorded = os === "linux" ? sys.readFirewallRules(bin) : undefined;
  const rules = recorded ?? [];
  const steps = undoFirewallPlan(os === "linux" ? { os, rules, offline: firewalldOffline(rules) } : { os, receiver: bin });
  if (os === "linux") console.log(`  note: ${recorded ? TRACKED_FIREWALL_NOTE : LEGACY_FIREWALL_NOTE}`);
  if (os === "win32") console.log("Older rules for this executable can be reviewed separately with `castable firewall -D --legacy`.");
  if (!steps.length) {
    console.log(recorded ? "No recorded firewall rules to remove." : "No firewall removal commands found.");
    return 0;
  }
  showFirewallCommands(steps);
  if (os === "linux") console.log("These rules are shared by port; check that no other app still needs them.");
  if (!(await confirm(false, "Remove the firewall rules shown above?"))) {
    console.log("Nothing changed.");
    return 0;
  }
  return report(removeFirewallRules(bin, steps, recorded ?? [], "castable firewall -D"), "Castable's firewall rules are removed.");
}

async function removeLegacy(bin: string): Promise<number> {
  if (os === "darwin") {
    return report(["Use `castable firewall -D` to remove the executable's macOS firewall entry."], "");
  }
  let steps: Step[];
  if (os === "win32") {
    const rules = sys.windowsLegacyFirewallRules(bin);
    for (const rule of rules) console.log(`  ${JSON.stringify(rule.DisplayName)} (${JSON.stringify(rule.Name)})`);
    steps = rules.length ? [legacyWindowsFirewallPlan(bin, rules.map((rule) => rule.Name))] : [];
    console.log("Legacy cleanup removes local rules for this exact executable, including first-run rules. Check with your administrator before removing any policy they set.");
  } else {
    console.log("Checking for older rules at the current TCP port and UDP 1900 (read-only; may ask for your password).");
    const offline = sys.firewallActive("firewall-cmd") === false;
    const firewalld = sys.onPath(offline ? "firewall-offline-cmd" : "firewall-cmd");
    const zone = firewalld ? sys.firewalldZone(offline) : undefined;
    const port = sys.savedPort(bin);
    const tracked = new Set(sys.readFirewallRules(bin)?.map(ruleKey));
    const candidates = legacyLinuxFirewallRules(port, sys.onPath("ufw"), zone).filter((rule) => !tracked.has(ruleKey(rule)));
    steps = linuxRemovalTargets(candidates, offline).filter(removalExists).map(linuxRemovalStep);
    console.log("Ownership of these older rules is unknown. Remove them only if you recognize them; check old ports and zones separately.");
  }
  if (!steps.length) {
    console.log("No matching legacy firewall rules to remove.");
    return 0;
  }
  showFirewallCommands(steps);
  if (!(await confirm(false, "Remove the legacy firewall rules shown above?"))) {
    console.log("Nothing changed.");
    return 0;
  }
  return report(runSteps(steps, "castable firewall -D --legacy"), "Legacy firewall cleanup finished.");
}

export const firewall: Run = async (args) => {
  const bin = receiver();
  if (!bin) return 1;
  const f = parseFlags(args);
  if (f.undo && f.rest.length === 1 && f.rest[0] === "--legacy") return removeLegacy(bin);
  if (f.rest.length) return report(["Unsupported firewall arguments. Select a trusted network in system settings; Castable does not change network profiles."], "");
  return f.undo ? remove(bin) : allow(bin);
};

// castable firewall: let phones through this computer's firewall.
// castable firewall -D: take those rules out again (uninstall runs this too).

import { firewallPlan, legacyLinuxRemovalTargets, legacyWindowsFirewallPlan, LEGACY_FIREWALL_NOTE, linuxMigrationPlan, linuxRemovalStep, linuxRemovalTargets, removalKey, shellLine, staleWindowsFirewallPlan, TRACKED_FIREWALL_NOTE, undoFirewallPlan, type LinuxFirewallRemoval, type LinuxFirewallRule, type Step } from "../firewall.ts";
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
  return sys.firewallRuleExists(rule, rule.scope);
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

/**
 * Rules this command may have left but cannot prove are still its own: an interrupted Linux add
 * (the process ended before the record was kept) or Windows rules for a copy of Castable that
 * no longer exists. Listed apart from the owned rules, default No, and only matches that still
 * exist in the firewall are offered.
 */
export async function reviewLeftovers(bin: string, recorded: readonly LinuxFirewallRule[], again: string): Promise<string[]> {
  let steps: Step[];
  let explain: string;
  let settle = (): string[] => [];
  try {
    if (os === "linux") {
      const pending = sys.readPendingFirewallRules(bin);
      if (!pending.length) return [];
      console.log("Checking for firewall changes that were interrupted (read-only; may ask for your password).");
      const offline = firewalldOffline(pending);
      const owned = new Set(linuxRemovalTargets(recorded, offline).map(removalKey));
      steps = linuxRemovalTargets(pending, offline)
        .filter((target) => !owned.has(removalKey(target)) && removalExists(target))
        .map(linuxRemovalStep);
      settle = () => sys.forgetPendingFirewallRules(bin);
      if (!steps.length) return settle();
      explain = "An earlier `castable firewall` was interrupted before it kept a record. Castable cannot tell whether it or an administrator added these, so it removes them only if you confirm.";
    } else if (os === "win32") {
      let rules: ReturnType<typeof sys.windowsStaleFirewallRules>;
      try {
        rules = sys.windowsStaleFirewallRules();
      } catch (error) {
        // Nothing here is owned or recorded, so a failed look must not strand cleanup or uninstall.
        console.warn(`Couldn't check for rules left by moved copies (${error}). Run \`castable firewall -D\` again to review them.`);
        return [];
      }
      if (!rules.length) return [];
      for (const rule of rules) console.log(`  ${JSON.stringify(rule.DisplayName)} (${JSON.stringify(rule.Name)}) for ${rule.Program}`);
      steps = [staleWindowsFirewallPlan(rules.map((rule) => rule.Name))];
      explain = "Castable made these rules for copies of castable-receiver.exe that no longer exist at those paths (moved or deleted). If one of those copies is only offline, such as on another drive, answer No.";
    } else {
      return [];
    }
  } catch (error) {
    return [`Could not check for leftover firewall rules: ${error}`];
  }
  console.log(explain);
  showFirewallCommands(steps);
  if (!(await confirm(false, "Remove the leftover firewall rules shown above?"))) {
    console.log("Left unchanged.");
    return [];
  }
  const problems = runSteps(steps, again);
  return problems.length ? problems : settle();
}

async function allow(bin: string): Promise<number> {
  const stillPublic = os === "win32" ? publicNetworks(sys.windowsNetworkLines()) : [];
  const port = sys.savedPort(bin);
  const detected = os === "linux" ? sys.lanSubnets(bin) : undefined;
  const plan = firewallPlan({ os, receiver: bin, port, has: sys.onPath, active: sys.firewallActive,
    ...(detected ? { lanSubnets: detected } : {}),
  });
  let zone: string | undefined;
  const subnets = new Set<string>();
  const steps: { command: Step; rule?: LinuxFirewallRule }[] = [];
  const desired: LinuxFirewallRule[] = [];
  if (plan.steps.some((step) => step.linux?.kind === "add")) console.log("Checking current firewall settings (read-only; may ask for your password).");
  for (const step of plan.steps) {
    if (step.linux?.kind !== "add") {
      steps.push({ command: step });
      continue;
    }
    const { target } = step.linux;
    subnets.add(target.cidr);
    const rule: LinuxFirewallRule = target.backend === "ufw"
      ? target
      : { ...target, zone: zone ??= sys.firewalldZone() };
    desired.push(rule);
    if (alreadyAllowed(rule)) {
      console.log(`Already configured: ${step.say}.`);
      continue;
    }
    const command = rule.backend === "firewalld" ? { ...step, args: [...step.args, `--zone=${rule.zone}`] } : step;
    steps.push({ command, rule });
  }
  for (const note of plan.notes) console.log(`  · ${note}`);
  const usesUfw = plan.steps.some((step) => step.linux?.kind === "add" && step.linux.target.backend === "ufw");
  const deferred: string[] = [];
  let oldRecords: LinuxFirewallRule[] = [];
  let migration: Step[] = [];
  if (os === "linux") {
    const recorded = sys.readFirewallRules(bin) ?? [];
    const selected = recorded.filter((rule) => rule.backend === "ufw" ? usesUfw : rule.zone === zone);
    if (recorded.some((rule) => !rule.cidr && !selected.includes(rule))) {
      deferred.push("Recorded unrestricted rules outside the selected backend or zone were left unchanged. Review them with `castable firewall -D` before using Castable.");
    }
    const owned = new Set(linuxRemovalTargets(selected, false).map(removalKey));
    const candidates = legacyLinuxRemovalTargets(port, usesUfw, zone, false).filter((target) => {
      // The shared firewalld service can also be used by another app or allow IPv6.
      if (target.backend !== "firewalld" || target.port || target.legacySsdpPort || owned.has(removalKey(target))) return true;
      if (removalExists(target) && !deferred.some((note) => note.includes("--legacy"))) {
        deferred.push("An unrecorded firewalld SSDP service was left unchanged. Review it separately with `castable firewall -D --legacy`.");
      }
      return false;
    });
    const replacements = linuxMigrationPlan(selected, candidates, false, detected?.some((cidr) => subnets.has(cidr)) ? subnets : undefined);
    oldRecords = replacements.records;
    migration = replacements.steps.filter((step) => step.linux?.kind === "remove" && removalExists(step.linux.target));
    if (zone) console.log(`firewalld zone: ${zone}. The saved and running configurations are changed without a reload.`);
  }
  if (!steps.length && !migration.length) {
    const problems = [...sys.forgetFirewallRules(bin, oldRecords), ...deferred];
    return problems.length ? report(problems, "") : 0;
  }
  if (migration.length) {
    console.log("After adding scoped rules, Castable will remove the older rules shown below. Unrecorded matches might belong to another app or administrator; check the commands before confirming.");
  }
  showFirewallCommands([...steps.map(({ command }) => command), ...migration]);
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
      console.error(`${failed} \`castable help\` shows the commands to run by hand. Run \`castable firewall\` again to add only what is still missing.`);
      return 1;
    }
  }
  if (migration.length && desired.some((rule) => !alreadyAllowed(rule))) {
    return report(["Scoped rules changed while applying the plan. Older rules were left in place; run `castable firewall` again."], "");
  }
  const problems = [...removeFirewallRules(bin, migration, oldRecords, "castable firewall"), ...deferred];
  if (problems.length) return report(problems, "");
  console.log(publicLeftMessage(stillPublic) ?? "Firewall rules saved. Test discovery from the sender.");
  return 0;
}

async function remove(bin: string): Promise<number> {
  const recorded = os === "linux" ? sys.readFirewallRules(bin) : undefined;
  const rules = recorded ?? [];
  const steps = undoFirewallPlan(os === "linux" ? { os, rules, offline: firewalldOffline(rules) } : { os, receiver: bin });
  if (os === "linux") console.log(`  note: ${recorded ? TRACKED_FIREWALL_NOTE : LEGACY_FIREWALL_NOTE}`);
  if (os === "win32") console.log("Older rules for this executable can be reviewed separately with `castable firewall -D --legacy`.");
  let removed = false;
  if (!steps.length) {
    console.log(recorded ? "No recorded firewall rules to remove." : "No firewall removal commands found.");
  } else {
    showFirewallCommands(steps);
    if (os === "linux") console.log("These rules are shared by port; check that no other app still needs them.");
    if (!(await confirm(false, "Remove the firewall rules shown above?"))) {
      console.log("Nothing changed.");
      return 0;
    }
    const problems = removeFirewallRules(bin, steps, rules, "castable firewall -D");
    if (problems.length) return report(problems, "");
    removed = true;
  }
  const leftovers = await reviewLeftovers(bin, rules, "castable firewall -D");
  return leftovers.length || removed ? report(leftovers, "Castable's firewall rules are removed.") : 0;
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
    const tracked = new Set(linuxRemovalTargets(sys.readFirewallRules(bin) ?? [], offline).map(removalKey));
    const candidates = legacyLinuxRemovalTargets(port, sys.onPath("ufw"), zone, offline);
    steps = candidates.filter((target) => !tracked.has(removalKey(target)) && removalExists(target)).map(linuxRemovalStep);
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

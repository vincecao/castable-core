// castable players                 the players here, which one is in use, which Castable installed
// castable players install NAME    install it (brew or winget), record it, switch to it
// castable players use NAME        switch to it
// castable players -D [NAME]       uninstall what Castable installed (all, or NAME)
//
// Setup's `i` installs through the same primitives (sys.installPlayer +
// sys.recordInstalled), and reset removes through `removeInstalled`.

import {
  fallbackPlayer,
  installPlan,
  playersText,
  removalLine,
  removalsOf,
  removalStep,
  type PlayerRemoval,
} from "../players.ts";
import * as sys from "../system.ts";
import { missingRunner, playerChoices } from "../wizard.ts";
import { confirm, receiver, report, runPackage, type Run } from "./io.ts";
import { parseFlags } from "./meta.ts";

const current = (bin: string) => sys.readSettings(sys.settingsPath(bin)).player;

/** Switches the receiver to `name` (keeps every other setting). */
function use(bin: string, name: string): number {
  const choice = playerChoices(sys.listPlayers(bin)).find((p) => p.name === name);
  if (!choice) {
    console.error(`No player called ${name} here. \`castable players\` lists them.`);
    return 1;
  }
  if (!choice.installed) {
    console.error(`${name} isn't installed: \`castable players install ${name}\` installs it and switches to it.`);
    return 1;
  }
  try {
    sys.updateSettings(bin, { player: name });
  } catch (e) {
    console.error(`Couldn't switch to ${name} (${e instanceof Error ? e.message : e}).`);
    return 1;
  }
  console.log(`Using ${name}. A running \`castable start\` picks it up when restarted (s, then save).`);
  return 0;
}

async function install(bin: string, name: string): Promise<number> {
  const players = sys.listPlayers(bin);
  const runners = sys.availableRunners();
  const choice = players.find((p) => p.name === name);
  const plan = installPlan(players, name, runners, missingRunner(choice, runners));
  switch (plan.kind) {
    case "unknown":
      console.error(`No player called ${name} for this computer. Players here: ${plan.known.join(", ")}.`);
      return 1;
    case "installed":
      console.log(`${name} is already installed.`);
      return use(bin, name);
    case "by-hand":
      console.log(`Castable can't install ${name} itself${plan.why ? ` (${plan.why})` : ""}.`);
      if (plan.how) console.log(`Install it with: ${plan.how}\nthen run \`castable players use ${name}\`.`);
      return 1;
    case "run": {
      const failed = await runPackage(plan.command);
      if (failed) {
        console.error(failed);
        return 1;
      }
      try {
        sys.recordInstalled(bin, name, plan.command);
      } catch (e) {
        console.error(
          `${name} is installed, but Castable couldn't record it (${e instanceof Error ? e.message : e}), so \`castable players -D\` won't know to take it back.`,
        );
        return 1;
      }
      return use(bin, name);
    }
  }
}

/**
 * Uninstalls players Castable installed, and forgets them; a removed player
 * that was in use is replaced by the best one left. The problems, if any.
 */
export async function removeInstalled(bin: string, removals: readonly PlayerRemoval[]): Promise<string[]> {
  const problems: string[] = [];
  let players: ReturnType<typeof sys.listPlayers> | null;
  try {
    players = sys.listPlayers(bin);
  } catch {
    players = null;
  }
  /**
   * A removed player that was in use is replaced by the best one left. A
   * receiver or settings failure is a problem, not a throw, so the rest of
   * the removals (and a reset built on them) still run.
   */
  const switchAway = (name: string): boolean => {
    let inUse: boolean;
    try {
      inUse = current(bin) === name;
    } catch (e) {
      problems.push(`${name}: couldn't check which player is in use (${e instanceof Error ? e.message : e}), so the setting was left alone`);
      return false;
    }
    if (!inUse) return true;
    try {
      const next = fallbackPlayer(sys.listPlayers(bin), name);
      sys.updateSettings(bin, { player: next });
      console.log(`  ${name} was in use: switched to ${next}.`);
      return true;
    } catch (e) {
      problems.push(`${name}: was in use, but switching away failed (${e instanceof Error ? e.message : e})`);
      return false;
    }
  };
  /** Forgets the ledger entry; a write failure is a problem, not a throw. */
  const forget = (name: string): void => {
    try {
      sys.forgetInstalled(bin, name);
    } catch (e) {
      problems.push(`${name}: couldn't forget it (${e instanceof Error ? e.message : e})`);
    }
  };
  for (const r of removals) {
    const { name } = r;
    const step = removalStep(r, players);
    switch (step.kind) {
      case "by-hand":
        problems.push(`${name}: Castable can't remove it itself; remove it as you would any app`);
        continue;
      case "run": {
        const failed = await runPackage(step.command);
        if (failed) {
          problems.push(failed);
          continue;
        }
        break;
      }
      case "forget":
        console.log(`  ${name} is already gone.`);
        break;
    }
    if (switchAway(name)) forget(name);
  }
  return problems;
}

async function remove(bin: string, names: string[], yes: boolean): Promise<number> {
  const ledger = sys.readLedger(bin);
  const unknown = names.filter((n) => !ledger.some((e) => e.name === n));
  for (const n of unknown) {
    console.log(`Castable didn't install ${n}, so it leaves it: remove it as you would any app.`);
  }
  const chosen = ledger.filter((e) => names.length === 0 || names.includes(e.name));
  if (!chosen.length) {
    if (!names.length) console.log("Castable hasn't installed any players.");
    return unknown.length ? 1 : 0;
  }
  const removals = removalsOf(chosen);
  console.log("castable players -D will:");
  for (const r of removals) console.log(`  · ${removalLine(r)}`);
  if (!(await confirm(yes))) {
    console.log("Nothing changed.");
    return 0;
  }
  return report(await removeInstalled(bin, removals), "Done.");
}

export const players: Run = async (args) => {
  const bin = receiver();
  if (!bin) return 1;
  const f = parseFlags(args);
  if (f.undo) return remove(bin, f.rest, f.yes);
  const [verb, name] = f.rest;
  if (verb === "install" && name) return install(bin, name);
  if (verb === "use" && name) return use(bin, name);
  if (verb) {
    console.error("Usage: castable players [install NAME | use NAME | -D [NAME]]");
    return 1;
  }
  console.log(playersText(sys.listPlayers(bin), sys.readLedger(bin), current(bin)));
  return 0;
};

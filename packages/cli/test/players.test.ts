import { test } from "node:test";
import assert from "node:assert/strict";
import { COMMANDS, commandsText, parseFlags, statusKeys, USAGE } from "../src/commands/meta.ts";
import { fallbackPlayer, installPlan, parseLedger, playersText, removalLine, removalsOf, removalStep, removeCommand, withInstalled, without } from "../src/players.ts";
import { patchToml, type PlayerInfo } from "../src/wizard.ts";

const players: PlayerInfo[] = [
  { name: "iina", description: "", control: "full", availableHere: true, installed: false, recommended: true, install: "brew install --cask iina" },
  { name: "mpv", description: "", control: "full", availableHere: true, installed: true, install: "brew install mpv" },
  { name: "vlc", description: "", control: "full", availableHere: true, installed: false, install: "sudo apt install vlc" },
  { name: "ffplay", description: "", control: "launch", availableHere: true, installed: true },
  { name: "mpc-hc", description: "", control: "launch", availableHere: false, installed: false, install: "winget install clsid2.mpc-hc" },
];

test("what Castable installed, it can take back with the matching command", () => {
  assert.equal(removeCommand("brew install --cask iina"), "brew uninstall --cask iina");
  assert.equal(removeCommand("brew install mpv"), "brew uninstall mpv");
  assert.equal(removeCommand("winget install shinchiro.mpv"), "winget uninstall --id shinchiro.mpv --exact");
  assert.equal(removeCommand("sudo apt install mpv"), null, "Castable never runs sudo: that's yours to remove");
  assert.equal(removeCommand("https://iina.io"), null);
});

test("a recorded player already removed by hand is forgotten, not removed forever", () => {
  const [mpv, mystery] = removalsOf([
    { name: "mpv", install: "brew install mpv", at: "" },
    { name: "vlc", install: "sudo apt install vlc", at: "" },
  ]);
  assert.deepEqual(removalStep(mpv!, players), { kind: "run", command: "brew uninstall mpv" }, "installed: run brew uninstall");
  assert.deepEqual(removalStep({ name: "iina", command: "brew uninstall --cask iina" }, players), { kind: "forget" }, "not installed any more");
  assert.deepEqual(removalStep(mystery!, players), { kind: "forget" });
  assert.deepEqual(removalStep({ name: "ffplay", command: null }, players), { kind: "by-hand" });
  assert.deepEqual(removalStep(mpv!, null), { kind: "run", command: "brew uninstall mpv" }, "players unknown: try rather than guess");
  assert.equal(removalLine(mpv!), "uninstall mpv (brew uninstall mpv)");
  assert.equal(removalLine(mystery!), "uninstall vlc (by hand)");
});

test("the ledger records one entry per player and survives junk", () => {
  const a = { name: "iina", install: "brew install --cask iina", at: "1" };
  let ledger = withInstalled([], a);
  ledger = withInstalled(ledger, { ...a, at: "2" });
  assert.deepEqual(ledger, [{ ...a, at: "2" }]);
  assert.deepEqual(without(ledger, "iina"), []);
  assert.deepEqual(parseLedger(JSON.stringify(ledger)), ledger);
  assert.deepEqual(parseLedger("not json"), []);
  assert.deepEqual(parseLedger('[{"name":1}]'), []);
  assert.deepEqual(parseLedger(null), []);
});

test("install: run it when brew or winget can, else say how; other OSes' players are unknown", () => {
  assert.deepEqual(installPlan(players, "iina", ["brew"], null), { kind: "run", command: "brew install --cask iina" });
  assert.deepEqual(installPlan(players, "mpv", ["brew"], null), { kind: "installed" });
  assert.deepEqual(installPlan(players, "vlc", ["brew"], null), { kind: "by-hand", how: "sudo apt install vlc", why: null });
  assert.equal(installPlan(players, "iina", [], "Homebrew isn't installed").kind, "by-hand");
  assert.equal(installPlan(players, "mpc-hc", ["winget"], null).kind, "unknown");
});

test("removing the player in use falls back to the best one left", () => {
  assert.equal(fallbackPlayer(players, "mpv"), "ffplay");
  assert.equal(fallbackPlayer([players[1]!], "mpv"), "log");
});

test("the players list marks the one in use and what Castable installed", () => {
  const text = playersText(players, [{ name: "mpv", install: "brew install mpv", at: "" }], "mpv");
  assert.match(text, /mpv\s+in use\s+full control · installed by Castable/);
  assert.match(text, /iina\s+not installed\s+full control · recommended/);
  assert.ok(!text.includes("mpc-hc"), "other OSes' players are left out");
});

test("settings change only the keys given: comments, font and tables stay", () => {
  const before = '# mine\nname = "Den"\nfont = "Songti SC"\nplayer = "mpv"\n\n[players.extra]\nplayer = "keep me"\n';
  const after = patchToml(before, { player: "iina", port: 0 });
  assert.equal(after, '# mine\nname = "Den"\nfont = "Songti SC"\nplayer = "iina"\n\nport = 0\n[players.extra]\nplayer = "keep me"\n');
  assert.match(patchToml(null, { name: 'A "B"' }), /^# Written by `castable setup`.*\nname = "A \\"B\\""\n$/s);
});

test("one command table drives the flags, usage, help and status keys", () => {
  assert.deepEqual(parseFlags(["-D", "mpv", "--yes"]), { undo: true, yes: true, private: false, rest: ["mpv"] });
  assert.deepEqual(parseFlags(["--delete"]).undo, true);
  for (const c of COMMANDS) {
    assert.ok(USAGE.includes(c.name), c.name);
    assert.ok(commandsText().includes(`castable ${c.name}`), c.name);
  }
  assert.match(commandsText(), /castable firewall -D\s+remove those firewall rules again/);
  assert.match(commandsText(), /castable players -D \[NAME\]/);
  const keys = COMMANDS.flatMap((c) => ("key" in c ? [c.key] : []));
  assert.equal(new Set(keys).size, keys.length, "no two commands share a key");
  for (const k of ["n", "q", "l", "r", "o", " ", "m", "j", "k"]) assert.ok(!keys.includes(k as never), `${k} is taken by the status`);
  assert.match(statusKeys(), /s setup · p players · f firewall · x reset · u uninstall · h help/);
});

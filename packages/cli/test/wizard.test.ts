import { test } from "node:test";
import assert from "node:assert/strict";
import { initial, installFailure, missingRunner, reduce, runnableInstall, toToml, playerChoices, type Key, type PlayerInfo, type State } from "../src/wizard.ts";

const players: PlayerInfo[] = [
  { name: "ffplay", description: "", control: "launch", availableHere: true, installed: true },
  { name: "iina", description: "", control: "full", availableHere: false, installed: false },
  { name: "mpv", description: "", control: "full", availableHere: true, installed: true },
  { name: "vlc", description: "", control: "full", availableHere: true, installed: false },
];

const press = (s: State, ...keys: (Key | string)[]) =>
  keys.reduce<State>(
    (st, k) =>
      reduce(
        st,
        typeof k === "string"
          ? k === "\n"
            ? { type: "enter" }
            : { type: "char", char: k }
          : k,
      ),
    s,
  );
const down: Key = { type: "down" };
const enter: Key = { type: "enter" };
const back: Key = { type: "back" };
const erase: Key = { type: "erase" };

test("installed, fully controllable players come first; other OSes are hidden", () => {
  assert.deepEqual(playerChoices(players).map((p) => p.name), ["mpv", "ffplay", "vlc", "log"]);
});

test("the happy path: keep the name, take mpv, automatic port, save and start", () => {
  const s = press(initial(players, {}, "Castable (mac)"), enter, enter, enter, enter);
  assert.deepEqual(s.step, { kind: "done", start: true });
  assert.deepEqual(s.draft, { name: "Castable (mac)", player: "mpv", port: 49494, log: "pretty" });
});

test("typing a name, a custom port, and going back", () => {
  let s = initial(players, {}, "X");
  s = press(s, erase, "L", "i", "v", "i", "n", "g", " ", "r", "o", "o", "m", enter);
  assert.equal(s.draft.name, "Living room");
  s = press(s, down, enter); // ffplay
  assert.equal(s.draft.player, "ffplay");
  s = press(s, down, down, enter, "8", "0", enter); // type 80: refused
  assert.match(s.error ?? "", /1024 to 65535/);
  s = press(s, erase, erase, "4", "9", "1", "5", "3", enter);
  assert.equal(s.draft.port, 49153);
  s = press(s, back, back); // review -> port -> player
  assert.equal(s.step.kind, "player");
});

test("a player that isn't installed can't be picked", () => {
  const s = press(initial(players, {}, "X"), enter, down, down, enter); // vlc
  assert.equal(s.step.kind, "player");
  assert.match(s.error ?? "", /vlc isn't installed/);
});

test("an empty name is refused; existing settings are the defaults", () => {
  const s = press(initial(players, { name: "Den", player: "ffplay", port: 49152 }, "X"), erase, erase, erase, enter);
  assert.match(s.error ?? "", /Type a name/);
  const t = initial(players, { name: "Den", player: "ffplay", port: 49152 }, "X");
  const r = press(t, enter, enter, enter, down, enter);
  assert.deepEqual(r.step, { kind: "done", start: false });
  assert.deepEqual(r.draft, { name: "Den", player: "ffplay", port: 49152, log: "pretty" });
});

test("the settings file escapes quotes and backslashes", () => {
  const toml = toToml({ name: 'Lineng\'s "TV"', player: 'C:\\mpv {url}', port: 0, log: "json" });
  assert.match(toml, /name = "Lineng's \\"TV\\""/);
  assert.match(toml, /player = "C:\\\\mpv \{url\}"/);
});

test("a name longer than the receiver takes is refused here", () => {
  const long = { type: "char", char: "x".repeat(65) } as Key;
  const s = press(initial(players, {}, "X"), ...Array<Key>(10).fill(erase), long, enter);
  assert.match(s.error ?? "", /64 characters/);
});

test("a hand-edited settings file with comments reads back", async () => {
  const { readSettings } = await import("../src/system.ts");
  const { mkdtempSync, writeFileSync } = await import("node:fs");
  const { join } = await import("node:path");
  const { tmpdir } = await import("node:os");
  const file = join(mkdtempSync(join(tmpdir(), "castable-")), "config.toml");
  writeFileSync(file, 'name = "Den \\"TV\\""   # shown on phones\nplayer = "mpv"      # see --players\nport = 49494 # fixed\nlog = "json"\n');
  assert.deepEqual(readSettings(file), { name: 'Den "TV"', player: "mpv", port: 49494, log: "json" });
});

test("the recommended player is listed first even when missing, and says how to install it", () => {
  const mpv: PlayerInfo = { name: "mpv", description: "", control: "full", availableHere: true, installed: false, recommended: true, install: "brew install mpv" };
  const list = [players[0]!, mpv];
  assert.deepEqual(playerChoices(list).map((p) => p.name), ["mpv", "ffplay", "log"]);
  const s = initial(list, {}, "Castable (mac)");
  assert.equal(s.draft.player, "ffplay");
  const onMpv = press(s, enter, { type: "up" }, enter);
  assert.equal(onMpv.step.kind, "player");
  assert.match(onMpv.error ?? "", /Press i to install/);
});

test("i installs the player under the cursor, then it can be picked", () => {
  const missing: PlayerInfo = { name: "mpv", description: "", control: "full", availableHere: true, installed: false, recommended: true, install: "brew install mpv" };
  let s = press(initial([players[0]!, missing], {}, "x"), enter, { type: "up" }, "i");
  assert.deepEqual(s.step, { kind: "install", player: "mpv", command: "brew install mpv", cursor: 0, status: "running", last: "brew install mpv", tail: [], building: false });
  s = reduce(s, { type: "install-output", line: "==> Pouring mpv" });
  assert.equal(s.step.kind === "install" && s.step.last, "==> Pouring mpv");
  s = reduce(s, { type: "install-finished", ok: true, players: [players[0]!, { ...missing, installed: true }] });
  assert.deepEqual(s.step, { kind: "player", cursor: 0 });
  s = press(s, enter);
  assert.equal(s.draft.player, "mpv");
});

test("a failed install says so and goes back; sudo commands aren't run", () => {
  const missing: PlayerInfo = { name: "mpv", description: "", control: "full", availableHere: true, installed: false, recommended: true, install: "brew install mpv" };
  let s = press(initial([missing], {}, "x"), enter, { type: "up" }, "i");
  s = reduce(s, { type: "install-finished", ok: false, players: [missing] });
  assert.equal(s.step.kind === "install" && s.step.status, "failed");
  assert.match(s.error ?? "", /brew install mpv failed/);
  assert.equal(press(s, enter).step.kind, "player");
  const apt = { ...missing, install: "sudo apt install mpv" };
  assert.equal(press(initial([apt], {}, "x"), enter, { type: "up" }, "i").step.kind, "player");
});

test("an install whose player vanished from the list is a failure, not another player's success", () => {
  const missing: PlayerInfo = { name: "mpv", description: "", control: "full", availableHere: true, installed: false, recommended: true, install: "brew install mpv" };
  let s = press(initial([players[0]!, missing], {}, "x"), enter, { type: "up" }, "i");
  s = reduce(s, { type: "install-finished", ok: true, players: [players[0]!] });
  assert.equal(s.step.kind === "install" && s.step.status, "failed");
  assert.match(s.error ?? "", /still isn't found/);
});

test("Esc stops a running install; compiling from source is noticed", () => {
  const missing: PlayerInfo = { name: "mpv", description: "", control: "full", availableHere: true, installed: false, recommended: true, install: "brew install mpv" };
  let s = press(initial([players[0]!, missing], {}, "x"), enter, { type: "up" }, "i");
  s = reduce(s, { type: "install-output", line: "==> 52 homebrew/core formulae that would build from source" });
  assert.equal(s.step.kind === "install" && s.step.building, true);
  s = reduce(s, { type: "install-output", line: "==> Pouring ncurses--6.6.sonoma.bottle.tar.gz" });
  assert.equal(s.step.kind === "install" && s.step.building, true, "stays noticed");
  s = press(s, back);
  assert.deepEqual(s.step, { kind: "player", cursor: 0 });
  assert.match(s.error ?? "", /Stopped brew install mpv/);
  // The killed installer's exit arrives after: ignored.
  assert.equal(reduce(s, { type: "install-finished", ok: false, players: [missing] }), s);
});

test("without the package manager, i isn't offered and the screen says what to install first", () => {
  const missing: PlayerInfo = { name: "iina", description: "", control: "full", availableHere: true, installed: false, recommended: true, install: "brew install --cask iina" };
  const s = press(initial([players[0]!, missing], {}, "x", []), enter, { type: "up" });
  assert.equal(runnableInstall(missing, s.runners), null);
  assert.match(missingRunner(missing, s.runners) ?? "", /brew\.sh/);
  assert.equal(press(s, "i").step.kind, "player", "i does nothing");
  assert.match(press(s, enter).error ?? "", /Homebrew isn't installed: get it from brew\.sh\. Then run brew install --cask iina/);
  assert.equal(runnableInstall(missing, ["brew"]), "brew install --cask iina");
});

test("a failed install keeps the installer's last lines, names the likely cause, and i tries again", () => {
  const missing: PlayerInfo = { name: "mpv", description: "", control: "full", availableHere: true, installed: false, recommended: true, install: "brew install mpv" };
  let s = press(initial([players[0]!, missing], {}, "x"), enter, { type: "up" }, "i");
  for (const line of ["==> Fetching mpv", "==> Downloading git-htmldocs", "curl: (35) Recv failure: Connection reset by peer", "Error: Failed to download resource"]) {
    s = reduce(s, { type: "install-output", line });
  }
  s = reduce(s, { type: "install-finished", ok: false, reason: "exited with 1", players: [players[0]!, missing] });
  assert.equal(s.step.kind === "install" && s.step.status, "failed");
  assert.equal(s.step.kind === "install" && s.step.tail.length, 4);
  assert.equal(s.error, "brew install mpv failed (exited with 1). A download failed. Check the internet connection, then press i to try again.");
  const again = press(s, "i");
  assert.deepEqual(again.step, { kind: "install", player: "mpv", command: "brew install mpv", cursor: 0, status: "running", last: "brew install mpv", tail: [], building: false });
  assert.equal(again.error, null);
});

test("install failures say the likely cause, whichever package manager it was", () => {
  const cause = (reason: string, ...tail: string[]) => installFailure("x", reason, tail).replace(/^x failed \([^)]*\)\. /, "");
  assert.match(cause("exited with 2316632107", "Installer failed: 0x800704c7"), /cancelled/);
  assert.match(cause("exited with 1", "Error: Permission denied @ apply2files - /usr/local/lib"), /allowed to write/);
  assert.match(cause("exited with 1", "Error: No available formula with the name \"mpvv\"."), /doesn't know this package/);
  assert.match(cause("exited with 1", "Error: Another `brew install` process is already running."), /Another install is running/);
  assert.match(cause("exited with 1", "No space left on device"), /disk is full/);
  assert.match(cause("couldn't start brew: spawn brew ENOENT"), /Run it in a terminal/);
  assert.equal(installFailure("x", undefined, []), "x failed. Run it in a terminal to see the whole output, or pick another player.");
});

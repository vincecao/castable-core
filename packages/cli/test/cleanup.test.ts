import { test } from "node:test";
import assert from "node:assert/strict";
import { encodePs, firewallPlan, legacyLinuxFirewallRules, legacyWindowsFirewallPlan, undoFirewallPlan, windowsAdminLines } from "../src/firewall.ts";
import { resetPlan, uninstallPlan, type UninstallFacts } from "../src/cleanup.ts";

const none = () => false;

test("Windows firewall limits Castable media ingress to Private local subnets", () => {
  const facts = { os: "win32" as const, receiver: "C:\\Users\\Ann's PC\\castable-receiver.exe", port: 50000, has: none };
  const [step] = firewallPlan(facts).steps;
  const outer = Buffer.from(step!.args.at(-1)!, "base64").toString("utf16le");
  assert.match(outer, /Start-Process powershell.exe -Verb RunAs/);
  const lines = windowsAdminLines(facts.receiver, facts.port);
  assert.deepEqual(step!.preview, lines, "the preview must show the exact elevated changes");
  assert.ok(outer.includes(encodePs(["$ErrorActionPreference = 'Stop'", "try {", ...lines.map((l) => `  ${l}`), "  exit 0", "} catch { exit 1 }"].join("\n"))));
  assert.match(lines[0]!, /-Name 'Castable\.DLNA\.SSDP','Castable\.DLNA\.HTTP'.*Remove-NetFirewallRule/);
  assert.match(lines[1]!, /-Protocol UDP -LocalPort 1900/);
  assert.match(lines[2]!, /-Protocol TCP -LocalPort 50000/);
  for (const line of lines.slice(1)) assert.match(line, /-Profile Private -RemoteAddress LocalSubnet -Program 'C:\\Users\\Ann''s PC\\castable-receiver.exe'/);
  assert.doesNotMatch(lines.join("\n"), /Set-NetConnectionProfile|Get-NetFirewallApplicationFilter/);
  const dynamic = windowsAdminLines(facts.receiver, 0);
  assert.ok(dynamic.some((line) => line.includes("-Protocol UDP -LocalPort 1900")));
  assert.ok(!dynamic.some((line) => line.includes("-Protocol TCP")));
  const [cleanup] = undoFirewallPlan(facts);
  assert.deepEqual(cleanup!.preview, [lines[0]], "cleanup removes both owned rules even after a port change");
});

test("legacy cleanup is restricted to the selected executable or media port and zone", () => {
  const legacy = legacyWindowsFirewallPlan("C:\\Ann's PC\\castable-receiver.exe");
  assert.match(legacy.preview!.join("\n"), /ExpandEnvironmentVariables\(\$_\.Program\) -eq 'C:\\Ann''s PC\\castable-receiver.exe'/);
  assert.doesNotMatch(legacy.preview!.join("\n"), /-like|Set-NetConnectionProfile/);
  assert.deepEqual(legacyLinuxFirewallRules(51000, true, "home"), [
    { backend: "ufw", port: 0 }, { backend: "ufw", port: 51000 },
    { backend: "firewalld", port: 0, zone: "home" }, { backend: "firewalld", port: 51000, zone: "home" },
  ]);
  assert.deepEqual(legacyLinuxFirewallRules(0, false, "home"), [{ backend: "firewalld", port: 0, zone: "home" }]);
});

test("macOS and Linux firewall commands, and their undo", () => {
  const mac = firewallPlan({ os: "darwin", receiver: "/opt/castable-receiver", port: 49494, has: none });
  assert.deepEqual(mac.steps.map((s) => s.args[1]), ["--add", "--unblockapp"]);
  assert.deepEqual(undoFirewallPlan({ os: "darwin", receiver: "/opt/castable-receiver", port: 49494, has: none })[0]!.args.slice(1), ["--remove", "/opt/castable-receiver"]);

  const ufw = (p: string) => p === "ufw";
  assert.deepEqual(firewallPlan({ os: "linux", receiver: "r", port: 50000, has: ufw }).steps.map((s) => s.args.join(" ")), ["ufw allow 1900/udp", "ufw allow 50000/tcp"]);
  assert.deepEqual(undoFirewallPlan({ os: "linux", receiver: "r", port: 50000, has: ufw }), []);
  assert.equal(firewallPlan({ os: "linux", receiver: "r", port: undefined, has: none }).steps.length, 0);
});

test("Linux firewall: an installed-but-off firewall is not planned — the one actually running is", () => {
  const both = () => true;
  const fwdActive = (p: string) => p === "firewall-cmd";
  const plan = firewallPlan({ os: "linux", receiver: "r", port: 50000, has: both, active: fwdActive });
  assert.deepEqual(plan.steps.map((s) => s.args.join(" ")), [
    "firewall-cmd --permanent --add-service=ssdp", "firewall-cmd --permanent --add-port=50000/tcp",
    "firewall-cmd --reload",
  ]);
  assert.deepEqual(
    undoFirewallPlan({ os: "linux", receiver: "r", port: 50000, has: both, active: fwdActive, recorded: [{ backend: "firewalld", port: 0, zone: "home" }] }).map((s) => s.args.join(" ")),
    ["firewall-cmd --permanent --zone=home --remove-service=ssdp", "firewall-cmd --reload"],
  );
  // ufw installed but off, firewalld not there: no steps, and the note says
  // so instead of claiming success.
  const off = firewallPlan({
    os: "linux",
    receiver: "r",
    port: 50000,
    has: (p) => p === "ufw",
    active: () => false,
  });
  assert.equal(off.steps.length, 0);
  assert.match(off.notes.join(" "), /ufw is installed but not running, so no rules were added/);
  for (const active of [false, true]) {
    for (const backend of ["ufw", "firewall-cmd"]) {
      assert.deepEqual(undoFirewallPlan({ os: "linux", receiver: "r", port: 50000, has: (p) => p === backend, active: () => active }), []);
    }
  }
  // No status check at all: the old installed-first behaviour, so help text
  // and old callers keep working.
  assert.equal(firewallPlan({ os: "linux", receiver: "r", port: 50000, has: both }).steps[0]!.args[0], "ufw");
});

const facts = (over: Partial<UninstallFacts> = {}): UninstallFacts => ({
  os: "linux",
  receiver: "/home/ann/Downloads/castable-0.0.4-linux-x64/castable-receiver",
  cli: "/home/ann/Downloads/castable-0.0.4-linux-x64/castable",
  paths: {
    configDir: "/home/ann/.config/castable",
    settingsFile: "/home/ann/.config/castable/config.toml",
    playersFile: "/home/ann/.config/castable/players.toml",
    logDir: "/home/ann/.config/castable/logs",
    runtimeBases: ["/tmp"],
  },
  port: undefined,
  has: none,
  installed: [
    { name: "iina", install: "brew install --cask iina", at: "2026-11-29T00:00:00Z" },
    { name: "mystery", install: "sudo apt install mystery", at: "2026-11-29T00:00:00Z" },
  ],
  exists: (path) => !path.endsWith("/firewall-rules"),
  isFile: () => true,
  isDirectory: () => true,
  list: () => ["castable-0123456789ab", "castable-ffffffffffff", "castable-notes", "other"],
  mine: (p: string) => p !== "/tmp/castable-ffffffffffff",
  ...over,
});

test("reset removes the players Castable installed, its folder and its own temp files, nothing else", () => {
  const plan = resetPlan(facts());
  assert.deepEqual(plan.players, [
    { name: "iina", command: "brew uninstall --cask iina" },
    { name: "mystery", command: null },
  ]);
  assert.deepEqual(plan.remove, ["/home/ann/.config/castable", "/tmp/castable-0123456789ab"]);
  assert.match(plan.notes.join(" "), /can't remove mystery/);
});

test("uninstall is firewall -D + reset + the programs and the release folder", () => {
  const plan = uninstallPlan(facts({ has: (p) => p === "ufw", recorded: [{ backend: "ufw", port: 0 }, { backend: "ufw", port: 49494 }] }));
  assert.deepEqual(plan.reset, resetPlan(facts()));
  assert.deepEqual(plan.firewall.map((s) => s.args.join(" ")), ["ufw delete allow 1900/udp", "ufw delete allow 49494/tcp"]);
  assert.deepEqual(plan.extras, [
    "/home/ann/Downloads/castable-0.0.4-linux-x64/README.md",
    "/home/ann/Downloads/castable-0.0.4-linux-x64/LICENSE",
  ]);
  assert.deepEqual(plan.programs, [facts().cli, facts().receiver]);
  assert.equal(plan.folder, "/home/ann/Downloads/castable-0.0.4-linux-x64");
});

test("a settings file outside the folder goes too; a folder not named castable never does", () => {
  const plan = resetPlan(facts({ paths: { ...facts().paths, configDir: "/home/ann", settingsFile: "/srv/c.toml" } }));
  assert.ok(!plan.remove.includes("/home/ann"));
  assert.ok(plan.files.includes("/srv/c.toml"));
  assert.ok(plan.files.includes("/home/ann/.config/castable/players.toml"));
});

test("from a clone, or installed on the PATH, programs are handled without guessing a folder", () => {
  const clone = uninstallPlan(facts({ cli: null }));
  assert.deepEqual(clone.programs, []);
  assert.match(clone.notes.join(" "), /clone/);
  const onPath = uninstallPlan(facts({ cli: "/usr/local/bin/castable", receiver: "/usr/local/bin/castable-receiver" }));
  assert.equal(onPath.folder, null);
  assert.ok(!onPath.extras.some((p: string) => p.startsWith("/usr/local/bin")));
});

test("reset never removes a directory-valued settings or players path", () => {
  const outside = {
    ...facts().paths,
    configDir: "/home/ann",
    settingsFile: "/srv/config.toml",
    playersFile: "/srv/players.toml",
  };
  // A directory where a file is expected: nothing outside the folder goes.
  const asDir = resetPlan(facts({ paths: outside, list: () => [], isFile: () => false }));
  assert.deepEqual(asDir.files, []);
  // The same paths as files still go.
  const asFiles = resetPlan(facts({ paths: outside, list: () => [], isFile: () => true }));
  assert.deepEqual(asFiles.files, ["/srv/config.toml", "/srv/players.toml"]);
});

test("a castable-<digit> folder is not a release folder; only castable-<version>-<os>-<arch> is", () => {
  const numbered = uninstallPlan(
    facts({ cli: "/home/ann/castable-2/castable", receiver: "/home/ann/castable-2/castable-receiver" }),
  );
  assert.equal(numbered.folder, null);
  assert.deepEqual(numbered.extras, []);
  assert.deepEqual(numbered.programs, ["/home/ann/castable-2/castable", "/home/ann/castable-2/castable-receiver"]);
  const noArch = uninstallPlan(
    facts({ cli: "/home/ann/castable-0.0.4-linux/castable", receiver: "/home/ann/castable-0.0.4-linux/castable-receiver" }),
  );
  assert.equal(noArch.folder, null);
  assert.deepEqual(noArch.extras, []);
});

test("uninstall keeps directories named like release files", () => {
  const plan = uninstallPlan(facts({ isFile: (path) => !path.endsWith("/README.md") }));
  assert.deepEqual(plan.extras, ["/home/ann/Downloads/castable-0.0.4-linux-x64/LICENSE"]);
});


test("recorded Linux firewall rules survive backend and port changes", () => {
  const plan = uninstallPlan(facts({
    has: () => true,
    active: (program) => program === "ufw",
    port: 51000,
    recorded: [
      { backend: "ufw", port: 49000 },
      { backend: "firewalld", port: 0, zone: "home" },
      { backend: "firewalld", port: 50000, zone: "home" },
    ],
  }));
  assert.deepEqual(plan.firewall.map((step) => step.args), [
    ["ufw", "delete", "allow", "49000/tcp"],
    ["firewall-offline-cmd", "--zone=home", "--remove-service=ssdp"],
    ["firewall-offline-cmd", "--zone=home", "--remove-port=50000/tcp"],
  ]);
});

test("reset keeps firewall records for a later uninstall", () => {
  const known = facts({
    exists: () => true,
    list: (dir) => dir === "/home/ann/.config/castable" ? ["config.toml", "firewall-rules"] : [],
  });
  assert.deepEqual(resetPlan(known).remove, ["/home/ann/.config/castable/config.toml"]);
  assert.deepEqual(uninstallPlan(known).reset.remove, ["/home/ann/.config/castable"]);
});


test("a known empty record never falls back to deleting unowned rules", () => {
  const plan = uninstallPlan(facts({ has: () => true, recorded: [] }));
  assert.deepEqual(plan.firewall, []);
  assert.match(plan.notes.join(" "), /castable firewall -D --legacy/);
});


test("reset does not walk a config directory symlink to preserve firewall records", () => {
  const known = facts({
    exists: () => true,
    isDirectory: () => false,
    list: (dir) => {
      assert.notEqual(dir, "/home/ann/.config/castable", "must not read the symlink target");
      return [];
    },
  });
  const plan = resetPlan(known);
  assert.deepEqual(plan.remove, []);
  assert.deepEqual(plan.files, []);
  assert.match(plan.notes.join(" "), /linked config folder stays/);
});

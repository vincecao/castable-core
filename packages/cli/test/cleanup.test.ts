import { test } from "node:test";
import assert from "node:assert/strict";
import { encodePs, firewallPlan, legacyLinuxRemovalTargets, legacyWindowsFirewallPlan, linuxMigrationPlan, linuxRemovalTargets, parseRuleKey, ruleKey, staleWindowsFirewallPlan, staleWindowsRules, undoFirewallPlan, windowsAdminLines } from "../src/firewall.ts";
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
  assert.match(lines[0]!, /-Name 'Castable\.DLNA\.SSDP\.[a-f0-9]{24}','Castable\.DLNA\.HTTP\.[a-f0-9]{24}'.*Remove-NetFirewallRule/);
  assert.match(lines[1]!, /-Protocol UDP -LocalPort 1900/);
  assert.match(lines[2]!, /-Protocol TCP -LocalPort 50000/);
  for (const line of lines.slice(1)) assert.match(line, /-Profile Private -RemoteAddress LocalSubnet -Program 'C:\\Users\\Ann''s PC\\castable-receiver.exe'/);
  assert.doesNotMatch(lines.join("\n"), /Set-NetConnectionProfile|Get-NetFirewallApplicationFilter/);
  const dynamic = windowsAdminLines(facts.receiver, 0);
  assert.ok(dynamic.some((line) => line.includes("-Protocol UDP -LocalPort 1900")));
  assert.ok(!dynamic.some((line) => line.includes("-Protocol TCP")));
  const [cleanup] = undoFirewallPlan(facts);
  assert.deepEqual(cleanup!.preview, [lines[0]], "cleanup removes both owned rules even after a port change");
  assert.deepEqual(undoFirewallPlan({ ...facts, receiver: facts.receiver.toUpperCase() })[0]!.preview, cleanup!.preview);
  assert.notDeepEqual(undoFirewallPlan({ ...facts, receiver: "C:\\Other\\castable-receiver.exe" })[0]!.preview, cleanup!.preview);
});

test("legacy Windows cleanup is restricted to the selected executable", () => {
  const legacy = legacyWindowsFirewallPlan("C:\\Ann's PC\\castable-receiver.exe", ["{reviewed-id}", "Ann's rule"]);
  assert.match(legacy.preview!.join("\n"), /ExpandEnvironmentVariables\(\$_\.Program\) -eq 'C:\\Ann''s PC\\castable-receiver.exe'/);
  assert.match(legacy.preview!.join("\n"), /\$_\.Name -in @\('\{reviewed-id\}','Ann''s rule'\)/);
  assert.doesNotMatch(legacy.preview!.join("\n"), /-like|Set-NetConnectionProfile/);
});

test("macOS firewall commands and undo", () => {
  const mac = firewallPlan({ os: "darwin", receiver: "/opt/castable-receiver", port: 49494, has: none });
  assert.deepEqual(mac.steps.map((s) => s.args[1]), ["--add", "--unblockapp"]);
  assert.deepEqual(undoFirewallPlan({ os: "darwin", receiver: "/opt/castable-receiver" })[0]!.args.slice(1), ["--remove", "/opt/castable-receiver"]);
});

const linuxFacts = { os: "linux", receiver: "r", port: undefined } as const;
const lanSubnets = ["192.0.2.0/24", "198.51.100.128/25"];

test("UFW adds only the detected LAN subnets for SSDP and the configured TCP port", () => {
  const plan = firewallPlan({ ...linuxFacts, port: 50000, has: (p) => p === "ufw", lanSubnets: [...lanSubnets, lanSubnets[0]!] });
  assert.deepEqual(plan.steps.map((s) => s.args), [
    ["ufw", "allow", "from", "192.0.2.0/24", "to", "any", "port", "1900", "proto", "udp"],
    ["ufw", "allow", "from", "198.51.100.128/25", "to", "any", "port", "1900", "proto", "udp"],
    ["ufw", "allow", "from", "192.0.2.0/24", "to", "any", "port", "50000", "proto", "tcp"],
    ["ufw", "allow", "from", "198.51.100.128/25", "to", "any", "port", "50000", "proto", "tcp"],
  ]);
  assert.match(plan.notes.join("\n"), /LAN IPv4 source ranges: 192\.0\.2\.0\/24, 198\.51\.100\.128\/25/);
});

test("both Linux backends fall back to all five IPv4 ranges, never an unrestricted rule", () => {
  const ranges = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16", "100.64.0.0/10"];
  const ufw = firewallPlan({ ...linuxFacts, port: 0, has: (p) => p === "ufw", lanSubnets: ["0.0.0.0/0", "not a subnet"] });
  assert.deepEqual(ufw.steps.map((s) => s.args), ranges.map((cidr) =>
    ["ufw", "allow", "from", cidr, "to", "any", "port", "1900", "proto", "udp"]));
  assert.match(ufw.notes.join("\n"), /fallback/);
  const firewalld = firewallPlan({ ...linuxFacts, has: (p) => p === "firewall-cmd", lanSubnets: [] });
  assert.deepEqual(firewalld.steps.map((s) => s.args.at(-1)), [
    ...ranges.flatMap((cidr) => Array(2).fill(`--add-rich-rule=rule family="ipv4" source address="${cidr}" port port="1900" protocol="udp" accept`)),
    ...ranges.flatMap((cidr) => Array(2).fill(`--add-rich-rule=rule family="ipv4" source address="${cidr}" port port="49494" protocol="tcp" accept`)),
  ]);
});

test("Linux migration removes exact old shapes and obsolete sources, never the current LAN rules", () => {
  const scoped = { backend: "ufw", port: 0, cidr: "203.0.113.0/24" } as const;
  const candidates = legacyLinuxRemovalTargets(51000, true, "home", false);
  const migration = linuxMigrationPlan([
    scoped,
    { backend: "ufw", port: 51000 },
    { backend: "ufw", port: 0, cidr: "198.51.100.0/24" },
    { backend: "firewalld", port: 49000, zone: "old-zone", scope: "runtime" },
  ], candidates, false, new Set([scoped.cidr]));
  assert.deepEqual(linuxMigrationPlan([scoped], [], false, undefined), { steps: [], records: [] }, "fallback must not retire known LAN rules");
  assert.deepEqual(migration.steps.map((step) => step.args), [
    ["ufw", "delete", "allow", "51000/tcp"],
    ["ufw", "delete", "allow", "from", "198.51.100.0/24", "to", "any", "port", "1900", "proto", "udp"],
    ["firewall-cmd", "--zone=old-zone", "--remove-port=49000/tcp"],
    ["ufw", "delete", "allow", "1900/udp"],
    ["firewall-cmd", "--permanent", "--zone=home", "--remove-service=ssdp"],
    ["firewall-cmd", "--zone=home", "--remove-service=ssdp"],
    ["firewall-cmd", "--permanent", "--zone=home", "--remove-port=51000/tcp"],
    ["firewall-cmd", "--zone=home", "--remove-port=51000/tcp"],
    ["firewall-cmd", "--permanent", "--zone=home", "--remove-port=1900/udp"],
    ["firewall-cmd", "--zone=home", "--remove-port=1900/udp"],
  ]);
  assert.deepEqual(undoFirewallPlan({ os: "linux", offline: true, rules: [
    scoped, { backend: "ufw", port: 0 },
    { backend: "firewalld", port: 49494, zone: "home" },
    { backend: "firewalld", port: 49494, zone: "home", scope: "permanent", cidr: "192.0.2.0/24" },
  ] }).map((step) => step.args), [
    ["ufw", "delete", "allow", "from", "203.0.113.0/24", "to", "any", "port", "1900", "proto", "udp"],
    ["ufw", "delete", "allow", "1900/udp"],
    ["firewall-offline-cmd", "--zone=home", "--remove-port=49494/tcp"],
    ["firewall-offline-cmd", "--zone=home", '--remove-rich-rule=rule family="ipv4" source address="192.0.2.0/24" port port="49494" protocol="tcp" accept'],
  ]);
});

test("Linux firewall: an installed-but-off firewall is not planned — the one actually running is", () => {
  const both = () => true;
  const fwdActive = (p: string) => p === "firewall-cmd";
  const plan = firewallPlan({ ...linuxFacts, port: 50000, has: both, active: fwdActive, lanSubnets });
  assert.deepEqual(plan.steps.map((s) => s.args), [1900, 50000].flatMap((port) =>
    lanSubnets.flatMap((cidr) => {
      const rule = `--add-rich-rule=rule family="ipv4" source address="${cidr}" port port="${port}" protocol="${port === 1900 ? "udp" : "tcp"}" accept`;
      return [["firewall-cmd", "--permanent", rule], ["firewall-cmd", rule]];
    })), "change each store directly without reloading");
  assert.deepEqual(
    undoFirewallPlan({ os: "linux", offline: false, rules: [{ backend: "firewalld", port: 0, zone: "home" }] }).map((s) => s.args.join(" ")),
    ["firewall-cmd --permanent --zone=home --remove-service=ssdp", "firewall-cmd --zone=home --remove-service=ssdp"],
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
  // No status check at all: the old installed-first behaviour, so help text
  // and old callers keep working.
  assert.equal(firewallPlan({ os: "linux", receiver: "r", port: 50000, has: both }).steps[0]!.args[0], "ufw");
});

test("firewalld rules are scoped to the store Castable changed, and removal covers only that store", () => {
  assert.deepEqual(parseRuleKey("firewalld-runtime-50000-home-net"), { backend: "firewalld", port: 50000, zone: "home-net", scope: "runtime" });
  assert.deepEqual(parseRuleKey("firewalld-50000-home-net"), { backend: "firewalld", port: 50000, zone: "home-net" });
  for (const rule of [
    { backend: "firewalld", port: 0, zone: "home", scope: "permanent" },
    { backend: "firewalld", port: 0, zone: "home" },
    { backend: "ufw", port: 0 },
    { backend: "ufw", port: 49494, cidr: "192.0.2.0/24" },
    { backend: "firewalld", port: 0, zone: "home-net", scope: "runtime", cidr: "203.0.113.0/24" },
  ] as const) assert.deepEqual(parseRuleKey(ruleKey(rule)), rule);
  for (const key of ["ufw-runtime-1900", "firewalld-runtime-50000", "firewalld-other-50000-home"]) assert.equal(parseRuleKey(key), null);

  const stores = (rules: Parameters<typeof linuxRemovalTargets>[0], offline = false) =>
    linuxRemovalTargets(rules, offline).map((t) => (t.backend === "firewalld" ? t.store : t.backend));
  const home = { backend: "firewalld", port: 50000, zone: "home" } as const;
  assert.deepEqual(stores([{ ...home, scope: "permanent" }]), ["permanent"]);
  assert.deepEqual(stores([{ ...home, scope: "runtime" }]), ["runtime"]);
  assert.deepEqual(stores([home]), ["permanent", "runtime"], "an older record without a scope keeps its meaning");
  assert.deepEqual(stores([home, { ...home, scope: "runtime" }]), ["permanent", "runtime"], "overlapping records remove each store once");
  assert.deepEqual(stores([{ ...home, scope: "runtime" }], true), [], "a stopped firewalld has no running configuration to clean");
  assert.deepEqual(stores([{ ...home, scope: "permanent" }], true), ["offline"]);
});

// PowerShell reads ' ‘ ’ ‚ ‛ all as quotes; inside '...' a doubled one is one literal character.
const isQuote = (c: string | undefined) => c !== undefined && "'\u2018\u2019\u201A\u201B".includes(c);

/** The string literals PowerShell reads from `'a','b'`. */
function literals(text: string): string[] {
  const out: string[] = [];
  for (let i = 0; i < text.length; i++) {
    assert.ok(isQuote(text[i]), `a literal starts at ${i}`);
    let value = "";
    for (i++; ; i++) {
      assert.ok(i < text.length, "unterminated literal");
      if (!isQuote(text[i])) value += text[i];
      else if (isQuote(text[i + 1])) value += text[++i];
      else break;
    }
    out.push(value);
    if (text[i + 1] === ",") i++;
  }
  return out;
}

test("PowerShell literals keep every kind of single quote as data", () => {
  const names = ["Ann’s rule", "x‘; Remove-Item *; ‚", "plain", "it's ‛odd’"];
  const script = legacyWindowsFirewallPlan("C:\\Ann’s PC\\castable-receiver.exe", names).preview!.join("\n");
  assert.deepEqual(literals(/-in @\((.*)\) \} \| Remove-NetFirewallRule/.exec(script)![1]!), names);
  assert.deepEqual(literals(/-eq ('.*') \} \| Get-NetFirewallRule/.exec(script)![1]!), ["C:\\Ann’s PC\\castable-receiver.exe"]);
});

const idsFor = (receiver: string) => {
  const lines = windowsAdminLines(receiver, 49494).join("\n");
  return { ssdp: /-Name '(Castable\.DLNA\.SSDP\.[0-9a-f]{24})'/.exec(lines)![1]!, http: /-Name '(Castable\.DLNA\.HTTP\.[0-9a-f]{24})'/.exec(lines)![1]! };
};

test("Windows rules left by a copy that moved are listed with their path and exact IDs; live copies and lookalikes never", () => {
  const old = "C:\\Old\\castable-receiver.exe";
  const current = "C:\\New\\castable-receiver.exe";
  const other = "D:\\Other\\castable-receiver.exe";
  const [a, b, c] = [idsFor(old), idsFor(current), idsFor(other)];
  assert.notEqual(a.ssdp, b.ssdp);
  const rule = (Name: string, Program: string) => ({ Name, DisplayName: "Castable DLNA", Program });
  const rules = [
    rule(a.ssdp, old), rule(a.http, "c:\\OLD\\Castable-Receiver.exe"),
    rule(b.ssdp, current), rule(b.http, current),
    rule(c.ssdp, other),
    rule("Castable.DLNA.SSDP.000000000000000000000000", old),
    rule(c.http, old),
    rule("Castable.DLNA.Mine", old),
  ];
  const live = new Set([current, other]);
  const stale = staleWindowsRules(rules, (path) => live.has(path));
  assert.deepEqual(stale.map((r) => r.Name), [a.ssdp, a.http]);
  const [step] = [staleWindowsFirewallPlan(stale.map((r) => r.Name))];
  assert.deepEqual(step.preview, [`Get-NetFirewallRule -PolicyStore PersistentStore -Name '${a.ssdp}','${a.http}' -ErrorAction SilentlyContinue | Remove-NetFirewallRule`]);
  // Cleanup for the current copy still names only its own pair.
  assert.match(undoFirewallPlan({ os: "win32", receiver: current })[0]!.preview!.join("\n"), new RegExp(b.ssdp));
  assert.doesNotMatch(undoFirewallPlan({ os: "win32", receiver: current })[0]!.preview!.join("\n"), new RegExp(a.ssdp));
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
  const plan = uninstallPlan(facts({ recorded: [{ backend: "ufw", port: 0 }, { backend: "ufw", port: 49494 }] }));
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
    firewalldOffline: true,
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
  const plan = uninstallPlan(facts({ recorded: [] }));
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

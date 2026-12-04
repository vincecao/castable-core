import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { firewallActive, firewallRuleExists, firewalldZone, forgetFirewallRules, prepareFirewallRule, readFirewallRules } from "../src/system.ts";
import { parseRuleKey } from "../src/firewall.ts";
import { publicLeftMessage } from "../src/commands/firewall.ts";

test("declined Public network: no Done, phones told they still can't find the receiver", () => {
  const msg = publicLeftMessage(["Wi-Fi"]);
  assert.ok(msg);
  assert.match(msg, /"Wi-Fi" is still set to Public/);
  assert.match(msg, /still can't find the receiver/);
  assert.match(msg, /only covers Private networks/);
  assert.match(msg, /step 1 in `castable help`/);
  assert.doesNotMatch(msg, /Done/);
});

test("declined Public networks, plural, and covered networks", () => {
  assert.match(publicLeftMessage(["Wi-Fi", "Ethernet"])!, /"Wi-Fi", "Ethernet" are still set to Public/);
  assert.match(publicLeftMessage(["Wi-Fi", "Ethernet"])!, /those networks still can't find/);
  assert.equal(publicLeftMessage([]), null);
});


test("firewall records accumulate per rule across runs and clear on successful cleanup", { skip: process.platform === "win32" }, () => {
  const dir = mkdtempSync(join(tmpdir(), "castable-firewall-"));
  try {
    const receiver = join(dir, "receiver");
    writeFileSync(receiver, `#!/bin/sh\nprintf '%s\\n' '${JSON.stringify({ configDir: dir })}'\n`, { mode: 0o700 });
    const old = { backend: "firewalld", port: 50000, zone: "home-net" } as const;
    const current = { backend: "ufw", port: 51000, cidr: "198.51.100.128/25" } as const;
    assert.equal(readFirewallRules(receiver), undefined);
    const interrupted = prepareFirewallRule(receiver, old);
    assert.deepEqual(readFirewallRules(receiver), [], "pending attempts are never owned");
    interrupted(false);
    assert.deepEqual(readFirewallRules(receiver), [], "failed attempts cannot claim future matching rules");
    prepareFirewallRule(receiver, old)(true);
    prepareFirewallRule(receiver, current)(true);
    assert.deepEqual(readFirewallRules(receiver), [old, current]);
    assert.deepEqual(forgetFirewallRules(receiver, [old]), []);
    assert.deepEqual(readFirewallRules(receiver), [current]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("UFW status retries with noninteractive sudo for an unprivileged caller", { skip: process.platform === "win32" }, () => {
  const dir = mkdtempSync(join(tmpdir(), "castable-ufw-"));
  const original = process.env.PATH;
  try {
    writeFileSync(join(dir, "ufw"), "#!/bin/sh\nexit 1\n", { mode: 0o700 });
    writeFileSync(join(dir, "sudo"), '#!/bin/sh\n[ "$*" = "-n ufw status" ] || exit 2\nprintf "Status: active\\n"\n', { mode: 0o700 });
    process.env.PATH = dir;
    assert.equal(firewallActive("ufw"), true);
    writeFileSync(join(dir, "sudo"), "#!/bin/sh\nexit 1\n");
    assert.equal(firewallActive("ufw"), undefined);
  } finally {
    if (original === undefined) delete process.env.PATH;
    else process.env.PATH = original;
    rmSync(dir, { recursive: true, force: true });
  }
});


test("firewall inspection detects existing UFW rules and queries the explicit firewalld zone", { skip: process.platform === "win32" }, () => {
  const dir = mkdtempSync(join(tmpdir(), "castable-firewall-query-"));
  const original = process.env.PATH;
  try {
    const sudo = join(dir, "sudo");
    writeFileSync(sudo, `#!/bin/sh
case "$*" in
  "env LC_ALL=C ufw show added") printf "Added user rules:\\nufw allow 1900/udp comment 'DLNA'\\nufw allow from 192.0.2.0/24 to any port 50000 proto tcp\\nufw allow from 203.0.113.8 to any port 1900 proto udp\\n" ;;
  "env LC_ALL=C firewall-cmd --get-default-zone") printf "home-net\\n" ;;
  "env LC_ALL=C firewall-cmd --permanent --zone=home-net --query-service=ssdp") printf "yes\\n" ;;
  "env LC_ALL=C firewall-cmd --permanent --zone=home-net --query-port=50000/tcp") printf "no\\n"; exit 1 ;;
  "env LC_ALL=C firewall-cmd --zone=home-net --query-port=50000/tcp") printf "yes\\n" ;;
  "env LC_ALL=C firewall-offline-cmd --zone=home-net --query-service=ssdp") printf "yes\\n" ;;
  "env LC_ALL=C firewall-offline-cmd --zone=home-net --query-port=50000/tcp") printf "no\\n"; exit 1 ;;
  *) exit 2 ;;
esac
`, { mode: 0o700 });
    process.env.PATH = dir;
    assert.equal(firewallRuleExists({ backend: "ufw", port: 0 }), true);
    assert.equal(firewallRuleExists({ backend: "ufw", port: 50000 }), false);
    assert.equal(firewallRuleExists({ backend: "ufw", port: 50000, cidr: "192.0.2.0/24" }), true);
    assert.equal(firewallRuleExists({ backend: "ufw", port: 50000, cidr: "198.51.100.0/24" }), false);
    assert.equal(firewallRuleExists({ backend: "ufw", port: 0, cidr: "192.0.2.0/24" }), false, "a bare rule cannot satisfy a scoped query");
    assert.equal(firewallRuleExists({ backend: "ufw", port: 0, cidr: "203.0.113.8/32" }), true);
    const zone = firewalldZone();
    assert.equal(zone, "home-net");
    assert.equal(firewallRuleExists({ backend: "firewalld", zone, port: 0 }), true);
    assert.equal(firewallRuleExists({ backend: "firewalld", zone, port: 50000 }), false);
    assert.equal(firewallRuleExists({ backend: "firewalld", zone, port: 50000 }, "runtime"), true);
    assert.equal(firewallRuleExists({ backend: "firewalld", zone, port: 0 }, "offline"), true);
    assert.equal(firewallRuleExists({ backend: "firewalld", zone, port: 50000 }, "offline"), false);
    assert.throws(() => firewallRuleExists({ backend: "firewalld", zone: "other", port: 0 }), /Could not inspect/);
  } finally {
    if (original === undefined) delete process.env.PATH;
    else process.env.PATH = original;
    rmSync(dir, { recursive: true, force: true });
  }
});


test("saved firewall rules require a zone only for firewalld", () => {
  assert.deepEqual(parseRuleKey("firewalld-50000-home-net"), { backend: "firewalld", port: 50000, zone: "home-net" });
  assert.deepEqual(parseRuleKey("ufw-0"), { backend: "ufw", port: 0 });
  for (const key of ["firewalld-50000", "firewalld-50000-../home", "ufw-50000-home", "ufw-65536", "v2-ufw-0@0.0.0.0-0", "v2-ufw-0@192.0.2.0-33", "v2-ufw-0@192.0.300.0-24"]) {
    assert.equal(parseRuleKey(key), null);
  }
});

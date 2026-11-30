import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { firewallActive, forgetFirewallRules, readFirewallRules, recordFirewallRules } from "../src/system.ts";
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
    const old = { backend: "firewalld", port: 50000 } as const;
    const current = { backend: "ufw", port: 51000 } as const;
    assert.deepEqual(readFirewallRules(receiver), []);
    recordFirewallRules(receiver, [old]);
    recordFirewallRules(receiver, [old, current]);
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

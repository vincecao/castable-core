import { test } from "node:test";
import assert from "node:assert/strict";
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

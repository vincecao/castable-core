import { test } from "node:test";
import assert from "node:assert/strict";
import { shellLine, windowsAdminLines } from "../src/firewall.ts";
import { helpText, networkHelp, notFoundHint, windowsWarnings, type Os } from "../src/help.ts";

test("each OS gets its own firewall steps, with the receiver's real path", () => {
  const win = networkHelp({ os: "win32", receiver: "C:\\Castable\\castable-receiver.exe", port: undefined });
  assert.match(win, /Network profile type: Private/);
  assert.match(win, /New-NetFirewallRule .* -Program 'C:\\Castable\\castable-receiver.exe'/);
  assert.match(win, /UDP 1900/);
  assert.match(win, /TCP 49494/);

  const mac = networkHelp({ os: "darwin", receiver: "/Users/ann/My Apps/castable-receiver", port: 49494 });
  assert.match(mac, /sudo \/usr\/libexec\/ApplicationFirewall\/socketfilterfw --add '\/Users\/ann\/My Apps\/castable-receiver'/);
  assert.match(mac, /--unblockapp/);
  assert.match(mac, /Local Network/);

  const linux = networkHelp({ os: "linux", receiver: null, port: 50000 });
  assert.match(linux, /sudo ufw allow from 192\.0\.2\.0\/24 to any port 50000 proto tcp/);
  assert.match(linux, /--add-rich-rule=rule family="ipv4" source address="192\.0\.2\.0\/24" port port="1900" protocol="udp" accept/);
  assert.match(linux, /port port="50000" protocol="tcp" accept/);
});

test("help shows exactly what `castable firewall` runs, so the two can't drift", () => {
  const win = networkHelp({ os: "win32", receiver: "C:\\$Apps\\castable-receiver.exe", port: undefined });
  for (const line of windowsAdminLines("C:\\$Apps\\castable-receiver.exe", undefined)) assert.ok(win.includes(line), line);
  assert.ok(!win.includes('"C:\\$Apps'), "a $ in the path is never inside PowerShell double quotes");
  assert.equal(shellLine({ say: "", program: "sudo", args: ["ufw", "allow", "1900/udp"] }), "sudo ufw allow 1900/udp");
});

test("preview preserves a path with spaces, quotes, or punctuation as one shell argument", () => {
  const path = "/opt/Ann's Apps/TV (Castable); release";
  assert.equal(shellLine({ say: "", program: "sudo", args: ["tool", path] }),
    "sudo tool '/opt/Ann'\\''s Apps/TV (Castable); release'");
});

test("a port that changes every run is called out", () => {
  assert.match(networkHelp({ os: "linux", receiver: null, port: 0 }), /a new TCP port each run/);
});

test("help lists every command, and every OS has a status-screen hint", () => {
  const text = helpText({ os: "linux", receiver: null, port: undefined });
  for (const c of ["setup", "start", "players", "firewall", "reset", "uninstall", "report", "help", "version"]) assert.ok(text.includes(`castable ${c}`), c);
  for (const os of ["win32", "darwin", "linux"] as Os[]) {
    assert.match(networkHelp({ os, receiver: null, port: undefined }), /Only run `castable firewall` if the receiver's firewall is blocking DLNA/);
    assert.match(notFoundHint(os), /castable help/);
    assert.doesNotMatch(notFoundHint(os), /castable firewall/);
  }
});

test("Windows: a Public network and an enabled Block rule become warnings", () => {
  const w = windowsWarnings([
    "profile Wi-Fi=Public",
    "profile Ethernet=Private",
    "rule Block True Public, Private",
    "rule Block True Public, Private",
    "rule Allow True Private",
    "rule Block False Any",
  ]);
  assert.equal(w.length, 2);
  assert.match(w[0]!, /"Wi-Fi" is a Public network/);
  assert.match(w[1]!, /blocks castable-receiver/);
});

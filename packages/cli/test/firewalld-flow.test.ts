// `castable firewall` end to end against a fake firewalld that keeps a saved and a running
// configuration in files. Nothing here touches the machine's firewall: `sudo` and
// `firewall-cmd` are scripts in a temporary PATH.

import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { windowsAdminLines } from "../src/firewall.ts";

const cli = fileURLToPath(new URL("../src/cli.tsx", import.meta.url));
const preload = fileURLToPath(new URL("./fixtures/as-linux.mjs", import.meta.url));
const cwd = fileURLToPath(new URL("..", import.meta.url));
const lan = "192.0.2.0/24";
const rich = (port: number, protocol: string) =>
  `rich-rule=rule family="ipv4" source address="${lan}" port port="${port}" protocol="${protocol}" accept`;
const ssdp = rich(1900, "udp");
const http = rich(49494, "tcp");
const record = (store: string, port: number) => `v2-firewalld-${store}-${port}-public@192.0.2.0-24`;

const FIREWALL_CMD = `#!/bin/sh
state="$FW_STATE"
store=runtime; zone=; action=
for arg in "$@"; do
  case "$arg" in
    --permanent) store=permanent ;;
    --zone=*) zone=\${arg#--zone=} ;;
    --state) echo running; exit 0 ;;
    --get-default-zone) echo public; exit 0 ;;
    --reload) echo reload >> "$state/calls"; cp "$state/permanent" "$state/runtime"; exit 0 ;;
    --add-*|--query-*|--remove-*) action=\${arg#--} ;;
  esac
done
verb=\${action%%-*}; item=\${action#*-}
file="$state/$store"; line="$zone $item"
echo "$store $verb $item" >> "$state/calls"
case "$verb" in
  query) if grep -qxF "$line" "$file"; then echo yes; else echo no; exit 1; fi ;;
  add) [ "$FW_FAIL" = "$store $item" ] && exit 1
       if [ "$FW_DROP_ON_ADD" = "$store $item" ]; then
         grep -vxF "$FW_DROP_RULE" "$state/runtime" > "$state/runtime.tmp"; mv "$state/runtime.tmp" "$state/runtime"
       fi
       grep -qxF "$line" "$file" || echo "$line" >> "$file" ;;
  remove) [ "$FW_FAIL_REMOVE" = "$store $item" ] && exit 1; grep -vxF "$line" "$file" > "$file.tmp"; mv "$file.tmp" "$file" ;;
  *) exit 2 ;;
esac
`;

function fixture(initial: { permanent?: string[]; runtime?: string[] } = {}) {
  const dir = mkdtempSync(join(tmpdir(), "castable-firewalld-flow-"));
  const bin = join(dir, "bin");
  const state = join(dir, "state");
  const config = join(dir, "config");
  mkdirSync(bin);
  mkdirSync(state);
  mkdirSync(config);
  writeFileSync(join(bin, "sudo"), '#!/bin/sh\nexec "$@"\n', { mode: 0o700 });
  writeFileSync(join(bin, "firewall-cmd"), FIREWALL_CMD, { mode: 0o700 });
  writeFileSync(join(bin, "castable-receiver"), `#!/bin/sh
case "$1" in
  --print-lan-subnets) printf '%s\\n' '${lan}' ;;
  --print-config-path) printf '%s\\n' '${join(config, "config.toml")}' ;;
  --print-paths) printf '%s\\n' '${JSON.stringify({ configDir: config, settingsFile: null, playersFile: null, logDir: null, runtimeBases: [] })}' ;;
  *) exit 2 ;;
esac
`, { mode: 0o700 });
  const write = (store: "permanent" | "runtime", lines: string[] = []) => writeFileSync(join(state, store), lines.map((l) => `${l}\n`).join(""));
  write("permanent", initial.permanent);
  write("runtime", initial.runtime);
  writeFileSync(join(state, "calls"), "");
  const read = (name: string) => readFileSync(join(state, name), "utf8").split("\n").filter(Boolean);
  const rules = join(config, "firewall-rules");
  return {
    dir,
    config,
    permanent: () => read("permanent"),
    runtime: () => read("runtime"),
    calls: () => read("calls"),
    records: () => (existsSync(rules) ? readdirSync(rules).sort() : []),
    run(args: string[], input: string, env: Record<string, string> = {}) {
      const result = spawnSync(process.execPath, ["--import", "tsx", "--import", preload, cli, ...args], {
        cwd, input, encoding: "utf8", timeout: 60_000,
        env: { ...process.env, PATH: `${bin}:/usr/bin:/bin`, CASTABLE_RECEIVER: join(bin, "castable-receiver"), FW_STATE: state, ...env },
      });
      return { status: result.status, output: `${result.stdout}${result.stderr}` };
    },
    rules,
    cleanup: () => rmSync(dir, { recursive: true, force: true }),
  };
}

const SKIP = { skip: process.platform === "win32" };

test("firewalld migrates matching ports without touching another zone or claiming a shared rule", SKIP, () => {
  const fw = fixture({
    permanent: ["public service=ssdp", "old-zone port=50000/tcp"],
    runtime: [`public ${ssdp}`, "public port=1900/udp", "public service=http"],
  });
  try {
    mkdirSync(fw.rules);
    writeFileSync(join(fw.rules, "firewalld-permanent-50000-old-zone"), "");
    const declined = fw.run(["firewall"], "n\n");
    assert.equal(declined.status, 0, declined.output);
    assert.match(declined.output, /--remove-port=1900\/udp/);
    assert.ok(!fw.calls().some((call) => /\b(add|remove)\b/.test(call)));

    const result = fw.run(["firewall"], "y\n");
    assert.equal(result.status, 1, result.output);
    assert.match(result.output, /outside the selected backend or zone/);
    assert.match(result.output, /unrecorded firewalld SSDP service was left unchanged/);
    assert.ok(!fw.calls().includes("reload"));
    assert.deepEqual(fw.permanent(), ["public service=ssdp", "old-zone port=50000/tcp", `public ${ssdp}`, `public ${http}`]);
    assert.deepEqual(fw.runtime(), [`public ${ssdp}`, "public service=http", `public ${http}`]);
    assert.match(result.output, /Already configured: Allowing UDP 1900 from 192\.0\.2\.0\/24 in firewalld \(running configuration\)/);
    assert.deepEqual(fw.records(), ["firewalld-permanent-50000-old-zone", record("permanent", 0), record("permanent", 49494), record("runtime", 49494)]);
    const writes = fw.calls().filter((call) => /\b(add|remove)\b/.test(call));
    assert.deepEqual(writes.map((call) => call.split(" ")[1]), ["add", "add", "add", "remove"]);

    const repeat = fw.run(["firewall"], "");
    assert.equal(repeat.status, 1, repeat.output);
    assert.match(repeat.output, /Scope: LAN IPv4 source ranges: 192\.0\.2\.0\/24/);
    assert.doesNotMatch(repeat.output, /Apply the firewall/);

    const undo = fw.run(["firewall", "-D"], "y\n");
    assert.equal(undo.status, 0, undo.output);
    assert.deepEqual(fw.permanent(), ["public service=ssdp"]);
    assert.deepEqual(fw.runtime(), [`public ${ssdp}`, "public service=http"]);
    assert.deepEqual(fw.records(), []);
    const legacy = fw.run(["firewall", "-D", "--legacy"], "y\n");
    assert.equal(legacy.status, 0, legacy.output);
    assert.deepEqual(fw.permanent(), []);
  } finally {
    fw.cleanup();
  }
});

test("firewalld preserves legacy rules if a scoped replacement disappears during apply", SKIP, () => {
  const fw = fixture({ permanent: ["public port=49494/tcp"], runtime: [`public ${ssdp}`] });
  try {
    const result = fw.run(["firewall"], "y\n", { FW_DROP_ON_ADD: `runtime ${http}`, FW_DROP_RULE: `public ${ssdp}` });
    assert.equal(result.status, 1, result.output);
    assert.match(result.output, /Older rules were left in place/);
    assert.ok(fw.permanent().includes("public port=49494/tcp"));
  } finally {
    fw.cleanup();
  }
});

test("firewalld: a failed store keeps what was applied, and a retry adds only what is missing", SKIP, () => {
  const fw = fixture({ permanent: ["public service=ssdp"] });
  try {
    mkdirSync(fw.rules);
    writeFileSync(join(fw.rules, "firewalld-permanent-0-public"), "");
    const failed = fw.run(["firewall"], "y\n", { FW_FAIL: `runtime ${http}` });
    assert.equal(failed.status, 1, failed.output);
    assert.deepEqual(fw.records(), ["firewalld-permanent-0-public", record("permanent", 0), record("permanent", 49494), record("runtime", 0)]);
    assert.ok(fw.permanent().includes("public service=ssdp"), "do not delete the old rule before scoped adds finish");

    const retry = fw.run(["firewall"], "y\n");
    assert.equal(retry.status, 0, retry.output);
    assert.equal(retry.output.match(/→ Allowing/g)?.length, 1, "only the missing entry is applied");
    assert.deepEqual(fw.runtime(), [`public ${ssdp}`, `public ${http}`]);
    assert.ok(!fw.permanent().includes("public service=ssdp"));
    assert.deepEqual(fw.records(), [record("permanent", 0), record("permanent", 49494), record("runtime", 0), record("runtime", 49494)]);
  } finally {
    fw.cleanup();
  }
});

test("firewalld: a failed legacy removal leaves its record and does not report success", SKIP, () => {
  const fw = fixture({ permanent: ["public service=ssdp"] });
  const old = "firewalld-permanent-0-public";
  try {
    mkdirSync(fw.rules);
    writeFileSync(join(fw.rules, old), "");
    const failed = fw.run(["firewall"], "y\n", { FW_FAIL_REMOVE: "permanent service=ssdp" });
    assert.equal(failed.status, 1, failed.output);
    assert.doesNotMatch(failed.output, /Firewall rules saved/);
    assert.ok(fw.records().includes(old));
    const undo = fw.run(["firewall", "-D"], "y\n");
    assert.equal(undo.status, 0, undo.output);
    assert.deepEqual([fw.permanent(), fw.runtime(), fw.records()], [[], [], []]);
  } finally {
    fw.cleanup();
  }
});

test("firewalld: an older record without a scope still removes both stores", SKIP, () => {
  const fw = fixture({ permanent: ["public service=ssdp"], runtime: ["public service=ssdp"] });
  try {
    mkdirSync(fw.rules);
    writeFileSync(join(fw.rules, "firewalld-0-public"), "");
    const undo = fw.run(["firewall", "-D"], "y\n");
    assert.equal(undo.status, 0, undo.output);
    assert.deepEqual([fw.permanent(), fw.runtime(), fw.records()], [[], [], []]);
  } finally {
    fw.cleanup();
  }
});

test("an add interrupted before its record was kept is offered for removal, never assumed owned", SKIP, () => {
  const uuid = "123e4567-e89b-12d3-a456-426614174000";
  const pending = (fw: ReturnType<typeof fixture>) => {
    mkdirSync(fw.rules);
    writeFileSync(join(fw.rules, `.${record("permanent", 49494)}.${uuid}.pending`), "");
  };

  const declined = fixture({ permanent: [`public ${http}`] });
  try {
    pending(declined);
    const result = declined.run(["firewall", "-D"], "n\n");
    assert.equal(result.status, 0, result.output);
    assert.match(result.output, /interrupted before it kept a record/);
    assert.match(result.output, /firewall-cmd --permanent --zone=public '--remove-rich-rule=.*192\.0\.2\.0\/24/);
    assert.deepEqual(declined.permanent(), [`public ${http}`], "declining leaves the rule");
    assert.equal(declined.records().length, 1, "and the receipt");
  } finally {
    declined.cleanup();
  }

  const confirmed = fixture({ permanent: [`public ${http}`] });
  try {
    pending(confirmed);
    const result = confirmed.run(["uninstall", "--yes"], "y\n");
    assert.match(result.output, /Remove the leftover firewall rules shown above\?/);
    assert.deepEqual(confirmed.permanent(), [], result.output);
  } finally {
    confirmed.cleanup();
  }

  const gone = fixture();
  try {
    pending(gone);
    const result = gone.run(["firewall", "-D"], "");
    assert.equal(result.status, 0, result.output);
    assert.doesNotMatch(result.output, /leftover/);
    assert.deepEqual(gone.records(), [], "a receipt with no matching rule is dropped quietly");
  } finally {
    gone.cleanup();
  }
});

// Windows: the same CLI, with a fake powershell.exe that logs what it is asked to run.
function windowsFixture(query: "fails" | { Name: string; DisplayName: string; Program: string }[]) {
  const dir = mkdtempSync(join(tmpdir(), "castable-windows-flow-"));
  const log = join(dir, "powershell.log");
  writeFileSync(log, "");
  writeFileSync(join(dir, "castable-receiver"), "#!/bin/sh\n", { mode: 0o700 });
  const rows = query === "fails" ? "" : JSON.stringify(query).replaceAll("'", "'\\''");
  writeFileSync(join(dir, "powershell.exe"), `#!/bin/sh
echo "$*" >> "${log}"
case "$*" in
  *-EncodedCommand*) exit 0 ;;
  *Castable.DLNA.\\**) ${query === "fails" ? 'echo "query broke" >&2; exit 1' : `printf '%s' '${rows}'`} ;;
  *) exit 1 ;;
esac
`, { mode: 0o700 });
  return {
    /** Answers each "[y/N]" prompt in turn, once it is on screen. */
    run(answers: string[]) {
      return new Promise<{ status: number | null; output: string }>((resolve) => {
        const child = spawn(process.execPath, ["--import", "tsx", "--import", fileURLToPath(new URL("./fixtures/as-windows.mjs", import.meta.url)), cli, "firewall", "-D"], {
          cwd, env: { ...process.env, PATH: `${dir}:/usr/bin:/bin`, CASTABLE_RECEIVER: join(dir, "castable-receiver") },
        });
        let output = "";
        let asked = 0;
        const read = (chunk: Buffer) => {
          output += chunk;
          const prompts = output.match(/\[y\/N\] /g)?.length ?? 0;
          for (; asked < prompts; asked++) child.stdin.write(`${answers[asked] ?? "n"}\n`);
        };
        child.stdout.on("data", read);
        child.stderr.on("data", read);
        child.on("close", (status) => resolve({ status, output }));
      });
    },
    /** The administrator script of each elevated step (the logged script wraps it, encoded again). */
    elevated: () => readFileSync(log, "utf8").split("\n").filter((line) => line.includes("-EncodedCommand"))
      .map((line) => Buffer.from(line.split("-EncodedCommand ")[1]!.trim(), "base64").toString("utf16le"))
      .map((outer) => Buffer.from(/'-EncodedCommand','([A-Za-z0-9+/=]+)'/.exec(outer)![1]!, "base64").toString("utf16le")),
    cleanup: () => rmSync(dir, { recursive: true, force: true }),
  };
}

test("Windows: a failed look for leftover rules is said, and cleanup still finishes", SKIP, async () => {
  const fw = windowsFixture("fails");
  try {
    const result = await fw.run(["y"]);
    assert.equal(result.status, 0, result.output);
    assert.match(result.output, /Couldn't check for rules left by moved copies/);
    assert.match(result.output, /Castable's firewall rules are removed\./);
  } finally {
    fw.cleanup();
  }
});

test("Windows: rules left by a moved copy are shown with their path and IDs, and removed only on a Yes", SKIP, async () => {
  const old = "C:\\Old\\castable-receiver.exe";
  const lines = windowsAdminLines(old, 49494).join("\n");
  const [ssdp, http] = [/-Name '(Castable\.DLNA\.SSDP\.[0-9a-f]+)'/, /-Name '(Castable\.DLNA\.HTTP\.[0-9a-f]+)'/].map((re) => re.exec(lines)![1]!);
  const rows = [{ Name: ssdp!, DisplayName: "Castable DLNA discovery", Program: old }, { Name: http!, DisplayName: "Castable DLNA control", Program: old }];

  const declined = windowsFixture(rows);
  try {
    const result = await declined.run(["y", "n"]);
    assert.equal(result.status, 0, result.output);
    assert.match(result.output, new RegExp(`"Castable DLNA control" \\("${http}"\\) for C:\\\\Old`));
    assert.match(result.output, /Left unchanged/);
    assert.equal(declined.elevated().length, 1, "only the current copy's own pair was removed");
    assert.ok(!declined.elevated().some((script) => script.includes(ssdp!)));
  } finally {
    declined.cleanup();
  }

  const confirmed = windowsFixture(rows);
  try {
    const result = await confirmed.run(["y", "y"]);
    assert.equal(result.status, 0, result.output);
    const [, leftover] = confirmed.elevated();
    assert.ok(leftover?.includes(`-Name '${ssdp}','${http}'`), "exact IDs, no wildcard");
  } finally {
    confirmed.cleanup();
  }
});

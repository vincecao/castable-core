// `castable firewall` end to end against a fake firewalld that keeps a saved and a running
// configuration in files. Nothing here touches the machine's firewall: `sudo` and
// `firewall-cmd` are scripts in a temporary PATH.

import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const cli = fileURLToPath(new URL("../src/cli.tsx", import.meta.url));
const preload = fileURLToPath(new URL("./fixtures/as-linux.mjs", import.meta.url));
const cwd = fileURLToPath(new URL("..", import.meta.url));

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
  add) [ "$FW_FAIL" = "$store $item" ] && exit 1; grep -qxF "$line" "$file" || echo "$line" >> "$file" ;;
  remove) grep -vxF "$line" "$file" > "$file.tmp"; mv "$file.tmp" "$file" ;;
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
  writeFileSync(join(bin, "castable-receiver"), `#!/bin/sh\nprintf '%s\\n' '${JSON.stringify({ configDir: config, settingsFile: null, playersFile: null, logDir: null, runtimeBases: [] })}'\n`, { mode: 0o700 });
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

test("firewalld: a runtime-only rule survives, only absent entries are added, and each store is recorded on its own", SKIP, () => {
  const fw = fixture({ runtime: ["public service=ssdp", "public service=http"] });
  try {
    const result = fw.run(["firewall"], "y\n");
    assert.equal(result.status, 0, result.output);
    assert.ok(!fw.calls().includes("reload"), "no reload: it would replace the running configuration");
    assert.deepEqual(fw.permanent(), ["public service=ssdp", "public port=49494/tcp"]);
    assert.deepEqual(fw.runtime(), ["public service=ssdp", "public service=http", "public port=49494/tcp"]);
    assert.match(result.output, /Already configured: Allowing UDP 1900 in firewalld \(running configuration\)/);
    // The administrator's running ssdp entry is not claimed: Castable never added it there.
    assert.deepEqual(fw.records(), ["firewalld-permanent-0-public", "firewalld-permanent-49494-public", "firewalld-runtime-49494-public"]);

    const undo = fw.run(["firewall", "-D"], "y\n");
    assert.equal(undo.status, 0, undo.output);
    assert.deepEqual(fw.permanent(), []);
    assert.deepEqual(fw.runtime(), ["public service=ssdp", "public service=http"], "the entries Castable did not add stay");
    assert.deepEqual(fw.records(), []);
  } finally {
    fw.cleanup();
  }
});

test("firewalld: a failed store keeps what was applied, and a retry adds only what is missing", SKIP, () => {
  const fw = fixture();
  try {
    const failed = fw.run(["firewall"], "y\n", { FW_FAIL: "runtime port=49494/tcp" });
    assert.equal(failed.status, 1, failed.output);
    assert.deepEqual(fw.records(), ["firewalld-permanent-0-public", "firewalld-permanent-49494-public", "firewalld-runtime-0-public"]);

    const retry = fw.run(["firewall"], "y\n");
    assert.equal(retry.status, 0, retry.output);
    assert.equal(retry.output.match(/→ Allowing/g)?.length, 1, "only the missing entry is applied");
    assert.deepEqual(fw.runtime(), ["public service=ssdp", "public port=49494/tcp"]);
    assert.deepEqual(fw.records(), [
      "firewalld-permanent-0-public", "firewalld-permanent-49494-public", "firewalld-runtime-0-public", "firewalld-runtime-49494-public",
    ]);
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
    writeFileSync(join(fw.rules, `.firewalld-permanent-49494-public.${uuid}.pending`), "");
  };

  const declined = fixture({ permanent: ["public port=49494/tcp"] });
  try {
    pending(declined);
    const result = declined.run(["firewall", "-D"], "n\n");
    assert.equal(result.status, 0, result.output);
    assert.match(result.output, /interrupted before it kept a record/);
    assert.match(result.output, /firewall-cmd --permanent --zone=public --remove-port=49494\/tcp/);
    assert.deepEqual(declined.permanent(), ["public port=49494/tcp"], "declining leaves the rule");
    assert.equal(declined.records().length, 1, "and the receipt");
  } finally {
    declined.cleanup();
  }

  const confirmed = fixture({ permanent: ["public port=49494/tcp"] });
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

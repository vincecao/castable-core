#!/usr/bin/env node
// Bumps the one version Castable ships under, in every file that holds it:
// packages/cli and packages/protocol (package.json) and the Cargo workspace.
// Prints the new version. Run `cargo update --workspace` after, for Cargo.lock.
//
//   node scripts/bump-version.mjs patch | minor | major | 1.2.3
//
// The "Bump version" workflow runs this; it works the same locally.
import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const PACKAGES = ["packages/cli/package.json", "packages/protocol/package.json"];
const CARGO = "Cargo.toml";
const SEMVER = /^(\d+)\.(\d+)\.(\d+)$/;

const read = (p) => readFileSync(root + p, "utf8");
const current = JSON.parse(read(PACKAGES[0])).version;
const parts = SEMVER.exec(current)?.slice(1).map(Number);
if (!parts) fail(`${PACKAGES[0]} has version "${current}", not x.y.z`);

const [major, minor, patch] = parts;
const arg = process.argv[2];
const bumps = {
  major: `${major + 1}.0.0`,
  minor: `${major}.${minor + 1}.0`,
  patch: `${major}.${minor}.${patch + 1}`,
};
// Own keys only: `constructor` or `toString` must not pass as a bump.
const next = Object.hasOwn(bumps, arg ?? "")
  ? bumps[arg]
  : SEMVER.test(arg ?? "")
    ? arg
    : fail("usage: bump-version.mjs patch | minor | major | x.y.z");

// Check every file first, then write: a mismatch changes nothing.
// Only the version string is replaced, so each file keeps its own formatting.
const pkgVersion = /("version":\s*)"([^"]+)"/;
const cargoVersion = /(\[workspace\.package\][^[]*?\nversion = )"([^"]+)"/;
const edits = [...PACKAGES.map((p) => [p, pkgVersion]), [CARGO, cargoVersion]].map(([p, re]) => {
  const text = read(p);
  const found = re.exec(text);
  if (!found) fail(`no version found in ${p}`);
  if (found[2] !== current) fail(`${p} is ${found[2]} but ${PACKAGES[0]} is ${current}: fix by hand first`);
  return [p, text.replace(re, `$1"${next}"`)];
});
for (const [p, text] of edits) writeFileSync(root + p, text);

console.log(next);

function fail(message) {
  console.error(message);
  process.exit(1);
}

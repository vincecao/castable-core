#!/bin/sh
# Builds the two executables people download, side by side in dist/<name>/,
# and packs them into dist/<name>.tar.gz (or .zip on Windows targets).
#
#   scripts/build-release.sh                                  # this computer
#   scripts/build-release.sh aarch64-apple-darwin bun-darwin-arm64
#
# Needs cargo, bun and the JS dependencies (pnpm install). The release
# workflow runs it once per platform; see .github/workflows/release.yml.
set -eu
cd "$(dirname "$0")/.."

rust_target=${1:-}
bun_target=${2:-}
version=$(node -p 'require("./packages/cli/package.json").version')
# The CLI and the receiver ship together, so they must claim the same version.
cargo_version=$(cargo metadata --no-deps --format-version 1 |
  node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>console.log(JSON.parse(s).packages.find(p=>p.name==="castable-players").version))')
if [ "$version" != "$cargo_version" ]; then
  echo "packages/cli/package.json is $version but Cargo.toml is $cargo_version: bump both." >&2; exit 1
fi
case "${rust_target:-$(uname -s)}" in
  *windows*|MINGW*|MSYS*|CYGWIN*) exe=.exe ;;
  *) exe= ;;
esac
name="castable-$version-${rust_target:-$(uname -s | tr A-Z a-z)-$(uname -m)}"
out="dist/$name"

rm -rf "$out" && mkdir -p "$out"

if [ -n "$rust_target" ]; then
  cargo build --release --locked -p castable-players --bin castable-receiver --target "$rust_target"
  cp "target/$rust_target/release/castable-receiver$exe" "$out/"
else
  cargo build --release --locked -p castable-players --bin castable-receiver
  cp "target/release/castable-receiver$exe" "$out/"
fi

bun packages/cli/build-bin.ts --outfile "$out/castable$exe" ${bun_target:+--target "$bun_target"}
cp README.md LICENSE "$out/"

cd dist
if [ -n "$exe" ]; then
  rm -f "$name.zip"
  if command -v 7z >/dev/null 2>&1; then 7z a -bso0 "$name.zip" "$name"; else zip -qr "$name.zip" "$name"; fi
  echo "dist/$name.zip"
else
  tar -czf "$name.tar.gz" "$name"
  echo "dist/$name.tar.gz"
fi

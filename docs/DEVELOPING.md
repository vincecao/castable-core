# Developing Castable

For people working on Castable itself. Using it is in the [README](../README.md); the design is in
[ARCHITECTURE.md](ARCHITECTURE.md).

## Set up

From the repository root, install [mise](https://mise.jdx.dev), [activate it in your
shell](https://mise.jdx.dev/getting-started.html) (for zsh, `eval "$(mise activate zsh)"`), and
have a native build toolchain (on macOS, `xcode-select --install`):

```sh
mise trust && mise install
pnpm install --frozen-lockfile
cargo build --locked --release -p castable-players --bin castable-receiver
```

Inside the repo, `node`, `pnpm` and `cargo` now resolve to the versions in
[`.mise.toml`](../.mise.toml): Node 22, pnpm 10.28.0 and stable Rust. Without mise, install those
yourself. In scripts and CI, where activation does not run, prefix commands with `mise exec --`.
Java 21 is for the TLA+ model checks; Bun is needed only for the release build below.

Run the contributor checks:

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
pnpm typecheck
pnpm test
```

To try the receiver, run `pnpm castable setup`. The wizard saves local settings;
you only need a media player to try playback. The interactive helper `./scripts/setup.sh`
(Windows: `powershell -ExecutionPolicy Bypass -File scripts\setup.ps1`) also builds the receiver
and opens the wizard. It is not needed for the contributor checks.

After changing a shared type, regenerate the committed fixtures with
`UPDATE_FIXTURES=1 cargo test --test fixtures`.

## Releasing

`pnpm build:release` (`scripts/build-release.sh`) builds what people download: `castable-receiver`
from Cargo and `castable`, the CLI compiled into one executable with [bun](https://bun.sh)
(`packages/cli/build-bin.ts`). The compiled CLI looks for the receiver next to itself.

To publish, open **Actions → Bump version → Run workflow** on GitHub and pick `patch`, `minor` or
`major`. It bumps the version in `packages/cli`, `packages/protocol`, `Cargo.toml` and `Cargo.lock`
(`scripts/bump-version.mjs`), commits "Release vX.Y.Z" to `main`, tags it, then runs
`.github/workflows/release.yml` at that tag. It builds macOS (arm64, x64), Linux (x64, arm64) and
Windows (x64) and releases the archives and `SHA256SUMS`. Verify that a downloaded file was
attested by the release workflow at its published tag (substitute the actual version and filename):

```sh
gh attestation verify ./castable-X.Y.Z-linux-x64.tar.gz \
  --repo vincecao/castable-core \
  --signer-workflow vincecao/castable-core/.github/workflows/release.yml \
  --source-ref refs/tags/vX.Y.Z
```

The archives are not yet Authenticode-signed (Windows) or notarized (macOS). Both are required
before public desktop launch; build attestations do not replace platform signing.
Workflow actions are pinned to commit SHAs with the version in a comment; Dependabot bumps them.

Untick “Also build and publish the release” to only bump and tag. To publish later, select the tag
in **Actions → Release → Run workflow** and enable “Publish this run's release tag.” The tag must
contain the workflow. An unchecked run builds and checks every platform without publishing.
The release is a separate Actions run; check its status before sharing the downloads.

The same works by hand: `pnpm bump patch` (or `minor`, `major`, `1.2.3`), `cargo update --workspace`,
commit, then push a matching tag (`git push origin v0.0.2`). A release published in the GitHub UI
with a new tag gets its archives added the same way.

CI also checks `castable-net` for `aarch64-linux-android` and `aarch64-apple-ios` (add them with
`rustup target add`) and runs the TLA+ models with Java 21; see `.github/workflows/ci.yml`.

Shell notes: the commands above are for bash/zsh; in fish, `VAR=value cmd` works, and
`IP=$(...)` is `set IP (...)`. If `cargo` isn't found after installing Rust in fish, run
`fish_add_path ~/.cargo/bin` once.

## Repository layout

```
crates/castable-core/     LOGIC   session state machine, DLNA/UPnP parsing. Pure Rust, no I/O.
crates/castable-net/      I/O     SSDP discovery, HTTP/SOAP control, GENA events; the Player seam
crates/castable-players/  PLAYERS players.toml registry, control protocols, castable-receiver
packages/protocol/        WIRE    @castable/protocol: TypeScript mirrors of the core's JSON types
packages/cli/             CLI     @castable/cli: the setup wizard and live status (Ink)
fixtures/                         JSON written by the Rust tests, type-checked by TypeScript
models/cast-session/              TLA+ model of the cast session
models/system/                    TLA+ model of the whole system end to end (statechart charts in its README)
scripts/                          setup.sh, setup.ps1, fake-sender.sh
```

## Test without a phone

`scripts/fake-sender.sh` sends what a phone's cast button sends (macOS, Linux, or WSL/Git Bash):

```sh
scripts/make-sample.sh --hls                           # a fake test video (test pattern + tone); needs ffmpeg
python3 -m http.server 8000 --directory samples &      # serve it from this computer
IP=$(ipconfig getifaddr en0)                           # fish: set IP (ipconfig getifaddr en0)

scripts/fake-sender.sh cast "http://$IP:8000/sample.mp4"     # or .../hls/index.m3u8 for HLS
scripts/fake-sender.sh play
scripts/fake-sender.sh status        # CurrentTransportState: PLAYING
scripts/fake-sender.sh seek 0:01:30
```

`RECEIVER=http://host:port` points it at a receiver elsewhere (default `http://localhost:49494`).
Tests and examples use only made-up sources: `media.example.com` and `192.0.2.x` addresses
(reserved for examples), the generated sample above, and English titles.

### What you'll see

With the steps above, `castable start` shows the live status screen. Here a video is playing and the receiver has just
been renamed with `n` (type, Enter): phones see the new name at once, the video keeps playing, and
the name is saved. Captured from a real run with `scripts/fake-sender.sh` as the phone, so the
sender shows as curl; a phone shows its app. With a full-control player, `quality` fills in with
the resolution, codecs and bitrate.

```text
 ◉ Castable

 “Den TV” is ready · phones on the same Wi-Fi can cast now

 no player, log only · http://192.0.2.2:49494/desc.xml

 ● Playing sample

 source    192.0.2.2:8000 · MP4 · on demand
 from      curl 8.5.0 · 127.0.0.1
 quality   waiting for the player…

 00:59:32 cast: sample
 00:59:32 NO_MEDIA_PRESENT → TRANSITIONING
 00:59:32 TRANSITIONING → STOPPED
 00:59:32 play
 00:59:32 STOPPED → PLAYING
 00:59:37 renamed: “Den TV”

 space play/pause · ←→ 5 s (shift 1 s) · ↑↓ volume · m mute · < > speed · esc back
 q stop and quit · n rename · l open the log · r write a report
```

## Logs

Every line is a message plus named fields:

```
INFO control action="Seek"
INFO player command command="load" gen=1 url=https://… title="…" mime="video/mp4" live=false
INFO transport from="TRANSITIONING" to="PLAYING" gen=1
```

| Level | What it shows |
|---|---|
| `info` (default) | casts, sender actions, player commands and events, state changes, subscriptions |
| `debug` | also every HTTP request (peer, status, time in µs), SSDP search and status poll |
| `trace` | also playback progress, once a second |

- `RUST_LOG=debug castable-receiver`, or `RUST_LOG=castable_net::http=debug` for one part.
- `--log json` prints one JSON object per line; the status screen reads exactly this.
- A level that is off costs one check and builds nothing.
- The detailed log goes to `logs/receiver.log` in Castable's folder (the previous run's is
  `receiver.1.log`); `--log-file PATH` moves it, `--no-log-file` turns it off.
- Error codes are in [ERRORS.md](ERRORS.md), generated from the code.

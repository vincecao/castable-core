# castable-core

The core of [Castable](https://github.com/vincecao/castable-universal): a cast receiver for your
computer. Phones with a DLNA cast button find it on the Wi-Fi and play videos on it, in the player
you choose. This repository holds the logic, the network layer, the player registry and the
command-line setup; the apps and screens live in `castable-universal`.

## Install

Download the archive for your computer from the
[latest release](https://github.com/vincecao/castable-core/releases/latest):

| Computer | File |
| --- | --- |
| Mac with Apple silicon (M1 and later) | `castable-<version>-macos-arm64.tar.gz` |
| Intel Mac | `castable-<version>-macos-x64.tar.gz` |
| Linux | `castable-<version>-linux-x64.tar.gz` (or `linux-arm64` on ARM) |
| Windows | `castable-<version>-windows-x64.zip` |

Not sure which Mac? Run `uname -m`: `arm64` is Apple silicon, `x86_64` is Intel.

Then, in a terminal (macOS and Linux):

```sh
cd ~/Downloads/castable-<version>-<os>-<arch>             # the unpacked folder
xattr -d com.apple.quarantine castable castable-receiver  # macOS only: the builds aren't signed yet
./castable                                                # ./ runs it from this folder
```

To type just `castable` from any folder, move both programs onto your `PATH` and keep them
together: `sudo mv castable castable-receiver /usr/local/bin/`. On Windows, run `castable.exe`.
Nothing else is needed: no Rust, Node or pnpm.

If it doesn't start:

- `command not found`: the folder isn't on your `PATH`. Run `./castable`, or move it as above.
- `permission denied`: run `chmod +x castable castable-receiver`.
- `bad CPU type` or `cannot execute binary file`: the archive is for another chip. Check with
  `uname -m` (`arm64` = Apple silicon, `x86_64` = Intel) and download the matching file. An Intel
  build also runs on Apple silicon once Rosetta is installed:
  `softwareupdate --install-rosetta --agree-to-license`.
- macOS says it "cannot be opened" or "is damaged": run the `xattr` line above.

The first run opens the setup wizard. The wizard is keyboard only: ↑↓ to move, Enter to choose,
Esc to go back. It asks for:

1. the name phones will show (for example "Living room"; it suggests "Castable (your computer's name)")
2. the player: mpv first (recommended), then installed players, with full control (mpv, IINA, VLC)
   before start-only ones (QuickTime, ffplay, MPC-HC, PotPlayer, the browser)
3. the network port: 49494 (Castable's own, so the address stays the same), a free one each time,
   or one you type

Then it starts the receiver with a live status screen. Open a cast app on a phone on the same Wi-Fi
(mconnect or TV Assist on iPhone, BubbleUPnP on Android, or any video app with a DLNA/"TV" button)
and pick the name you chose.

**Install mpv first.** Many streams only play when the player sends the headers the phone gave
(Referer, User-Agent). mpv and IINA send all of them and VLC sends those two, so they play the most
casts and you can pause and seek from the phone. QuickTime, ffplay and the browser send none, so
those streams fail there.

| Computer | Install mpv |
| --- | --- |
| macOS | `brew install mpv` (or IINA: `brew install --cask iina`) |
| Linux | `sudo apt install mpv` (or your distribution's package manager) |
| Windows | download it from [mpv.io/installation](https://mpv.io/installation/) |

On macOS with Homebrew, you can also press `i` on mpv in the setup wizard to install it from there
(on Windows, `i` works for VLC and ffplay through winget). Otherwise run the command, then
`castable setup` and pick it.

## Everyday use

```sh
castable                 # start (or set up, the first time)
castable setup           # change name, player or port
castable start           # live status: what's playing, from which phone, resolution, codecs, bitrate,
                         # position; q stop · n rename · l open the log · r write a report
                         # player keys: space play/pause · ←→ 5 s (shift 1 s) · J / L 10 s
                         # ↑↓ volume · m mute · < > speed · esc back to waiting
castable players         # which players this computer has
castable --version
```

Working from a clone instead? Every command is also `pnpm castable …`; see [Develop](#develop).

### What you'll see

`castable start` shows a live status screen. Here a video is playing and the receiver has just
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

The receiver also runs on its own, with flags that override the settings file:

```sh
castable-receiver --name "My Mac" --player mpv --port 49494
castable-receiver --player 'open -a "QuickTime Player" {url}'   # any command
castable-receiver --players
```

Settings live in `config.toml` in Castable's folder: `~/.config/castable` on macOS and Linux,
`%APPDATA%\castable` on Windows.

Players show titles and subtitles in a font that covers Chinese, Japanese and Korean as well as
Latin: PingFang SC on macOS, Microsoft YaHei on Windows, Noto Sans CJK SC on Linux. To use another,
add `font = "Songti SC"` to `config.toml`; `font = ""` keeps the player's own. When the phone sends
no title, the player shows the video's file name, decoded (`Episode 1`, not `Episode%201`).

## Players

Players are data, not code. Each is an entry in
[`crates/castable-players/players.toml`](crates/castable-players/players.toml): a program, its
arguments with placeholders (`{url}`, `{title}`, `{referer}`...), and how to control it:

| control | what works | players |
| --- | --- | --- |
| `mpv-ipc` | play, pause, seek, volume, real loaded / progress / end | mpv, IINA |
| `vlc-http` | the same, through VLC's web remote | VLC |
| `launch` | start and stop only | QuickTime, ffplay, MPC-HC, PotPlayer, browser |

**Add a player** for yourself in `players.toml` in Castable's folder, or for everyone with a pull
request to the built-in file. A player that speaks one of the protocols above needs no code:

```toml
[players.celluloid]
description = "Celluloid (Linux, built on mpv), full control"
program = ["celluloid"]
args = ["--mpv-input-ipc-server={ipc}", "--mpv-pause", "{url}"]
control = "mpv-ipc"
platforms = ["linux"]
```

A typo is reported with the player's name when the receiver starts. A new protocol is a variant of
`Control` in `src/spec.rs` and a module like `src/mpv.rs`.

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

### Errors

Every error has a code, the same whichever player or phone hit it. The first digit is its category:
1xx player, 2xx network, 4xx media, 6xx phone commands, 7xx settings, 8xx this computer.

```
WARN player event event="load_failed" code="E403" error="forbidden" category="media" detail="[ffmpeg] https: HTTP error 403 Forbidden"
```

The full list is in [docs/ERRORS.md](docs/ERRORS.md), generated from the code.

### Reporting a problem

Every run also writes a detailed log, including what the player printed, to `logs/receiver.log` in
Castable's folder (the previous run's is `receiver.1.log`). To share it:

```sh
castable report             # or: castable-receiver --report [FILE]
```

While `castable start` runs, press `r` to write a report and open it, or `l` to open the log.

This writes `castable-report-….md` with your OS, settings, players, the error codes seen and the
last log lines. URL queries, passwords, tokens and cookies are replaced with `…`. Check it, then
attach it to an [issue](https://github.com/vincecao/castable-core/issues/new).
`--log-file PATH` moves the log; `--no-log-file` turns it off.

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

## Structure

The full design (layers, the session state machine, the cast flow, players, logging) is in
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), a living document kept current with the code.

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

Design rules:

- **Discriminated unions everywhere.** State is one enum whose variants carry only the data valid
  in them (`Phase`, `Delivery`, `Action`, `PlayerCommand`, `PlayerEvent`, `Control`; the wizard's
  `Step`), mirrored as tagged unions in TypeScript. Invalid states can't be written down.
- **Pure transitions.** The session, the wizard and the status screen are reducers: input in, next
  state out. I/O lives at the edges (`castable-net`, `castable-players`, `cli/src/system.ts`).
- **Derive, don't store.** The UPnP transport state, the available actions and the event payloads
  are computed from the one state value.
- **One source per fact.** Services, URLs and state variables are defined once (`service.rs`);
  players once (`players.toml`); OS paths once (the receiver, which the CLI asks).
- **Model first.** The cast session is checked in TLA+, and the same rules are checked against the
  Rust code by an exhaustive test (`tests/session_model.rs`).

## Develop

From a clone, the setup script installs what's missing (Rust, Node 22, pnpm; a player if you want
one), builds the receiver, and opens the setup wizard:

```sh
./scripts/setup.sh                                                  # macOS or Linux
powershell -ExecutionPolicy Bypass -File scripts\setup.ps1          # Windows
```

With [mise](https://mise.jdx.dev), run `mise trust && mise install` first: it installs the
versions pinned in `.mise.toml` (mise won't read a cloned repo's config until you trust it).

Without the script, run once `pnpm install` (the CLI's dependencies) and
`cargo build --release -p castable-players --bin castable-receiver` (or let `pnpm castable setup`
build it). Then `pnpm castable …` runs the CLI straight from the TypeScript source, with the
receiver from `target/`.

```sh
mise trust && mise install                      # optional: node, pnpm, rust, java from .mise.toml
cargo test                                      # Rust: unit, model, end-to-end, fixtures
pnpm install && pnpm typecheck && pnpm test     # TypeScript: wire types, CLI reducers
UPDATE_FIXTURES=1 cargo test --test fixtures    # after changing a shared type
cargo fmt && cargo clippy --all-targets -- -D warnings
pnpm build:release                              # dist/: the downloadable castable + castable-receiver (needs bun)
```

### Releasing

`pnpm build:release` (`scripts/build-release.sh`) builds what people download: `castable-receiver`
from Cargo and `castable`, the CLI compiled into one executable with [bun](https://bun.sh)
(`packages/cli/build-bin.ts`). The compiled CLI looks for the receiver next to itself.

To publish, open **Actions → Bump version → Run workflow** on GitHub and pick `patch`, `minor` or
`major`. It bumps the version in `packages/cli`, `packages/protocol`, `Cargo.toml` and `Cargo.lock`
(`scripts/bump-version.mjs`), commits "Release vX.Y.Z" to `main`, tags it, then runs
`.github/workflows/release.yml`. That builds macOS (arm64, x64), Linux (x64, arm64) and Windows
(x64), checks each starts, and creates the GitHub release with the archives and `SHA256SUMS`.
Untick "Also build and publish the release" to only bump and tag; to publish that tag later, open
**Actions → Release → Run workflow** and type it in the "tag" box (for example `v0.0.2`).

The same works by hand: `pnpm bump patch` (or `minor`, `major`, `1.2.3`), `cargo update --workspace`,
commit, then push a matching tag (`git push origin v0.0.2`). A release published in the GitHub UI
with a new tag gets its archives added the same way. Release → Run workflow with the "tag" box left
empty builds and checks every platform without publishing, whichever branch or tag it runs from.

CI also checks `castable-net` for `aarch64-linux-android` and `aarch64-apple-ios` (add them with
`rustup target add`) and runs the TLA+ models with Java 21; see `.github/workflows/ci.yml`.

Shell notes: the commands above are for bash/zsh; in fish, `VAR=value cmd` works, and
`IP=$(...)` is `set IP (...)`. If `cargo` isn't found after installing Rust in fish, run
`fish_add_path ~/.cargo/bin` once.

## License
MIT. Castable implements the public UPnP AV / DLNA specifications. Thanks to [LeanCast](https://github.com/addozhang/leancast), whose minimal receiver inspired the project; Castable contains none of its code.

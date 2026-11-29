# castable-core

The open-source core of Castable: a cast receiver for your computer. Phones with a DLNA cast
button find it on the Wi-Fi and play videos on it, in the player you choose. This repository holds
the protocol, the session logic, the network layer, the player registry and the command-line
setup. Castable's apps and screens are a separate product and aren't part of this repository.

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
2. the player: the recommended one first (IINA on macOS, mpv on Linux and Windows), then installed
   players, with full control (mpv, IINA, VLC) before start-only ones (QuickTime, ffplay, MPC-HC,
   PotPlayer, the browser)
3. the network port: 49494 (Castable's own, so the address stays the same), a free one each time,
   or one you type

Then it starts the receiver with a live status screen. Open a cast app on a phone on the same Wi-Fi
(mconnect or TV Assist on iPhone, BubbleUPnP on Android, or any video app with a DLNA/"TV" button)
and pick the name you chose.

**Install a recommended player first.** Many streams only play when the player sends the headers
the phone gave (Referer, User-Agent). mpv and IINA send all of them and VLC sends those two, so they
play the most casts and you can pause and seek from the phone. QuickTime, ffplay and the browser
send none, so those streams fail there.

| Computer | Recommended | Install |
| --- | --- | --- |
| macOS | IINA (built on mpv; a prebuilt app) | `brew install --cask iina`, or download from [iina.io](https://iina.io) |
| Linux | mpv | `sudo apt install mpv` (or your distribution's package manager) |
| Windows | mpv | `winget install shinchiro.mpv` (a third-party repackage of mpv's builds), or the official ones from [mpv.io/installation](https://mpv.io/installation/) |

On macOS, `brew install mpv` works too, but on an Intel Mac Homebrew may build it from source, which
can take hours. In the setup wizard, press `i` on a player to install it from there: IINA on macOS (Homebrew),
mpv, VLC and ffplay on Windows (winget). If it fails, the screen shows why, and `i` tries again. On
Linux, run the command shown, then `castable setup` again.

## Everyday use

```sh
castable                 # start (or set up, the first time)
castable setup           # change name, player or port
castable start           # live status: what's playing, from which phone, quality, position
castable players         # which players this computer has
castable report          # write a report to attach to an issue
castable --version
```

While `castable start` runs: space play/pause · ←→ seek 5 s (shift 1 s) · J / L 10 s · ↑↓ volume ·
m mute · < > speed · esc back to waiting · n rename · l open the log · r write a report · q quit.

The receiver also runs on its own, with flags that override the settings:
`castable-receiver --name "My Mac" --player mpv --port 49494`, or any command with
`--player 'open -a "QuickTime Player" {url}'`.

Settings live in `config.toml` in Castable's folder: `~/.config/castable` on macOS and Linux,
`%APPDATA%\castable` on Windows. Titles and subtitles use a font that also covers Chinese, Japanese
and Korean; set `font = "Songti SC"` there to pick another, or `font = ""` for the player's own.

## Players

| control | what works | players |
| --- | --- | --- |
| `mpv-ipc` | play, pause, seek, volume, real loaded / progress / end | mpv, IINA |
| `vlc-http` | the same, through VLC's web remote | VLC |
| `launch` | start and stop only | QuickTime, ffplay, MPC-HC, PotPlayer, browser |

Players are entries in [`players.toml`](crates/castable-players/players.toml), not code. To add one,
copy an entry into `players.toml` in Castable's folder (the file's header lists every field), or
send a pull request for the built-in file.

## When something goes wrong

Every error has a code; [docs/ERRORS.md](docs/ERRORS.md) lists them all. Each run writes a detailed
log to `logs/receiver.log` in Castable's folder. `castable report` (or `r` while running) writes
`castable-report-….md` with your OS, settings, players, errors and the last log lines, with URL
queries, passwords, tokens and cookies hidden. Check it, then attach it to an
[issue](https://github.com/vincecao/castable-core/issues/new).

## Develop

Setting up a clone, running the tests, testing without a phone, logs and releasing are in
[docs/DEVELOPING.md](docs/DEVELOPING.md). The design is in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
From a clone, every command is also `pnpm castable …`.

## License
MIT. Castable implements the public UPnP AV / DLNA specifications. Thanks to [LeanCast](https://github.com/addozhang/leancast), whose minimal receiver inspired the project; Castable contains none of its code.

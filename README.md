# castable-core

The open-source core of [Castable](https://castable.vince-amazing.com): a cast receiver (a DLNA/UPnP
media renderer) for your computer. Phones with a DLNA cast button find it on the Wi-Fi and play
videos on it, in the player you choose. This repository holds the protocol, the session logic, the
network layer, the player registry and the command-line setup. Castable's apps and screens are a
separate product and aren't part of this repository.

Looking for the app? [Download Castable](https://castable.vince-amazing.com/download) for macOS,
Android or Android TV, or read the [DLNA guides](https://castable.vince-amazing.com/guides).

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
together: `sudo mv castable castable-receiver /usr/local/bin/`. Nothing else is needed: no Rust,
Node or pnpm.

On Windows, unzip the archive, open the folder, and run `castable.exe` from PowerShell or Command
Prompt (`.\castable.exe`). Keep `castable.exe` and `castable-receiver.exe` together, in a folder
you'll keep (a new folder is a new program to the firewall). If SmartScreen says "Windows protected
your PC", choose More info › Run anyway: the builds aren't signed yet.

**The first start asks for network access. Allow it, or phones won't find the computer:** on
Windows, tick "Private networks" and choose Allow (and make sure your Wi-Fi is set to Private); on
macOS, choose Allow for incoming connections and, if asked, let your terminal app find devices on
the local network. Linux asks nothing. **Only run `castable firewall` if the receiver’s firewall
is blocking DLNA on a trusted LAN.** Skip it if casting already works. See
[Phones can't find it](#phones-cant-find-it) to narrow down the cause first.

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
castable                       # start (or set up, the first time)
castable start                 # live status: what's playing, from which phone, quality, position
castable setup                 # the quick wizard: name, player (install and switch), port
castable players               # the players here, the one in use, the ones Castable installed
castable players install mpv   # install a player (brew or winget) and switch to it
castable players use vlc       # switch to an installed player
castable firewall              # optional: preview firewall changes if DLNA is blocked
castable reset                 # start over: settings, logs, temp files, players Castable installed
castable uninstall             # everything, including the firewall rules and the programs
castable report                # write a report to attach to an issue
castable help                  # the commands, and what to check when phones can't find this computer
castable version
```

While `castable start` runs: space play/pause · ←→ seek 5 s (shift 1 s) · J / L 10 s · ↑↓ volume ·
m mute · < > speed · o reopen the player · esc back to waiting · q quit.

Every other command is a key there too, so you never have to leave it: `s` setup (change the
name, player or port; Esc on the first step comes back), `p` players (then `s` to install or switch),
`h` help, `f` firewall (then Enter to come back), `x` reset, `u` uninstall, `n` rename, `l` open the
log, `r` write a report.

Closed the player window by accident? The cast is kept: press `o` (or space) and it opens again
where it was. A phone's Play does the same.

The receiver also runs on its own, with flags that override the settings:
`castable-receiver --name "My Mac" --player mpv --port 49494`, or any command with
`--player 'open -a "QuickTime Player" {url}'`.

Settings live in `config.toml` in Castable's folder: `~/.config/castable` on macOS and Linux,
`%APPDATA%\castable` on Windows. Titles and subtitles use a font that also covers Chinese, Japanese
and Korean; set `font = "Songti SC"` there to pick another, or `font = ""` for the player's own.

## Phones can't find it

Use Castable only on a **trusted LAN**. DLNA control has no sign-in or pairing: devices that
can reach the receiver's HTTP port can control playback and choose what the player fetches.
Do not forward either port, use a public network, or disable your firewall to make it work.
For Rust embedding, `castable_net::start` and its restart API do not modify firewall rules,
network profiles, or routers. `Config::named` accepts HTTP on all IPv4 interfaces; for local-only
embedding, bind `Config::http` to `127.0.0.1` and set `Config::ssdp` to `SsdpMode::Disabled`.
Disabling discovery alone does not restrict HTTP. Media URL checks are not a fetch sandbox.

A phone finds the receiver by asking the network "who's there?" (SSDP, UDP port 1900), then plays
through the receiver's TCP port (49494 unless you chose another). Both must reach the computer.
`castable firewall` is a separate, privileged command, not a setup step. Use it only if the
receiver's firewall is blocking DLNA on a trusted LAN. On Windows it adds only Castable's DLNA
port rules for the local subnet on Private networks without changing profiles. On Linux it adds
source-scoped IPv4 rules and offers to replace older unrestricted rules. Review the listed
subnets and removals; on managed networks, ask your administrator first. `castable help` shows
the steps for your OS.
Review every detected subnet: a subnet is not proof of trust. If a listed subnet is not trusted,
decline and configure only the trusted subnet by hand using `castable help`.
Review the exact commands printed by `castable firewall` before answering **Yes**. Declining
leaves settings unchanged. `castable firewall -D` and uninstall likewise preview removals and
ask before changing the firewall. If cleanup fails, retry before deleting Castable.
To review rules left by older Windows or Linux releases, run `castable firewall -D --legacy`
before uninstalling. It asks separately before removing rules for the exact Windows executable
or matching Linux ports in UFW and firewalld's current default zone. Review other old Linux ports
and zones manually: there is no way to tell which app created those legacy rules.

**First, on every computer:**

- Phone and computer on the same network: not a guest network, and the phone's VPN off. Their
  addresses usually share the first three numbers (192.168.1.20 and 192.168.1.35).
- iPhone: the cast app needs Local Network access (Settings › Privacy & Security › Local Network).
- Guest networks can intentionally keep devices apart (AP or client isolation). Switch both
  devices to a trusted network instead of weakening guest isolation.
- To tell which part is blocked, open the address `castable start` shows (`http://…/desc.xml`) in
  the phone's browser. If it loads, HTTP is reachable; check that the sender supports DLNA,
  has local network permission, and can reach SSDP (UDP 1900).

**Windows.** On a trusted LAN, check that the active Wi-Fi or Ethernet connection is set to
**Private** under Settings › Network & internet. Do not change public or guest connections.
If Windows Defender Firewall is blocking the receiver, `castable firewall` can allow UDP 1900
and the configured TCP port for this executable from the directly connected subnet. If a
separate firewall or existing Block rule still denies traffic, ask its administrator to review it.
Test using a DLNA sender afterward.

**macOS.**

1. Firewall (System Settings › Network › Firewall): when asked whether `castable-receiver` may
   accept incoming connections, choose Allow. Use `castable firewall` only if the firewall still
   blocks the receiver. By hand:
   `sudo /usr/libexec/ApplicationFirewall/socketfilterfw --add "$(which castable-receiver)"`, then
   the same with `--unblockapp` (outside your `PATH`, give the file's full path instead). "Block all incoming connections" (Firewall › Options) must be off.
2. Local Network (macOS 15 and later): when asked whether your terminal app (Terminal, iTerm,
   VS Code…) may find devices on your local network, choose Allow. To change it later: System
   Settings › Privacy & Security › Local Network, then quit and reopen the terminal app.

**Linux.** If the firewall is blocking discovery or playback, allow only UDP 1900 and the actual
TCP port from the trusted LAN's interface or subnet. Configure this explicitly if the machine
uses a public or mixed network. `castable firewall` creates port rules; UFW's default scope is
all interfaces and firewalld uses the selected zone. Review those scopes before confirming.

Port rules need a fixed port: keep 49494 (or your own) in `castable setup`, not "a free one each
time". Inside WSL 2 on Windows, phones can't reach Linux: run the Windows build instead.

HTTP listens on all IPv4 interfaces by default. SSDP advertises on usable IPv4 interfaces,
which may include virtual adapters. Limit access with the bind address and firewall.

## Undo, reset, uninstall

Each command that changes your computer has a reverse, `-D`, and the bigger clean-ups are made of
them. Each one lists what it will do and asks first (`--yes` does not skip firewall confirmation):

| Command | Does | Reverse |
| --- | --- | --- |
| `castable firewall` | previews rules and asks before allowing Castable through the firewall | `castable firewall -D` previews and removes Castable's named Windows rules, the macOS application entry, or the recorded Linux rules. `-D --legacy` separately previews older rule cleanup. |
| `castable players install NAME` | installs a player with brew or winget and switches to it; setup's `i` does the same | `castable players -D [NAME]` uninstalls players Castable installed (all, or NAME), and switches away from one in use |
| `castable reset` | `players -D`, then deletes Castable's folder (`~/.config/castable`, or `%APPDATA%\castable`: settings, your `players.toml`, logs, reports) and leftover player sockets in the temp folder | run `castable` to set up again |
| `castable uninstall` | `firewall -D`, `reset`, then `castable` and `castable-receiver` and the unpacked release folder (on Windows a moment after the command ends; in `/usr/local/bin` it asks for your password) | download it again |

Castable keeps a list of the players it installed (`installed-players.json` in its folder), so it
only ever removes those: players you installed yourself stay. A player it can't remove (the
removal failed) stays on that list, so `castable players -D` can try again. Nothing removes the
downloaded archive, reports you saved elsewhere, or network settings you changed (a network set to
Private stays Private). Quit `castable start` first. From a clone, the programs stay: delete the
clone yourself.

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

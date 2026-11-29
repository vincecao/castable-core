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
together: `sudo mv castable castable-receiver /usr/local/bin/`. Nothing else is needed: no Rust,
Node or pnpm.

On Windows, unzip the archive, open the folder, and run `castable.exe` from PowerShell or Command
Prompt (`.\castable.exe`). Keep `castable.exe` and `castable-receiver.exe` together, in a folder
you'll keep (a new folder is a new program to the firewall). If SmartScreen says "Windows protected
your PC", choose More info › Run anyway: the builds aren't signed yet.

**The first start asks for network access. Allow it, or phones won't find the computer:** on
Windows, tick "Private networks" and choose Allow (and make sure your Wi-Fi is set to Private); on
macOS, choose Allow for incoming connections and, if asked, let your terminal app find devices on
the local network. Linux asks nothing, but a firewall (ufw, firewalld) blocks phones until you
allow them. Missed it? Run `castable firewall`. Details are in
[Phones can't find it](#phones-cant-find-it).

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
castable firewall              # let phones through this computer's firewall (asks for permission)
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

A phone finds the receiver by asking the network "who's there?" (SSDP, UDP port 1900), then plays
through the receiver's TCP port (49494 unless you chose another). Both must reach the computer.
**The quick fix is `castable firewall`:** it allows Castable through this computer's firewall,
with the real path and port filled in. Windows asks once for permission (a UAC prompt), macOS and
Linux for your password. On Windows it also removes old Block rules and, if your network is Public,
offers to set it to Private (`castable firewall --private` does that without asking).
`castable help` prints the steps below for your OS; on Windows it also warns when the network is
Public or a firewall rule blocks Castable.

**First, on every computer:**

- Phone and computer on the same network: not a guest network, and the phone's VPN off. Their
  addresses usually share the first three numbers (192.168.1.20 and 192.168.1.35).
- iPhone: the cast app needs Local Network access (Settings › Privacy & Security › Local Network).
- Some routers keep devices apart ("AP isolation", "client isolation"): turn it off in the
  router's settings, or try another network. A VPN on the computer can get in the way too.
- To tell which part is blocked, open the address `castable start` shows (`http://…/desc.xml`) in
  the phone's browser. If it loads, the phone reaches the computer and only discovery (UDP 1900) is
  blocked. If it doesn't, a firewall or the network is in the way.

**Windows.** Two settings block phones most often:

1. The network is Public, and Windows hides the computer on public networks. Settings › Network &
   internet › Wi-Fi (or Ethernet) › your network › Network profile type: **Private**.
2. Windows Defender Firewall blocks `castable-receiver.exe`. Windows asks the first time it
   starts: tick Private networks, Allow. If you chose Cancel, missed the prompt, or moved or updated
   Castable, run `castable firewall` and choose Yes. By hand, the same in PowerShell **as
   administrator** (use your folder in the second line):

   ```powershell
   Get-NetFirewallApplicationFilter | Where-Object Program -like '*castable-receiver.exe' | Get-NetFirewallRule | Remove-NetFirewallRule
   New-NetFirewallRule -DisplayName "Castable receiver" -Direction Inbound -Action Allow -Profile Private -Program "C:\path\to\castable-receiver.exe"
   ```

   The first line removes old rules for Castable (a Block rule wins over an Allow rule); the second
   allows this copy. Another firewall or antivirus (Norton, McAfee, Kaspersky, ESET…) needs
   Castable allowed in its own settings too.

**macOS.**

1. Firewall (System Settings › Network › Firewall): when asked whether `castable-receiver` may
   accept incoming connections, choose Allow, or run `castable firewall`. By hand:
   `sudo /usr/libexec/ApplicationFirewall/socketfilterfw --add "$(which castable-receiver)"`, then
   the same with `--unblockapp` (outside your `PATH`, give the file's full path instead). "Block all incoming connections" (Firewall › Options) must be off.
2. Local Network (macOS 15 and later): when asked whether your terminal app (Terminal, iTerm,
   VS Code…) may find devices on your local network, choose Allow. To change it later: System
   Settings › Privacy & Security › Local Network, then quit and reopen the terminal app.

**Linux.** Allow UDP 1900 and the receiver's port if a firewall is on. `castable firewall` does it
for ufw and firewalld; by hand:

```sh
sudo ufw allow 1900/udp && sudo ufw allow 49494/tcp                                   # ufw (Ubuntu, Mint, Debian)
sudo firewall-cmd --permanent --add-service=ssdp --add-port=49494/tcp && sudo firewall-cmd --reload   # firewalld (Fedora, RHEL)
```

Port rules need a fixed port: keep 49494 (or your own) in `castable setup`, not "a free one each
time". Inside WSL 2 on Windows, phones can't reach Linux: run the Windows build instead.

Castable listens on every network the computer has (Wi-Fi, Ethernet, VPN and virtual adapters such
as Hyper-V, WSL or Docker), so a virtual adapter doesn't hide it from the Wi-Fi.

## Undo, reset, uninstall

Each command that changes your computer has a reverse, `-D`, and the bigger clean-ups are made of
them. Each one lists what it will do and asks first (`--yes` skips the question):

| Command | Does | Reverse |
| --- | --- | --- |
| `castable firewall` | allows Castable through the firewall | `castable firewall -D` removes those rules (Windows: every rule for `castable-receiver.exe`, one permission prompt; macOS: the firewall entry; Linux: the ufw / firewalld rules for UDP 1900 and the port, so another app that needs UDP 1900 has to allow it again) |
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

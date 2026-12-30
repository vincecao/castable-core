# Castable architecture

How the Castable core is put together and why. **This is a living document.** Any change to a
layer, a shared type, a state or a rule below updates this file in the same PR (see
[Keeping this current](#keeping-this-current)).

The apps that sit on top of this core are a separate closed-source product with their own
architecture document; it isn't linked from here.

## 1. The bigger picture

Castable is three products that share one data type, the **`MediaDescriptor`** (a URL plus how to
fetch it: headers, referer, kind, title, optional artwork and optional sender-declared duration).

```mermaid
flowchart LR
  subgraph Sources
    S1[Stream URL]
    S2[Local file]
    S3[TVBox bridge plugin]
  end
  subgraph Cast library
    C1[DLNA] --- C2[Chromecast] --- C3[AirPlay] --- C4[Remote Playback] --- C5[Direct link]
  end
  subgraph Receiver
    R1[iOS] --- R2[Android] --- R3[Desktop] --- R4[Extension] --- R5[Web]
  end
  Sources -- MediaDescriptor --> C1
  C1 -- MediaDescriptor --> Receiver
```

| Repo | Holds |
| --- | --- |
| **castable-core** (this repo) | Everything a receiver *decides*: the session, the DLNA/UPnP protocol, discovery and control over the network, desktop players, the setup CLI, and the wire types for TypeScript. No UI. |
| **The apps** (closed source) | Everything a receiver *shows*: shared React screens, the web video player, and one folder per platform. It includes this repo as the `core/` submodule. |

Today the core implements the **DLNA receiver** and an optional **FCast v2** sender adapter
for the same media. The other cast protocols and the sources are roadmap; they plug in at the same
seams (§4).

## 2. Layers

```mermaid
flowchart TB
  subgraph core["crates/castable-core — LOGIC (pure, no I/O)"]
    session[session.rs<br/>Phase state machine]
    renderer[renderer.rs<br/>DLNA adapter + receiver view]
    playback[playback.rs<br/>Sender status, errors and media admission]
    proto[descriptor · didl · soap · xml · time · service · device]
  end
  subgraph net["crates/castable-net — I/O"]
    ssdp[ssdp.rs<br/>discovery]
    http[http.rs<br/>SOAP control + descriptions]
    gena[gena.rs<br/>event subscriptions]
    sender[Sender<br/>Typed input from another adapter]
    fcast[fcast.rs<br/>optional FCast v2 adapter]
    actor[actor.rs<br/>owns the Session]
    proxy[proxy.rs · byterange.rs<br/>loopback proxy, byte-range playlists]
    enhance[enhance.rs<br/>user-installed extractor pipeline]
    seam[player.rs<br/>Player trait]
  end
  subgraph players["crates/castable-players — PLAYERS"]
    reg[spec.rs + players.toml<br/>registry]
    ext[external.rs · mpv.rs · vlc.rs · process.rs]
    bin[bin/castable-receiver]
  end
  subgraph ts["packages/ — TypeScript"]
    wire["protocol: @castable/protocol<br/>wire types"]
    cli["cli: @castable/cli<br/>Ink wizard + status"]
  end
  net --> core
  players --> net
  cli -. runs, reads JSON logs .-> bin
  cli --> wire
  wire -. mirrors, checked by fixtures .- core
```

Dependencies only point down. `castable-core` depends on serde, quick-xml and thiserror; it never
touches a socket, a clock or a process, so all of its behaviour is unit-testable.

| Layer | Path | May do | Must not do |
| --- | --- | --- | --- |
| Logic | `crates/castable-core` | Parse and build UPnP XML, decide state transitions | I/O of any kind, logging setup, async runtime |
| I/O | `crates/castable-net` | Sockets, HTTP, multicast, timers, tracing | Decide session behaviour (it asks the core) |
| Players | `crates/castable-players` | Spawn programs, speak mpv IPC / VLC HTTP, read config | Know about UPnP |
| Wire | `packages/protocol` | Types only | Depend on anything |
| CLI | `packages/cli` | Terminal UI, run the receiver binary | Duplicate OS logic the binary already has |

## 3. The session (the heart)

`session.rs` holds the whole receiver state as **one enum**. Each variant carries only the data
that is valid in it:

```rust
enum Phase {
    Idle,
    Loading  { cast: Cast, then: AfterLoad },      // AfterLoad = Hold | Play
    Loaded   { cast: Cast, playback: Playback },   // Stopped | Playing | Paused
    Unloaded { cast: Cast, why: Unloaded },        // StoppedWhileLoading | LoadFailed(reason) | PlayerClosed
}
```

```mermaid
stateDiagram-v2
  [*] --> Idle
  Idle --> Loading: a phone casts a URL
  Loading --> Loading: play / seek [held until loaded]
  Loading --> Loaded: the player loaded it
  Loading --> Unloaded: stop · the load fails
  Loaded --> Loaded: play · pause · stop · seek · progress
  Loaded --> Unloaded: the load fails mid-play · the player closes
  Loading --> Unloaded: the player closes
  Loaded --> Loaded: it ends [Stopped]
  Unloaded --> Loading: play [retry]
  Loading --> Loading: a new cast [new Gen]
  Loaded --> Loading: a new cast [new Gen]
  Unloaded --> Loading: a new cast [new Gen]
```

Inputs come from two sides and produce **`PlayerCommand`s** for whoever plays the video:

| Input | Type | Comes from |
| --- | --- | --- |
| Sender commands | `SenderCommand` (`SetUri`, `Play`, `Pause`, `Stop`, `Seek`) | The DLNA adapter or an identified sender from `Handle::sender()`. DLNA volume and mute go through the renderer as receiver-wide mixer controls. |
| Screen presses | `ScreenCommand { gen, command: ScreenAction }` | The receiver's screen, remote or keyboard. A press for a replaced cast is dropped. Transport presses follow the sender rules except for buffered seeks (below). The screen can also close the cast, change speed or tracks, adjust volume or mute, and set a sleep timer. |
| Screen replay | `Handle::replay(MediaDescriptor)` | The app submits a remembered cast. The actor applies SetURI and Play together. |
| Player events | `PlayerEvent` (`Loaded`, `LoadFailed`, `Progress`, `DownloadSpeed`, `Seekability`, `BufferedSeekRanges`, `BufferedSeekFinished`, `Ended`, `Closed`, `Info`, `Tracks`) — each tagged with a `Gen` | The player reports playback, measured input throughput, full seekability, retained ranges, buffered-seek completion, media info and tracks. `Closed` means the player went away. `Info` includes the properties used by the loaded view and its quality badge. |
| Output | `PlayerCommand` (`Load{gen,media}`, `Play`, `Pause`, `Stop`, `Close` (after the Stop of a screen Back), `Seek`, `SeekBuffered{id,from,to}`, `SetVolume`, `SetMuted`, `SetRate`, `SelectTrack`) | → the player |

### Sender adapters

`Handle::sender()` gives an adapter one identity per connection. Submit transport commands with
`Sender::command` and read `Sender::status` for the current media, position, duration, rate,
available transport controls and player failure. The network actor orders these requests with
DLNA, player events and local controls. A command reply confirms the actor accepted the command
and queued its effects. The player reports load completion or failure later. SOAP and DIDL-Lite
parsing, GENA notifications, SSDP and UPnP faults stay in the DLNA adapter. Both paths admit only
supported web URLs, keep no sender-supplied request header but a printable `Referer` or `User-Agent`
(`playback::admitted_header`), and drop invalid artwork, poster or subtitle URLs. The volume is the
receiver's, not the cast's, so `Sender::set_volume` and `Sender::volume` need no ownership, like
DLNA's `RenderingControl`.
Inside the core, sender identity is part of `Input::Sender`, so `Session::handle` enforces the
same boundary for every reducer input. `Session::sender_command` is the narrow convenience entry
point sender adapters use for transport commands.

A valid load takes over the single session in actor order. An invalid load leaves the current owner
and playback intact. Play, pause, seek and stop require ownership. Stop retains the current media and
its owner. Player retries can change the load generation while the sender retains ownership. Player
events and local screen presses still use the generation to reject stale events. Local controls
can operate on the current cast, and closing it clears ownership.

DLNA control requests have no stable connection identity, so all DLNA controllers share one
anonymous owner. A DLNA load can take over from an identified sender. A local history replay also
allows anonymous DLNA controls, as it did before. Dropping an identified connection releases
its ownership if it still owns the cast. Playback continues, and the ownerless cast is communal
again: every sender controls it until any load names the next owner. A disconnect from an
earlier owner has no effect on its replacement.

Status is readable regardless of ownership. The shared session derives transport controls from
playback phase and known player seekability. DLNA projects the controls it may invoke into
`GetCurrentTransportActions` and GENA: the same set, or none while an identified sender owns
the cast — UPnP defines them as the actions invocable now, and a non-owner's actions fault.
While a non-live source is loading, it can accept a queued seek until the player reports the
source is unseekable.

#### FCast v2 (`fcast` feature)

`fcast.rs` is a second sender adapter at the same `Handle::sender()` seam. It adds no session input,
player behavior or ownership exception: it only translates FCast frames into `SenderCommand` and
volume changes, and `PlaybackStatus` and the volume into FCast updates. A host binds the listener, chooses the network interfaces and
owns service discovery and the adapter lifetime; the module exposes the standard port `46899` and
service name `_fcast._tcp` as constants. TCP control is unauthenticated, like DLNA, so a host that
enables it must use a trusted LAN.

The adapter speaks the FCast v2 JSON subset: little-endian size, opcode and UTF-8 JSON body, with
the spec's 32,000-byte total frame cap and at most eight connections. It announces version 2 on
connect, answers Ping, drops a connection that stops answering, reports PlaybackUpdate, VolumeUpdate
(once on connect, then on change) and PlaybackError, and closes on an invalid frame size.

Play accepts any URL whose container or suffix names video or audio
(`MediaDescriptor::names_playable_media`) and, as with DLNA, leaves it to the platform's player to
play it or report why not. The shared admission rule still allows only non-loopback HTTP(S) and trims
the URL. Images, JSON playlists, inline `content`, speeds other than 1×, malformed JSON, and negative
or non-finite positions and volumes are rejected with a PlaybackError rather than reaching the player.
So is a Play with any request header `admitted_header` refuses, such as `Cookie` or `Authorization`:
playing without it would only fail later and less clearly. Header values are never logged or quoted
in an error. A nonzero start time becomes the session's ordinary loading seek, then Play. A
sender that accepts the receiver's version-2 announcement can use the connection; v3 playlists,
events and track control and the v4 transport are outside this subset.

For sequential playback, `Seekability` still removes full duration and DLNA
`Seek`. Broadcast-marked live casts also omit full duration and DLNA `Seek`.
For either kind, an adapter may emit `BufferedSeekRanges`, a snapshot of its
confirmed retained regions. A local `SeekBuffered` can move within the same
retained region while playing or paused. The adapter must revalidate the target
against its latest retention state before seeking.

Only one buffered seek is pending at a time. `BufferedSeekFinished` clears it
when its `id` matches and updates the position if the player confirms a position
and the origin and target have remained in the same retained range. An eviction or gap abandons the target
while the adapter finishes the outstanding command. Stop and replacement
abandon the command and its completion. If embedded mpv does not confirm in
time, it reads `time-pos` back before accepting another buffered seek.

MPEG-TS is a container, not a live flag: it can carry a broadcast, a recorded file or a
sequential conversion. DLNA broadcast metadata marks a source live. For other sources,
the player's seekability report determines whether a full timeline is available.

A cast carries its speed (`rate`, 1 on every new cast) and its `tracks`; a `SelectTrack` marks the
choice at once (the player's next `Tracks` confirms it). The screen draws `Renderer::view()`: the
session's view plus the receiver-wide `volume`, `muted` and `sleepEndsAtMs`. The sleep timer is
the one input that needs a clock, so `castable-net`'s actor keeps it: `SetSleepTimer` stores when
it ends, a timer task posts back to the actor, and at the end the current cast is paused (not
stopped: the position stays). A newer timer, or `minutes: null`, replaces it.

**Player keys** (`keys.rs`): one table for every screen. `PlayerKey` names a key (`play-pause`,
`seek-back` 5 s, `step-back` 1 s, `jump-back` 10 s and their `-forward`s, `volume-up`/`-down` ±5,
`mute`, `slower`/`faster` through `SPEEDS`, `back`, `reopen`: Play, only while `Unloaded`, for a
player whose window was closed). For recorded media, reopening restores position, speed, and track
selection after the new player loads, even if it reported default tracks while loading.
`Renderer::key_action` turns a key into a
`ScreenAction` for what is shown now (nothing when it can't apply: a seek on live media, the
slowest speed). The apps' UI builds the same actions itself, from the same numbers, because it shows
them ahead of the view; screens that only send keys use `Handle::key`. The CLI's status screen
does, through `castable-receiver --control stdin` (one key name per line). Closing that input
stops the receiver as Ctrl-C does (goodbye on the network, player closed): the CLI stops it that
way on every platform, since Windows has no Ctrl-C to send.

The transitions are pure functions, `Phase::on_sender(self, cmd) -> (Phase, Result<Vec<PlayerCommand>, PlaybackError>)`
and `Phase::on_player(self, ev) -> (Phase, Vec<PlayerCommand>)`. A refusal returns the phase
unchanged, so there is no hand-written rollback.

#### Companion ingestion (`POST /cast`, ME-204)

`ingest.rs` is a third sender adapter at the same seam, for sharing a video page link to the
receiver without any Castable app on the phone: a power user's own tool (a Termux
`termux-url-opener` script, an a-Shell Shortcut) POSTs to `/cast` on the receiver's existing
HTTP server — no new port, firewall rule or discovery story. The body is either a bare page
link (the URL alone as the body) or extraction JSON the phone produced itself
(`yt-dlp -j` verbatim, recognised by `webpage_url`/`formats`). Both shapes become one
`Msg::Ingest`, and the whole submission is a single actor turn: the bundle joins the
extraction store, then the cast is admitted as `SetUri`+`Play` through the anonymous owner —
communal from the start, exactly what a DLNA cast of the same link would be. Because the turn
is atomic, no racing cast can consume a bundle meant for another and no disconnecting client
can leave a cast admitted but never played; the endpoint's only failure past parsing is a
receiver already gone (503). Otherwise the reply only confirms admission (204); playback and
any enhancement resolve after it, and a refusal is a plain-text reason with no internals.
What the extraction bundle changes is in §4's enhancement section; the endpoint itself never
promises it.

### The four rules

Checked first in TLA+ (`models/cast-session/`), then against the Rust code by an exhaustive test
(`tests/session_model.rs`, input sequences to depth 14 through the enforcing sender boundary).
Each holds by construction:

| Rule | How the design guarantees it |
| --- | --- |
| What senders see matches the screen | The UPnP `TransportState` is *computed* from `Phase`, never stored |
| A replaced cast never stays on screen | One `Cast` at a time; a new cast bumps the `Gen`; events from an old `Gen` are dropped |
| Pressing Play is never lost | Play while loading becomes `AfterLoad::Play` instead of UPnP error 701 |
| "Loading" only while something loads | A stopped or failed load goes to `Unloaded`, which reports Stopped |

The same model and harness cover the sender boundary: ownership follows valid-load takeover,
exact-owner disconnect release and ownerless communal control (`OwnershipMatchesModel`), and only
canonical web media with no sender header but an admitted one can reach the player (`OnlyAdmittedMedia`). The search
uses the anonymous owner plus two identified connections; non-owner commands are checked as
refusals without becoming new search states, which keeps depth 14 practical.

Also by design: a **seek while loading** is stored in `cast.position` and applied as `[Seek, Play]`
once loaded; a **live stream or an unseekable sequential stream** refuses Seek with `SeekModeNotSupported`, shows no duration and restarts from the beginning after a closed player; a **mid-play load failure**
and the **end of a video** both send `Stop`, so whatever was in flight the player ends up still; a
**closed player** moves to `Unloaded`, where Play loads the video again and, for on-demand media,
seeks back to where it was (the cast's `position`, kept through `Unloaded`; a failed load retries
from the start, live media from now); a **screen press** carries
the `gen` of the view it was made on (views carry `gen`), and a stale one is dropped.

These last three were found by the end-to-end model (§11).

### Continuing an unfinished video

The screen keeps stopping points on the device; the session decides what they mean (`resume.rs`).

- **What to keep:** a loaded view carries `stoppingPoint`: `unfinished` from 30 s in, `finished`
  within the last 30 s or twentieth of the video, absent before that and while stopped. The screen
  stores it as told.
- **Recognising the video:** the screen hands the points back (`set_resume_points`; empty while it
  keeps no history). A cast matches on its address, or failing that the title its sender
  gave (never a file name), since addresses expire; the lengths must agree within 2 s.
- **Continuing:** once its length is known, a matching cast seeks to its point and the view carries
  `resumedFromSecs`, so the screen can offer to start over. The length usually comes with loading; one
  that comes later still counts in the first 30 s of playback. A sender's seek or start position, a
  player reopened after it loaded, and unseekable media are left alone; the next seek, Stop, the
  video's end, or finding the media unseekable clears the offer.

## 4. One cast, end to end

```mermaid
sequenceDiagram
  participant Phone
  participant SSDP as ssdp.rs
  participant HTTP as http.rs
  participant Actor as actor.rs
  participant Core as Session (core)
  participant Player as Player (mpv/VLC/web)
  Phone->>SSDP: M-SEARCH (239.255.255.250:1900)
  SSDP-->>Phone: LOCATION http://ip:port/device.xml
  Phone->>HTTP: GET device.xml, service XML
  Phone->>HTTP: SUBSCRIBE AVTransport (GENA)
  Phone->>HTTP: SOAP SetAVTransportURI(url, DIDL-Lite)
  HTTP->>Actor: Action::parse → SenderCommand::SetUri
  Actor->>Core: handle(input)
  Core-->>Actor: Loading + [Load{gen, media}]
  Actor->>Player: PlayerCommand::Load
  Phone->>HTTP: SOAP Play
  Actor->>Core: Play → stored as AfterLoad::Play
  Player-->>Actor: PlayerEvent::Loaded{gen}
  Actor->>Core: Loaded → [Play]
  Actor->>Player: PlayerCommand::Play
  Actor-->>Phone: NOTIFY LastChange (TransportState=PLAYING)
```

**Discovery on every LAN** (`ssdp.rs`): the SSDP socket joins 239.255.255.250 on each running,
non-point-to-point interface with a usable IPv4 address (`lan_networks`), not only the OS's default
one, and sends each alive/byebye out of each network with that network's address in `LOCATION`.
Multicast packets use the UPnP default IPv4 TTL of 2. A VPN or a virtual adapter can be the default
route, which is not necessarily the LAN. The receiver
rescans every 30 s and announces again when a network comes or goes. Memberships are tracked per
interface; an address change leaves and rejoins, and failed joins are retried on later scans.
A search is answered with the address the OS would use to reach that sender, provided the HTTP
listener serves that address. What senders need open: UDP 1900 and the receiver's HTTP port;
`castable help` lists the firewall and network steps for each OS (`packages/cli/src/help.ts`).
`Receiver::discovery` separately watches the current LAN addresses and local SSDP health, including
bind and multicast failures. `Handle::refresh_discovery` rejoins and announces after resume or a
permission change without restarting HTTP or playback. Hosts that must show a local-network
permission primer before touching multicast can start with `Config::ssdp = SsdpMode::Paused(port)`
(keeping discovery in `Checking` without binding UDP) and call `Handle::enable_discovery` once
consented. Listening means the OS accepted an
announcement on a joined interface; it does not prove another device received it or reached HTTP.
`Handle::restart_network(None)` closes HTTP connections and rebinds SSDP, keeping the device and
playback session. It restarts HTTP serving on the existing socket so platform TCP cleanup cannot
change the port or invalidate an existing firewall rule. If the socket was lost, it tries the
previous port and publishes the actual replacement port through the watch. An explicit different
TCP port is bound before either service is stopped, so a conflict leaves the receiver running.
The SSDP port is independent of the advertised HTTP port.
The bind keeps the original address and IPv6 scope; SSDP only advertises address families the
socket actually serves. HTTP port ownership is exclusive, unlike SSDP's shared UDP port.
Start, refresh, restart and shutdown do not run the CLI firewall planner or perform NAT mapping.
DLNA HTTP is unauthenticated; embed on a trusted LAN or use loopback with SSDP disabled.

**The actor** (`actor.rs`) is the only owner of the `Session`. HTTP handlers and the player send it
messages over channels; it applies them in order, so there are no locks and no races on state.

The app can submit a remembered descriptor through `Handle::replay`. The actor applies SetURI
and Play together, so playback starts once loading completes. Replay follows the web-only URL
rule, discards invalid artwork, poster and subtitle URLs, keeps only admitted request headers
and drops sender DIDL-Lite.

**What a sender may ask** (anyone on the network can, unauthenticated):
- `SetAVTransportURI` takes only `http://` and `https://` URLs (any case, trimmed) with a host
  that isn't this computer (`playback::web_url`); anything else is `InvalidArgs`, since the URL goes
  to a player and to `open`: `file://`, app schemes, a leading `-`, and loopback in every spelling a
  resolver accepts (`localhost`, `*.localhost`, `127.1`, `2130706433`, `[::1]`, `0.0.0.0`), so a
  phone can't make the player fetch services that listen only locally. A public name that
  resolves to loopback isn't caught (that would need a lookup). The sender's DIDL-Lite is echoed
  while its URI is current, also when the same media is loaded again.
  The receiver uses the item title, or the program title if the item title is absent or only
  names the series. Sender artwork is optional; its URL follows the same web-only, non-loopback rule.
  `res@duration` becomes the descriptor's declared source duration when it is valid `H:MM:SS[.mmm]`;
  it is display metadata, never proof of a seekable timeline.
- The screen sets only the offered speeds (`keys::SPEEDS`); the SCPD lists them as UPnP writes
  them (`1/2` ... `3`), and `CurrentSpeed` reports them that way.
- A new GENA subscription's CALLBACK must be the subscriber's own address, or it's refused (412):
  NOTIFYs aimed elsewhere would let any host point the receiver at other machines or its own
  localhost services (CallStranger). At most 32 subscriptions, 8 per address, counted by the
  address itself (`192.0.2.20` and `::ffff:192.0.2.20` are one address).
- NOTIFYs go out per subscriber, in order, each from its own small queue: one slow or unreachable
  phone doesn't delay the others, and three failures in a row (or a full queue) drop it. The
  initial event waits 200 ms, so it arrives after the SUBSCRIBE reply that carries its SID. A
  queue's worker lives as long as its subscription: unsubscribing, dropping or expiry ends it.
- Control, SUBSCRIBE, UNSUBSCRIBE and ingestion (`POST /cast`) from a web page are refused (403):
  a request carrying an
  `Origin` header other than a browser extension's (`chrome-extension://`, `moz-extension://`,
  `safari-web-extension://`). Cast apps send none; browsers add one to every POST, cross-site or
  after DNS rebinding, so without this any page a person on the LAN opens could drive the receiver.
- SOAP and DIDL-Lite nest at most 64 levels (`xml::MAX_DEPTH`); deeper is refused like any
  malformed request, since the tree is walked and dropped recursively.
- `web_url` checks the host as a browser reads it (WHATWG, via the `url` crate: `\` as `/`,
  `%XX` and full-width characters decoded) and as FFmpeg splits it (last `@` before the first
  `/`), and refuses control characters (tabs, newlines) and `\` anywhere in the URL. A space
  in the path is fine (servers serve `My Video.mp4` as is); a space in the host fails the WHATWG parse.
- HTTP serves at most 64 connections at once. A client has 10 s to send a request's headers
  (which also closes an idle keep-alive connection) and 10 s more for a control body (else 408).
  Bodies are capped: 256 KiB for control, 4 MiB for ingestion (half the extractor's stdout cap —
  wire input, unlike process output, arrives concurrently); larger never reaches parsing (413).
  SSDP answers M-SEARCH only from private, shared (100.64/10), link-local or loopback addresses,
  at most 32 at a time, so it can't be used as a reflector or flooded into queueing tasks.

**The `Player` seam** (`player.rs`) is how anything plays video:

```rust
trait Player: Send {
    fn apply(&mut self, cmd: PlayerCommand) -> impl Future<Output = ()>;
}
```

`castable_net::start(config)` returns a `Receiver` with a command stream, a `views` watch of
the current view as JSON (what to show; updated only when it changes, so a phone polling its
state costs nothing), and a `Handle` for reporting `PlayerEvent`s back (`player_event`) and for
presses on the receiver's own screen (`screen_command`), and `rename(name)`: a live rename,
no restart. The description serves the new name at once; SSDP says byebye, then alive with a new
`CONFIGID.UPNP.ORG`, so senders list it again; the UDN stays, so it's the same device to them,
and a cast on screen keeps playing. An app such as the mobile receiver needs
nothing else: draw `views` with `@castable/ui`, play `commands`, report events. CI type-checks
`castable-net` for `aarch64-linux-android` and `aarch64-apple-ios`. A desktop app, a phone app or a test fake all implement the same
seam. The dispatch is generic (`run<P: Player>`), not `dyn`.

`RouteAttempts` governs automatic retries at the same command/event seam for a
product with multiple eligible playback routes. Core owns attempt identity and
the retry rule. Products supply the eligible order and explicitly attest that
the particular source can be opened again. A media type, HTTP URL or on-demand
hint alone does not prove replayability. Only an adapter-confirmed unsupported format
can retry automatically. A generic display error is insufficient. A retry is eligible, and only before the provider reports that
playback actually started. A provider can report ready and wait for Play
without crossing that boundary.

The product adapter associates provider events with an attempt, drops stale
events before forwarding them to the session, and cleans up the previous
provider before applying the next Load. The adapter submits the one-shot
authorization via `Handle::retry_route`, which re-enters loading and emits
Stop then Load on the existing command stream. The receiver serializes the
permit with sender and screen commands and refuses it after Stop, Close or
replacement, and retains any prior seek denial until the replacement provider
confirms seekability. Failed or cancelled attempts
hand back the route to clean up. Cancellation, a replacement cast and a route change
invalidate the previous token. Provider names, eligibility and device
compatibility stay with the product. Existing single-provider dispatch retains
its behavior.

An embedded mpv session takes a host-provided event sink. The host can
associate those `PlayerEvent`s with the same attempt as its other backends
before forwarding them to `Handle::player_event`. The external mpv runner
still reports directly to the receiver.


### The loopback stream proxy (ME-117)

A WebView player can only seek streams it may read cross-origin, and sender media servers
usually send no CORS headers. With `Config::stream_proxy` set to `HlsAndMpegTs` (WebView hosts
opt in; native players leave it `Disabled`; on Android/iOS the module stubs out and loads pass
through), the actor rewrites each load the session produces for a labelled
HLS or MPEG-TS web URL to a loopback URL, and `proxy.rs` in `castable-net` serves those
bytes with CORS headers: byte-for-byte forwarding for media (ranges pass through, nothing
is buffered whole or stored), and playlist rewriting for HLS, where segment, variant,
key, map, low-latency part and subtitle URIs become proxy paths. On desktop the listener now
binds regardless of that mode (ME-202): the mode governs which sender loads are rewritten,
while receiver-generated playback (`Handle::activate_generated`) must be served for every
player kind, native ones included. An idle listener serves nothing — every path 404s until a
cast or a generated registration activates a token — and mobile keeps the stub (no listener,
no TLS client, loads pass through). HLS `EXT-X-DEFINE`
variables are resolved per playlist load, including valid `QUERYPARAM` and multivariant
`IMPORT` forms, then re-emitted as concrete `NAME`/`VALUE` definitions the player can parse;
they do not persist across playlist reloads. The session itself is unchanged: the same
generation, the same commands; only the URL in a `Load` differs, plus the MIME type and title the
URL implied, so a proxied load also keeps
signed sender URLs out of player-side logs and diagnostics.

While the mode isn't `Disabled`, a load with sender headers that names video or audio also goes
through the proxy, even in a format the mode leaves alone, because these players can't send them (AVFoundation refuses such a load outright). The proxy
sends them, so the rewritten `Load` carries none. DASH is the exception: the proxy doesn't rewrite its
manifests, so their relative links would break; it goes to the player as it came, headers included.

Security review (recorded with ME-117):

- Only URLs the actor registers from session-produced loads are fetchable: the cast URL,
  plus URLs referenced by a playlist served from it. An enhancement passthrough registers
  its upstream as an ordinary proxy session (`activate_upstream`, ME-236), with the
  extractor's allowlisted headers as the session's default set. Since ME-202 the actor also registers,
  directly and in-process only, the byte sources of a playlist the receiver generated
  itself (`Handle::activate_generated` — no sender, DLNA or screen route reaches it, and a
  load carrying the proxy's own live URL passes through `apply` untouched, since the
  ineligible-load revoke would otherwise kill the registration it needs). `Handle::activate_generated_playlists`
  adds generated sub-playlists (ME-203 split video+audio): their URLs are served locally as
  `GeneratedEntry` documents and never fetched, and generated documents are rewritten with
  `same_host = false` so a relative reference joins to nothing fetchable rather than the
  proxy's loopback base. A request names a per-cast token and an index, never a URL, so the
  proxy is not an arbitrary fetcher.
- Playlist-referenced URLs and redirect hops must pass `web_url` (http/https, host not
  this computer in any spelling) or stay on the referencing host, so a public playlist
  cannot make the receiver fetch its own loopback services. The upstream HTTP client uses
  a validating DNS resolver: loopback and unspecified answers, canonicalized so IPv4-mapped
  loopback counts as loopback, are filtered from the very address list reqwest connects to.
  Validation and connection therefore use the same DNS answer, with no lookup/connect rebind
  gap. LAN and public addresses pass.
- The listener binds 127.0.0.1 only, peers must be loopback, and the token is an
  unguessable per-cast value revoked on replacement (a new cast or a generated
  registration), on a load the proxy does not serve, and on Close. Stop keeps it, because
  loaded media stays playable after Stop.
- Bounds: 64 client connections, 16 concurrent upstream fetches, 10 s connect, 15 s to
  upstream headers, 30 s between streamed chunks, 5 redirects, playlists buffered to at
  most 2 MiB, and a least-recently-used registry bounded to 16384 referenced URLs and
  8 MiB of URL bytes per cast. Indices are never reused for another URL; eviction makes an
  old path 404 rather than exhausting later live-playlist reloads. Media streams chunk by
  chunk, and upstream body errors or idle timeouts propagate as downstream body errors rather
  than looking like a clean end of stream.
- The page's Origin, Cookie and Authorization never go upstream, upstream Set-Cookie
  never comes back, and for a sender cast the only descriptor headers forwarded are
  Referer and User-Agent. An enhancement session's defaults are the merged set described
  in the bullet below: the extractor's allowlisted headers — an extractor-reported Origin
  among them — plus the descriptor's Referer/User-Agent filling any name the extractor
  did not report. When the sender does not override User-Agent, the WebView's own playback
  User-Agent is forwarded instead of a Castable-specific one. URLs are never logged. CORS
  echoes the request Origin only alongside a valid token, and exposes the range and length
  headers MSE players need.
- Receiver-generated sources (ME-202) carry their own registered headers per registry
  entry, because extractor metadata is per-format. The injection boundary is an allowlist
  applied at registration — registration input descends from extractor output — keeping
  only Referer, User-Agent, Origin, Accept and Accept-Language with values a header line
  can carry, first occurrence winning. Everything else (Cookie, Authorization, Host,
  hop-by-hop names) never enters a session, and the player's own headers never join the
  registered set: the same upstream request carries the registered headers, the range
  family a seek needs, and at most a player User-Agent fallback. A ranged upstream
  request asks for identity content coding, since transparent decompression would
  invalidate the range positions while playlist responses may still arrive
  gzip-compressed. A generated source must
  pass the same `web_url` cast rule as a cast URL or the whole registration is rejected
  with the live session untouched, and the registry bounds are checked up front so
  registration cannot evict its own sources. The enhancement pipeline (ME-203) uses these
  primitives only at the actor's commit point, after the answer has been proved current;
  ME-202 provides the registration and serving primitives.

Unlabelled URLs (no `.ts`, `.m2ts`, `.mts` or `.m3u8` suffix and no MPEG-TS/HLS MIME hint)
are not proxied: core cannot label them without spending a one-shot sender URL on a probe,
so they keep today's direct path. MIME parameters do not change those labels, and the DLNA
MPEG-TS MIME type is the same MPEG-TS label. `MpegTsOnly` serves the same MPEG-TS loads while
leaving HLS direct, for a host whose native player owns HLS but whose WebView handles
standalone TS.

### Byte-range playlist generation (ME-201)

`byterange` in `castable-net` is a small pure building block.
Some streaming sources serve one long fragmented-MP4 file per stream, indexed by the file's
own `sidx` box — the byte length and duration of every fragment, in the file head.
`parse_stream_index` reads that layout out of a fetched head (bytes in, structure out; no
network), and `media_playlist` / `multivariant_playlist` emit complete HLS version-7
playlists that reference the source bytes directly: `EXT-X-MAP` for the initialization
section, one `EXT-X-BYTERANGE` entry per fragment, always `EXT-X-ENDLIST` — a playlist that
grows while playing is treated as live, and a live join rejects seeks. Nothing is remuxed
or copied. The consumer is enhanced-quality playback through user-installed extractors
(ME-203, below, and research: castable-universal `docs/research/2026-12-high-res-casting-report.md`),
where the playlists are served through the loopback proxy; the module itself is generic
MP4-box arithmetic and knows nothing about where media came from.

### Enhanced page-link playback (ME-203)

The legal boundary is the design boundary: the receiver never ships, installs or updates
extraction logic, and `enhance.rs` contains no site-specific code. A host may inject an
`Extractor` (`EnhanceConfig { extractor, capabilities, timeout }` on `Config::enhance`;
default `None` makes the feature invisible). The desktop implementation `ProcessExtractor`
runs a user-installed program (in practice yt-dlp, either a bare name the OS finds on
`PATH` or a host-configured path) with `-j --no-playlist --no-warnings -- <url>`,
no shell, one argv entry for the page URL, an 8 MiB stdout cap and `kill_on_drop`; the
configured timeout covers the whole extract/index pipeline, so a stalled CDN cannot hold
the original load hostage either. Cookies and login state reach the extractor only as
user-supplied arguments; this module never reads or writes them. A missing binary is
just a failed run. Mobile ignores `enhance`
(no process seam or TLS client) and `run` returns `ExtractorUnavailable`.

Only an explicitly given page link is a candidate: `is_page_link` requires a non-live video
whose descriptor has no known format/MIME and is not already proxy-owned. Sender direct-file
loads are never rewritten (the identity constraint), and a load needs `enhance`, the proxy
and an extractor that could answer for it (`Extractor::could_extract`, conservative — the
process extractor cannot know without running and always says yes) to enter the gate.

The pipeline is one direction shared by every input venue (the local extractor, or a
phone-supplied extraction bundle — ME-204 below): extractor JSON (`Extraction::parse`) →
capability selection (`candidates`, best-first — `select` is its first entry — over
direct http(s) format URLs passing the cast host rule,
with an enabled video codec family and height inside `PlayerCapabilities`
(an unknown height qualifies only when the host sets no limit); highest `(height,
bandwidth)`, H.264 winning ties. Each format carries a `StreamDelivery`: a direct file, or an
HLS manifest kept when its protocol says `m3u8` or the canonical extension rule names `.m3u8`
(path or query end, the same rule `MediaDescriptor::format` applies) — DASH
manifests are still dropped at parse, there is no player path for them, and a
non-http(s) protocol is dropped even when its URL ends `.m3u8`. A `manifest_url`
that fails the cast host rule is discarded at parse so the variant's own URL
plays instead. File candidates
must also name an MP4-family container (`mp4`, `m4v`, `mov`, `m4a` — `m4a` is the
audio-only MP4 extractors report for AAC tracks). Combined audio must be AAC, and a
video-only candidate may pair with the best AAC-only audio as a split stream; a higher
quality candidate that cannot make a playable shape never sinks a lower playable one.
`candidates` orders every playable shape — when both file shapes exist the preferred
one leads and the other follows as its fallback, and the best HLS manifest under the
same codec, height and audio limits comes last; a manifest has no separate audio leg
to pair with, so its own audio must be AAC, or absent only when the format names a
`manifest_url` master whose renditions carry audio (a lone video-only variant would
play silent). `run` prepares them in turn, so a shape whose head cannot be fetched or
indexed never sinks a lower playable one) →
canonicalize the selected format URLs with the same `reqwest::Url` spelling the proxy
registry keys (so generated playlist URIs are encoded and synthetic-document collision
checks compare the keys registration will really use) → prepare the answer (`prepare`
builds the `Enhanced` union directly): a `Combined` or `Split` file fetches its stream head
through the
proxy's loopback-shielded client with the same merged header set the committed session
will send — allowlisted extractor headers, then the descriptor's Referer/User-Agent
filling any gap — and `Range: bytes=0-{len-1}`, asking for identity content
coding because byte offsets belong to the encoded representation; only a `206
Partial Content` answer can back generated fragment offsets, a `200` answer marks
the upstream range-ignoring, following at most five redirects by hand with the same
per-hop host rule the proxy applies
(64 KiB doubling to 4 MiB on truncation) → parse the `sidx` index → emit `byterange::media_playlist` (combined) or a
`byterange::multivariant_playlist` naming two receiver-generated sub-playlists at
`https://generated.invalid/video.m3u8` / `audio.m3u8`. An `Hls` selection instead fetches
playlist heads — the variant's own URL first, since the capability checks validated it
and a master would offer the player variants above them, then the `manifest_url` an
extractor names as fallback — each reachable and `#EXTM3U` first with a byte-order
mark tolerated, and passes the answering upstream playlist URL through like a
directly-cast `.m3u8`. A `Combined` file's head is
then classified by what it really serves: only a ranged `206` answer with a parsed
`sidx` generates playlists — a `200` answer means a range-ignoring upstream whose
nonzero fragment offsets could never be fetched, so it is never indexed, and a walk
that reaches `mdat`/`moof` before any top-level `sidx` is equally definitive: media
data already started, so the prefix loop stops after one fetch rather than doubling to
the cap. Whatever bytes
arrive are sniffed before a passthrough commits: `#EXTM3U` plays as HLS, an MP4-family
box header plays as the file itself with the container MIME its extension names, and
anything else (an error page, say) fails rather than committing a wrong MIME. A stream
that cannot be fetched at all still fails; a `Split` with either leg unindexed fails
only its own shape — half a playlist is not playable — and the run falls through to
the next candidate. The pipeline stops there: it is
concurrent with the session and must not commit side effects. Only the actor, after
accepting the answer as still current, commits it: a `Generated` answer registers through
`activate_generated_playlists` and loads the returned loopback URL with the HLS MIME; a
`Passthrough` answer registers through `activate_upstream` — the same upstream session a
direct cast gets, plus the extractor's headers as the session's default set filtered
through the injection allowlist (the descriptor's Referer/User-Agent fill any name the
extractor did not report) — and loads it with the file's or manifest's MIME.

**The actor's load gate.** The session is not changed: it enters `Loading` and produces
`Load { gen, media }` exactly as before. Only in `actor.rs::dispatch` does a candidate page
link get withheld:

```mermaid
sequenceDiagram
  participant Phone
  participant Actor as actor.rs
  participant Core as Session (core)
  participant Player
  participant Pipeline as enhance::run
  Phone->>Actor: SetAVTransportURI(page link)
  Actor->>Core: handle(SetUri)
  Core-->>Actor: Loading + Load{gen, media}
  Actor->>Actor: gate: page link, enhance set, proxy present?
  alt candidate, withheld
    Actor->>Player: Stop (silence replaced media)
    Actor->>Actor: revoke the replaced proxy session
    Actor->>Pipeline: spawn extract → select → prepare (no registration)
    Pipeline-->>Actor: Msg::Enhanced{id, gen, result}
    alt Ok
      Actor->>Actor: register the answer — generated playlist or upstream passthrough — still inside the accepted turn
      Actor->>Player: Load loopback URL (playlist or file MIME, extractor title or the original display title if empty)
    else any error
      Actor->>Player: Load original descriptor, untouched
    end
  else direct file, no proxy, or no enhance config
    Actor->>Player: Load as produced by the session
  end
```

Every failure — unavailable/failed/timed-out extractor, unparsable JSON, no supported
format, every candidate shape failing its head check (a split leg without an index, a
passthrough manifest that does not answer `#EXTM3U`), registration rejection, or proxy
unavailable — forwards the sender's original load unchanged and never re-enters the gate
(the resolved dispatch passes `enhance = false`). Reset is total: only one load is ever
pending, and a newer load, `Stop`, `Close` or receiver shutdown aborts its
extraction/indexing task; the monotonically increasing attempt id also makes an answer
already in flight unrecognisable and dropped. A successful in-process generated
activation is a replacement commit too and retires a pending enhancement, while a
rejected activation leaves it untouched. Because the unregistered generated documents
are only data until that check, a stale answer cannot replace the proxy session a newer cast owns. On success the
generated URL is already proxy-owned, so `apply` passes it through without revoking the
registration it needs. There is no session state or transition change; the statechart and
`models/system` traces stay as they were, with the gate living entirely on the actor's
command output boundary.

**The two extraction venues (ME-204).** Enhancement has two inputs with different orderings,
and the gate treats them differently rather than hiding one behind the other. The first is the
ingestion endpoint's extraction store (`ingest::Extractions`): a small consume-once map keyed
by page link (8 entries, 10 minutes — the share and its cast arrive together, and the bound
only has to outlive queueing and the gate). It is deliberately not an `Extractor`: the gate
*claims* it inside the actor turn that gates the load, so a hit belongs to that load whatever
happens next — no second cast's extraction task can race for it, and the insertion itself
happened in the same turn that admitted the bundle's cast, so no already-queued cast of the
same page can see it either. The second is the host's extractor, asked only after the store
misses, exactly as ME-203 left it. A phone that POSTs extraction JSON therefore enhances even
a receiver with no extractor of its own — selection, indexing, registration and the proxy
invariants are the receiver's either way, unchanged. A hit is consumed once: a later cast of
the same page deserves the extraction that arrived with it, not a stale one, and a cast whose
enhancement is then cancelled or fails has spent it, so without a fresh bundle the next share
falls to the local program or plays as before. The store key is the cast's admitted URL by
construction — both are the sender's spelling, trimmed, which is all `web_url`
canonicalization ever changes.

Because the store knows exactly which links it holds, claiming is what keeps absence silent: a
bare share with nothing on offer — no bundle, no local extractor — never enters the gate at
all (no Stop-first, no extraction attempt), and the original load plays exactly as it did
before the gate existed. The store is the receiver's own on desktop, composed regardless of
the host's `enhance`: a host that configures nothing still enhances phone-extracted shares,
with the conservative default `PlayerCapabilities` (H.264, AAC, 1080p) and the default budget,
because the ingestion endpoint is not the host's feature to switch — it is part of the
receiver, like DLNA control itself. The ingestion handler logs the peer, the agent and the
shape, never the link; once admitted, the cast logs exactly what every cast logs. Extraction
headers reach upstream only through the proxy's injection allowlist, phone-supplied or not.

## 5. Players

Desktop players are **data, not code**. `crates/castable-players/players.toml` lists each one:

```toml
[players.mpv]
description = "plays almost anything and sends the stream's headers, so the most casts work"
recommended = ["linux", "windows"]   # listed first in the setup wizard there (true: everywhere)
install = { macos = "brew install mpv", linux = "sudo apt install mpv", windows = "winget install shinchiro.mpv" }   # shown when missing
install_note = { windows = "a third-party repackage of mpv's builds (not from mpv.io); ..." }   # shown beside it
program = ["mpv", "C:\\Program Files\\mpv\\mpv.exe"]   # first one found is used
args = ["--pause", "--force-window=immediate", "--keep-open=no", "--input-ipc-server={ipc}",
        "--force-media-title={title}", "--http-header-fields-append={header}", "--ytdl={mpv_ytdl}", "--", "{url}"]
control = "mpv-ipc"   # mpv-ipc | vlc-http | launch
```

| `control` | What works | How |
| --- | --- | --- |
| `mpv-ipc` | Full control and real events | JSON IPC over a Unix socket, or a named pipe on Windows |
| `vlc-http` | Full control and real events | VLC's web interface, polled every 500 ms |
| `launch` | Start and stop | Spawn the program; `Loaded` is assumed; Stop closes it and reports `Closed` |

The CLI uses `External::new` to deliver backend `PlayerEvent`s straight to the
receiver `Handle`. A desktop app can use `External::with_event_sink` with the
same `Player` commands to stage an explicit handoff. Its callback receives events
from both the control session and the process watcher, potentially concurrently.
The app can wait for the controlled backend's `Loaded`, keep candidate failures
separate from the active cast, and gate forwarding on the attempt it committed.
The callback path keeps child output out of debug traces and forwards typed
load errors without child output or other error detail.
Launch-only `Loaded` means the process started. Use a controlled backend to
verify media readiness for a handoff.

The built-in mpv command opens recognized HLS URLs directly using `{mpv_ytdl}`
to disable the extractor for that cast. External mpv reports one failure per cast
across IPC and process exit. Its exit code 2 and generic IPC load errors map to
`media_load_failed` (E499) when the output gives no more specific cause.

**Media info.** mpv/IINA observe `video-params`, `video-format`, `container-fps`, `audio-params`,
`audio-codec-name`, bitrates, `file-format`, `hwdec-current` and `hls-bitrate`; VLC reads its
status's stream list. Each reports `PlayerEvent::Info` once a burst of changes settles and only
when something notable changed (`MediaInfo::differs_notably`: any field, or a bitrate moving more
than 25%), so a wobbling bitrate doesn't flood the log.

mpv reports the cache's input speed separately from those media bitrates. The loaded view
shows its latest sample (bits per second) only while playing or paused. The view's format
uses the player's container when available, or the MIME type or URL hint otherwise.

Placeholders: `{url} {title} {referer} {user_agent} {header} {headers} {ipc} {port} {password} {mpv_ytdl}`.
`{header}` repeats its argument (or group) once per header, so a comma in a value can't split it;
headers with a line break are left out (`castable_players::header_is_safe`, for arguments and IPC
alike). mpv's IPC socket sits in a private (0700) folder made per run under `$XDG_RUNTIME_DIR`, or
the temp folder if that fails; if neither works the cast fails (`io`) rather than use a shared
folder. A new cast, a stop or the receiver stopping closes an mpv-ipc player by killing its process
and then sending `quit` on the socket: IINA's window belongs to the IINA app, not to the `iina-cli`
process, so only the `quit` closes it. For the same reason an mpv-ipc player's **close is read from
its socket, not its process** (`OnExit::Socket`): `iina-cli` hands the video to IINA and exits at
once, and reading that exit as "closed" left the status STOPPED while IINA played. The socket
closing, or mpv reporting `end-file` with reason `stop` or `quit` (you closed IINA's window, which
keeps its mpv core and socket, or pressed q), is the close; a failed process exit still fails the
load. An external mpv can load the URL from its command line before the socket is connected, and
it replays no `file-loaded`; the first `time-pos` value then counts as the load. The socket is removed when the player closes, and the folder when the receiver stops. An argument
whose placeholder has no value is left out; a group such as `["-window_title", "{title}"]` is dropped whole. Specs are validated on load
(unknown placeholder, missing `{url}`, a control that needs `{ipc}` or `{port}`), and errors name
the player. Users extend or override the list in their own `players.toml` in the config folder.

To add a player: add an entry, run `castable-receiver --players` to check it, open a PR. A player
with a new control protocol is the only case that needs Rust: a new `Control` variant and a module
like `mpv.rs`.

## 6. Configuration and the CLI

**One behaviour in every app** (`castable_net::profile`), so the desktop app, the phone apps and
the CLI act alike for the people using them:

| Fact | Rule |
| --- | --- |
| Identity | One id per install, saved as `device-id` in the app's folder (the CLI's config folder). Never derived from the name, so a rename is the same device to phones. A first run seeds it with the old name-derived id, so existing receivers keep theirs |
| Default name | `Castable (<computer name>)` (macOS Computer Name, else host name): unique on a network with several receivers |
| Names | `device::friendly_name`: spaces collapsed, ends trimmed, 1–64 characters (`NameError::Empty`, `TooLong`) |
| Renaming | Live (`Handle::rename`), saved by the app: the desktop app beside its id, the CLI in `config.toml` |
| Overrides | `--name` / `CASTABLE_NAME` apply to one run and are not saved |
| Port | `PREFERRED_PORT` (49494), so the address people type stays the same; a free one when it's taken. `port = 0` always picks a free one. The wizard offers 49494 first; a saved custom port opens typed in |

| What | Where |
| --- | --- |
| Settings (`name`, `player`, `port`, `log`) | `config.toml` in the config folder; flags override |
| Install id | `device-id` in the config folder |
| User players | `players.toml` in the config folder |
| Players Castable installed | `installed-players.json` in the config folder (name, the install command, when): the CLI's ledger, so it only ever removes what it installed |
| Linux firewall rules | `firewall-rules/` in the config folder records the backend, zone, ports, and source ranges for cleanup even after the network, firewall or port changes |
| Config folder | `%APPDATA%\castable` on Windows, else `$XDG_CONFIG_HOME/castable` or `~/.config/castable` |
| Overrides | `$CASTABLE_CONFIG`, `$CASTABLE_PLAYERS` |

The receiver binary is the **single source of OS facts**: the CLI asks it for the player list
(`--players --json`), the settings path (`--print-config-path`), every path Castable keeps (`--print-paths`, for uninstall) and the default name
(`--print-default-name`) instead of re-implementing them in TypeScript.

`packages/cli` runs two ways. Released, it is `castable`, one executable compiled with bun
(`build-bin.ts`, which sets `CASTABLE_STANDALONE`), shipped beside `castable-receiver`: it finds the
receiver next to itself (or via `$CASTABLE_RECEIVER` / `PATH`) and never builds it. From a clone,
`pnpm castable` runs the TypeScript source through tsx and finds (or builds with cargo) the receiver
in `target/`. A build there that is older than its Rust source (`crates/`, `Cargo.toml`,
`Cargo.lock`), as after a `git pull`, is rebuilt first (`staleBuild`): the screens show it in
Prepare, and terminal commands run cargo before they start. Otherwise an old receiver would refuse
flags the CLI asks for (`--print-default-name`, `--print-paths`). A release, `$CASTABLE_RECEIVER`
and the `PATH` are never rebuilt. `scripts/build-release.sh` packs both into `dist/`. `release.yml` runs it per platform
and publishes a GitHub release, on a `v*` tag or when `bump.yml` calls it: Actions → Bump version
(patch, minor or major) bumps every version with `scripts/bump-version.mjs`, commits, tags, then
releases.

`castable help` (also `--help`, `-h`) prints the commands and what to check when phones can't find
the computer, for this OS (`help.ts`, pure text from the OS, the receiver's path and the saved
port, so the firewall commands name the real program and port). On Windows it first asks PowerShell
for the network profiles and castable-receiver's firewall rules and warns about a Public network or
an enabled Block rule. The README's "Phones can't find it" says the same for every OS.

**The command interface** (`packages/cli/src/commands/`): `meta.ts` is the table of every command
(name, args, summary, its `-D` reverse, its live-status key and how the status reaches it:
`screen`, `panel` or `terminal`). The usage line, `castable help`, the dispatcher and the status
keys are all derived from it, so they can't disagree. `index.ts` maps each name to its runner, one
module each, and every runner returns an exit code instead of exiting, so the status can run one
and come back. Flags are parsed once (`parseFlags`: `-D`/`--delete`, `--yes`). The
runners are thin: they gather facts, call a pure planner, show the plan, ask, and run it.

| Command | Primitive (pure) | Reverse | Built from |
| --- | --- | --- | --- |
| `firewall` | `firewallPlan` (`firewall.ts`) | `-D`: `undoFirewallPlan` | |
| `players [install NAME \| use NAME]` | `installPlan`, `playersText` (`players.ts`), `patchToml` | `-D [NAME]`: `removeCommand` over the ledger | |
| `reset` | `resetPlan` (`cleanup.ts`) | | `players -D` (`removeInstalled`) + deletes |
| `uninstall` | `uninstallPlan` (`cleanup.ts`) | | `firewall -D` + `reset` + the programs |
| `setup` | the wizard (`wizard.ts`) | | `sys.installPlayer` + `recordInstalled` + `updateSettings`, as `players install`/`use` |

- **firewall**: on Windows one elevated PowerShell (a UAC prompt via `Start-Process -Verb RunAs`,
  the script passed as `-EncodedCommand`) replaces only Castable's named rules for this
  executable's SSDP and configured TCP port, limited to `LocalSubnet` on Private networks. It
  does not change profiles or override existing policy. Its rule IDs are per executable path, so
  two copies keep independent rules. macOS uses `sudo socketfilterfw --add/--unblockapp`; Linux
  adds an IPv4 source rule per LAN subnet (`ufw allow from …` or firewalld rich rules in the
  default zone). It uses the receiver's existing LAN interface scan (`--print-lan-subnets`); when
  no subnet is found, it falls back to `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`,
  `169.254.0.0/16` and `100.64.0.0/10`. The command shows the source ranges even when the rules
  are already present. These rules do not override other firewall policy; use a trusted LAN.
  Linux migrates rules only in the selected backend and zone, and reports recorded unrestricted
  rules left elsewhere. Unrecorded firewalld SSDP services require separate `-D --legacy`
  confirmation. Existing scoped rules survive fallback when LAN discovery finds no subnet.
  Before removing old rules, the CLI rechecks that all replacements exist.
  firewalld is changed directly in the saved and running stores, never by reloading (which
  would drop runtime-only rules). A rule is owned only after a successful add, and per store,
  so an equivalent scoped rule that already existed in one store is not claimed. The ledger
  reads unversioned bare-rule keys and `v2-` keys that also identify a source CIDR. Old firewalld
  keys without a store cover both. Cleanup uses the recorded backend, zone, ports, source
  ranges and stores, and retains records after failure. Reset preserves the ledger and a linked
  config folder that holds it. Uninstall stops before deleting files if firewall cleanup fails.
  Windows and macOS cleanup does not alter network privacy permissions.
  `firewall -D` and uninstall offer, separately and default No, still-matching interrupted
  Linux adds (a `.pending` receipt) or Windows rules for a program path that no longer exists.
  `firewall -D --legacy` can also preview and remove unrecorded wide-open rules matching the
  current Linux ports and default zone, or older Windows rules for this exact executable.
  Before downgrading to a CLI that predates scoped rules, run `castable firewall -D` with the
  newer CLI: the older CLI does not recognize `v2-` records.
  Uninstall never assumes legacy ownership.
- **players**: `install` runs the player's `install` from players.toml only when it is brew or
  winget and that manager is here (never sudo, never a shell: `sys.runPackage`), records it in the
  ledger, then switches to it; anything else is shown as what to run by hand. `use` sets `player`
  with `patchToml`, which changes only the keys given and keeps every other line (comments, `font`,
  tables). `-D` removes only ledger entries, with the matching command (`brew uninstall [--cask]`,
  `winget uninstall --id … --exact`), forgets them, and switches a player in use to the best one left
  (`fallbackPlayer`).
- **reset** plans from `castable-receiver --print-paths` (the config folder, settings and players
  files, log folder and the temp folders mpv's sockets go in): the ledger's players first (it lives
  in the folder deleted next), then the config folder (only when it is named `castable`), settings or
  players files set outside it, and this user's `castable-<12 hex>` socket folders. A recorded
  player that's no longer installed (removed by hand) is forgotten, not run (`removalStep`), so a
  stale entry can't fail every later run. A player whose removal failed is written back to a fresh
  ledger, so `players -D` can retry; uninstall doesn't (castable is going), it names the command to
  run by hand instead, so no folder is left behind.
- **uninstall** adds the firewall undo before, and after: the released programs, the release
  folder's README and LICENSE, and the folder once empty. Programs retry with sudo when their folder
  isn't writable; nothing else does. Windows can't delete a running `.exe`, so a detached `cmd`
  deletes them after `castable` exits. From a clone it deletes no programs.

Each shows its plan, with its notes, and asks (`--yes` skips; no terminal means no). A receiver too
old for `--print-paths` stops reset and uninstall with a message, removing nothing.

It has two screens, each a pure reducer with an Ink view:

- **Setup wizard** (`wizard.ts`): `Step = name | player | install | port | review | done`. Arrow
  keys, Enter and Esc. On the player step, `i` runs the player's `install` command when it is a
  brew or winget one and that package manager is on the PATH (no password prompt; a `sudo` command,
  or a missing package manager, is shown as what to do instead). `Setup.tsx` runs it without a
  shell, streams its output into the reducer, and asks the receiver for players again when it
  exits (on exit, not on its pipes closing). Esc stops it; the screen shows elapsed time, a note
  after a minute without output, and a warning when it builds from source. A failed install keeps
  the installer's last lines, says how it ended and the likely cause (`installFailure`: cancelled,
  network, permissions, disk, another install running, unknown package), and `i` tries again. A
  successful install is recorded in the ledger, as `players install` does. Saving patches
  `config.toml` (`updateSettings`), keeping keys the wizard doesn't ask about (`font`).
- **Live status** (`status.ts`): runs the receiver with `--log json` and folds each log line
  (`ready`, `transport`, `control`, `sender control`, `screen press`, `key does nothing now`,
  `player command`, `player event`, `control refused`, `sender control refused`, `screen press refused`)
  into a status view. Recent lines say
  where an action came from and what changed: `phone: pause`, `you: volume`, then what the player
  was told with its value (`→ volume 55`, `→ muted`, `→ speed 1.25×`, `→ subtitles off`;
  `commandText`), and a key that did nothing says why (`you: faster: nothing is playing`).
  Keys: `q` stop, `o` reopen a closed player (`reopen` on `--control stdin`; the panel shows
  "player closed · press o" while `playerClosed`, until the transport leaves `STOPPED`), `s` setup
  (the receiver stops first, so the port is free; Esc on the wizard's first step comes back), and
  every command with a `key` in `meta.ts`, reached as its `from` says: `p` players (then `s` opens
  setup) and `h` help are panels over the status while the receiver keeps running (Esc closes them);
  `f` firewall, `x` reset and `u` uninstall stop the receiver and close the screens, and
  `commands/screens.tsx` runs the command in the plain terminal, since sudo and the yes/no question
  need it (a `back` command, firewall, returns to the status after Enter); `l` open the log file (its path comes in the `ready` line), `r` write a report
  next to it and open it, `n` rename (type, Enter saves, Esc cancels; sent as `rename NAME` on
  `--control stdin`); keys and the hint line come from one table. Until something plays, a dim
  line says what to check if phones don't see it (`notFoundHint`) and points at `castable help`. The "now playing" panel
  shows the title, source (host, format, live), sender (app, IP), quality (`media info` summary),
  hardware decoder and position; recent lines are timestamped. Components follow the codebase's
  React pattern: one per file, `function` + `export default memo(...)`.

## 7. Logging

Logs go through `tracing` with structured fields, never formatted strings, so the same events are
readable (`--log pretty`) and machine-readable (`--log json`, which the CLI consumes). Fields are
recorded only when the level is enabled, so logging costs nothing when off. Filter with `RUST_LOG`,
for example `RUST_LOG=castable_net=debug`.

| Message | Fields |
| --- | --- |
| `ready` | `name`, `player`, `control` (`full`, `launch`, or `none`: no player, log only, as `--players --json`), `url` |
| `renamed` / `rename refused` | `name` / `reason` (`Empty`, `TooLong`) and `detail` |
| `control` / `control refused` | `action` (+ `code`, `error`, `category`, `upnp` when refused) |
| `sender control` / `sender control refused` | `command` (+ `code`, `error`, `detail` when refused) |
| `cast from` | `peer` (the phone's IP), `user_agent` (its app) |
| `player command` | `command`, plus `gen`, `url`, `title` (decoded), `host`, `format` (hls, mp4…), `kind`, `mime`, `live`, `headers` on load, `to_s` on seek, `volume`, `muted` on mute, `rate`, `kind` and `id` on track |
| `media info` | `resolution`, `width`, `height`, `video_codec`, `fps`, `video_bps`, `hdr`, `pixel_format`, `audio_codec`, `sample_rate_hz`, `channels`, `audio_bps`, `container`, `bitrate_bps`, `decoder`, and `summary` (`1080p · 1920×1080 · H.264 · 23.98 fps · 5.2 Mb/s \| AAC · 48 kHz · stereo`) |
| `player event` | `event` (`loaded`, `load_failed`, `ended`, `closed`), `gen` (+ `code`, `error`, `category`, `detail`, `summary` on a failed load); at trace, `progress` with `position_s`, `duration_s` |
| `player says` (debug) | `output`: a line the player printed (+ `code`, `error` if it names a known error) |
| `screen press` / `screen press refused` | `command`, `gen` (+ `code`, `error` when refused) |
| `key does nothing now` | `key` (its control-line name), `reason` (`Renderer::key_refusal`: "nothing is playing", "already the fastest speed"…) |
| `transport` | `from`, `to`, `gen` |
| `enhancement task failed` | `gen`, `panic` |
| `enhancement finished` | `gen`, `elapsed_ms`, `ok` (page URLs are never logged) |
| `load enhanced` | `gen` |
| `enhancement fell back to the original load` | `gen`, `reason` |
| `subscribed` / `unsubscribed` | `service`, `sid`, `renew`, `timeout_s` |
| HTTP request (debug) | `peer`, `method`, `path`, `status`, `elapsed_us` |

**Log file and reports.** Besides the terminal (info), every run writes JSON at debug, including
player output, to `logs/receiver.log` in the config folder, keeping the previous run as
`receiver.1.log`. `castable-receiver --report` (`castable report`) builds a Markdown report from
them: version, OS, settings, players, a count of error codes, and the last 300 lines, with URL
queries, passwords, tokens and cookies redacted (`report.rs`).

### 7.1 Errors

One catalog for every error: `CastError { code: ErrorCode, detail }` in `castable-core`
(`errors.rs`). Codes sit in buckets (`ErrorCategory`) whose digit starts the number: 1xx player,
2xx network, 4xx media, 6xx control (UPnP faults map one to one), 7xx config, 8xx system, 9xx
unknown. JSON carries `code`, `id` (`E403`), `category` and `detail`; logs carry the same fields.

- **Players map, the core names.** Each source turns its own signals into a code: Rust players
  through one table of phrases in `castable-players/src/diagnose.rs` (`HTTP error 403` →
  `forbidden`), the web player from `MediaError` codes, the receiver from I/O errors. The player's
  own words become `detail`, in one shape for every player: `<source>[ <native code>]: <reason>`,
  one line of at most 160 characters (an exit note included), hosts instead of links, no password (`diagnose::tidy` for the Rust
  players; the phone apps' native players build theirs the same way). The raw line stays in the
  debug log.
- **Screens translate codes.** A message per category, plus specific ones per code where useful.
  A new code shows its category's message until it gets its own.
- **Adding a code** is one line in the `codes!` table. A test keeps numbers unique and in their
  bucket; `fixtures/errors.ts` fails `pnpm typecheck` if TypeScript's `ErrorCode` falls behind;
  `docs/ERRORS.md` is generated from the table.

## 8. Cross-language types

Rust is the source of truth. TypeScript mirrors live in `packages/protocol/src/index.ts`.
`tests/fixtures.rs` serialises real values (views, commands, events) into `fixtures/*.json` and
`fixtures/*.ts`; `pnpm typecheck` then fails if a mirror has drifted. After changing a shared type:

```sh
UPDATE_FIXTURES=1 cargo test --test fixtures && pnpm typecheck
```

## 8.1 Libraries

Well-known crates over hand-written code where they fit: `url` and `percent-encoding` (URLs,
titles), `quick-xml`, `serde`, `toml`, `thiserror`, `tokio`, `hyper`, `tracing`, `which` (finding
player programs), `shell-words` (player command lines; on Windows put paths in single quotes),
`strip-ansi-escapes` (player output), `reqwest` (VLC's web remote). TypeScript: `lodash-es`.

## 9. Design rules

1. **Discriminated unions everywhere.** State is one enum whose variants carry only valid data
   (`Phase`, `Delivery`, `Action`, `PlayerCommand`, `PlayerEvent`, `Control`, the wizard's `Step`).
   TypeScript mirrors them as tagged unions and matches exhaustively (`never`).
2. **Pure transitions.** Session, wizard and status are reducers. I/O lives only at the edges.
3. **Derive, don't store.** Transport state, available actions and event payloads are computed.
4. **One source per fact.** Services and state variables in `service.rs`; players in
   `players.toml`; OS paths in the receiver binary; wire types in Rust.
5. **Model first.** Behaviour changes to the session start in `models/cast-session/`, and the
   exhaustive test is extended to match.
6. **Small public surface.** Only `device`, `service` and `soap` are public modules of the core;
   everything else is re-exported deliberately from `lib.rs`.

## 10. Testing

| Check | Covers |
| --- | --- |
| `cargo test` | Unit tests, the session model test, loopback end-to-end (`castable-net/tests/e2e.rs`), the enhanced page-link acceptance suite (`castable-net/tests/enhance.rs`), fixtures |
| `cargo test -p castable-net --features fcast` | The optional FCast adapter's framing, validation, shared-player, reconnect and DLNA-handoff cases |
| TLC on `fixed.cfg` / `naive.cfg` | `fixed` must pass, `naive` must fail (proves the model can catch the bugs) |
| TLC on `models/system/*.cfg` | The whole system end to end (phone, core, screen, player, queues): `current-*` must pass, `before-fixes-*` must fail |
| `pnpm typecheck && pnpm test` | Wire types against fixtures, CLI reducers |
| `bun packages/cli/build-bin.ts` | The CLI still compiles to one executable and starts (`--version`) |
| `scripts/fake-sender.sh` | Acts as a phone against a running receiver |
| [`docs/DLNA-SMOKE.md`](DLNA-SMOKE.md) | Repeatable physical-sender smoke: real phone playback and seek, the Universal plan comparison, and the second adapter enabled and disabled |
| CI | All of the above on Linux, macOS and Windows |

## 11. The end-to-end model

[`models/system/`](../models/system/README.md) checks the whole system, not just the session: a
phone and the receiver's screen send commands, the core and the player talk over queues, and the
screen updates late, so any message can be in flight. Two rules:

| Rule | Meaning |
| --- | --- |
| `PlaysWhatCoreSays` | Once every message has arrived, the video plays exactly when the core (and so every phone and the screen) says it plays, and it is the current cast |
| `PressActsOnItsCast` | A press on the receiver's screen acts on the cast you saw when you pressed it |

It found three bugs in the first design, all fixed, each with a regression test:

| # | Bug | Fix |
| --- | --- | --- |
| 1 | A screen press could act on the next video if a phone cast in between | `ScreenCommand { gen, command }`; stale presses are dropped |
| 2 | With an external player, Play after the video ended or the window closed went nowhere | `PlayerEvent::Closed` → `Unloaded`, where Play reloads |
| 3 | With the web player, a Play crossing the end left it playing while everything said Stopped | `Ended` also sends `Stop` |

The current design holds both rules (`current-*.cfg`); the design before the fixes is kept
(`before-fixes-*.cfg`) and must still fail, so CI proves the model can catch them.

## 12. Roadmap and open decisions

- Desktop app (Tauri) wiring `castable-net` to `@castable/player-web` and `@castable/ui`.
- iOS and Android receivers using the same core (iOS needs Apple's multicast entitlement).
- Other cast protocols (Chromecast, AirPlay) and sources (TVBox bridge) at the same seams.
- Open: publish `@castable/protocol` to npm instead of the submodule; sign and notarize the macOS
  builds; an install script or Homebrew tap for the release archives.

## Keeping this current

This file describes the code as it is, not as it was planned. When a PR changes any of these, it
updates the matching section here:

- a crate, package or layer boundary (§2)
- a variant of `Phase`, `PlayerCommand`, `PlayerEvent` or `SenderCommand`, or a session rule (§3);
  re-run `models/system` (§11)
- the `Player` seam or the cast flow (§4)
- the `players.toml` schema or a control protocol (§5)
- config locations, CLI screens, log messages or error codes (§6, §7, §7.1)

The PR template asks about it. If a section is out of date, fixing it is a welcome PR on its own.

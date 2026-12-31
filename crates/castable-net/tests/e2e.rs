//! End-to-end over loopback: a sender's full conversation with the receiver,
//! speaking raw HTTP and UDP like a phone app would.

use castable_net::{Config, DiscoveryStatus, Gen, PlayerCommand, PlayerEvent};
use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

struct HttpResponse {
    status: u16,
    head: String,
    body: String,
}

async fn http(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> HttpResponse {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    req += "\r\n";
    req += body;
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).await.unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    HttpResponse { status, head: head.to_string(), body: body.to_string() }
}

fn soap(action: &str, args: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:{action} xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><InstanceID>0</InstanceID>{args}</u:{action}></s:Body></s:Envelope>"#
    )
}

async fn avt(addr: SocketAddr, action: &str, args: &str) -> HttpResponse {
    let sa = format!("\"urn:schemas-upnp-org:service:AVTransport:1#{action}\"");
    http(addr, "POST", "/ctl/avt", &[("SOAPACTION", &sa), ("Content-Type", "text/xml")], &soap(action, args)).await
}

/// Accepts one NOTIFY on the subscriber's callback and answers 200.
async fn next_event(events: &TcpListener) -> String {
    let (mut s, _) = tokio::time::timeout(Duration::from_secs(3), events.accept()).await.expect("no event").unwrap();
    let mut buf = vec![0u8; 16384];
    let mut raw = String::new();
    while !raw.contains("</e:propertyset>") {
        let n = s.read(&mut buf).await.unwrap();
        assert!(n > 0, "event connection closed early");
        raw.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await.unwrap();
    raw
}

async fn next_command(rx: &mut tokio::sync::mpsc::UnboundedReceiver<PlayerCommand>) -> PlayerCommand {
    tokio::time::timeout(Duration::from_secs(3), rx.recv()).await.expect("no command").unwrap()
}

fn local_config() -> Config {
    Config {
        http: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        ssdp: castable_net::SsdpMode::Disabled,
        ..Config::named("Test receiver")
    }
}

#[tokio::test]
async fn a_phone_casts_plays_and_gets_events() {
    let mut rx = castable_net::start(local_config()).await.unwrap();
    let addr = rx.http_addr;

    // Discovery documents.
    let desc = http(addr, "GET", "/desc.xml", &[], "").await;
    assert_eq!(desc.status, 200);
    assert!(desc.body.contains("<friendlyName>Test receiver</friendlyName>"));
    assert!(http(addr, "GET", "/scpd/avt.xml", &[], "").await.body.contains("<name>SetAVTransportURI</name>"));
    assert_eq!(http(addr, "GET", "/nope", &[], "").await.status, 404);

    // Subscribe to AVTransport events; the first event carries the full state.
    let events = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let callback = format!("<http://{}/cb>", events.local_addr().unwrap());
    let sub = http(
        addr,
        "SUBSCRIBE",
        "/evt/avt",
        &[("CALLBACK", &callback), ("NT", "upnp:event"), ("TIMEOUT", "Second-300")],
        "",
    )
    .await;
    assert_eq!(sub.status, 200);
    let sid =
        sub.head.lines().find_map(|l| l.strip_prefix("sid: ").or_else(|| l.strip_prefix("SID: "))).unwrap().to_string();
    let first = next_event(&events).await;
    assert!(first.contains("SEQ: 0") && first.contains("NO_MEDIA_PRESENT"), "{first}");

    // Cast: the player is told to load, subscribers see TRANSITIONING.
    let set = avt(
        addr,
        "SetAVTransportURI",
        "<CurrentURI>http://192.0.2.10/e1.mp4</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.body);
    assert!(set.body.contains("SetAVTransportURIResponse"));
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { gen, media } => {
            assert_eq!(gen, Gen(1));
            assert_eq!(media.url, "http://192.0.2.10/e1.mp4");
            assert_eq!(media.mime.as_deref(), Some("video/mp4"));
        }
        other => panic!("expected Load, got {other:?}"),
    }
    assert!(next_event(&events).await.contains("TRANSITIONING"));
    let view: serde_json::Value = serde_json::from_str(&rx.views.borrow()).unwrap();
    assert_eq!(view["title"], "e1");
    assert!(view["media"].get("artworkUrl").is_none());

    // Play while loading is remembered (not error 701) and starts once loaded.
    assert_eq!(avt(addr, "Play", "<Speed>1</Speed>").await.status, 200);
    rx.handle.player_event(PlayerEvent::Loaded { gen: Gen(1), duration: Some(Duration::from_secs(1500)) });
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Play);
    assert!(next_event(&events).await.contains("PLAYING"));
    let info = avt(addr, "GetTransportInfo", "").await;
    assert!(info.body.contains("<CurrentTransportState>PLAYING</CurrentTransportState>"), "{}", info.body);
    let pos = avt(addr, "GetPositionInfo", "").await;
    assert!(pos.body.contains("<TrackDuration>0:25:00</TrackDuration>"), "{}", pos.body);

    // Errors come back as UPnP faults with the right code.
    let bad = avt(addr, "Seek", "<Unit>TRACK_NR</Unit><Target>2</Target>").await;
    assert_eq!(bad.status, 500);
    assert!(bad.body.contains("<errorCode>710</errorCode>"));

    // Unsubscribe once; a second time is a precondition failure.
    assert_eq!(http(addr, "UNSUBSCRIBE", "/evt/avt", &[("SID", &sid)], "").await.status, 200);
    assert_eq!(http(addr, "UNSUBSCRIBE", "/evt/avt", &[("SID", &sid)], "").await.status, 412);
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn dlna_and_an_identified_sender_share_one_session() {
    use castable_net::{MediaDescriptor, PlaybackError, SenderCommand, SenderError, TransportControl, TransportState};

    // One receiver, both protocols: an identified sender and DLNA take turns
    // driving the same cast, and each observes the other's effects.
    let mut rx = castable_net::start(local_config()).await.unwrap();
    let addr = rx.http_addr;
    let sender = rx.handle.sender();
    let url = "https://media.example.com/episode.mp4";
    let duration = Duration::from_secs(90);
    let target = Duration::from_secs(25);

    // The identified sender loads first and owns the cast.
    let mut media = MediaDescriptor::from_url_and_mime(url, Some("video/mp4".into()));
    media.headers.insert("Authorization".into(), "example".into());
    sender.command(SenderCommand::SetUri(media)).await.unwrap();
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { gen, media } => {
            assert_eq!(gen, Gen(1));
            assert!(media.headers.is_empty(), "sender-supplied headers are discarded");
        }
        other => panic!("expected Load, got {other:?}"),
    }
    rx.handle.player_event(PlayerEvent::Loaded { gen: Gen(1), duration: Some(duration) });

    // DLNA sees the same session state, but its control is refused while it isn't the owner.
    let info = avt(addr, "GetTransportInfo", "").await;
    assert!(info.body.contains("STOPPED"), "{}", info.body);
    let fault = avt(addr, "Play", "").await;
    assert_eq!(fault.status, 500);
    assert!(fault.body.contains("<errorCode>701</errorCode>"));

    // Every typed transport command lands on the shared player, and DLNA queries mirror it.
    for (command, effect, state) in [
        (SenderCommand::Play, PlayerCommand::Play, TransportState::Playing),
        (SenderCommand::Pause, PlayerCommand::Pause, TransportState::PausedPlayback),
        (SenderCommand::Seek { to: target }, PlayerCommand::Seek { to: target }, TransportState::PausedPlayback),
        (SenderCommand::Stop, PlayerCommand::Stop, TransportState::Stopped),
    ] {
        sender.command(command).await.unwrap();
        assert_eq!(next_command(&mut rx.commands).await, effect);
        let status = sender.status().await.unwrap();
        assert_eq!(status.state, state);
        assert_eq!(status.duration, Some(duration));
        let soap_status = avt(addr, "GetTransportInfo", "").await;
        assert!(soap_status.body.contains(state.as_str()), "{}", soap_status.body);
    }
    let pos = avt(addr, "GetPositionInfo", "").await;
    assert!(pos.body.contains("<RelTime>0:00:00</RelTime>"), "{}", pos.body);

    // An unseekable cast refuses the owner's seeks and drops Seek from its controls.
    rx.handle.player_event(PlayerEvent::Seekability { gen: Gen(1), seekable: false });
    assert_eq!(
        sender.command(SenderCommand::Seek { to: target }).await,
        Err(SenderError::Playback(PlaybackError::SeekUnavailable))
    );
    assert!(!sender.status().await.unwrap().controls.contains(&TransportControl::Seek));

    // DLNA takes over with a load of its own; the first owner's commands are refused now.
    assert_eq!(avt(addr, "SetAVTransportURI", &format!("<CurrentURI>{url}</CurrentURI>")).await.status, 200);
    assert!(matches!(next_command(&mut rx.commands).await, PlayerCommand::Load { gen: Gen(2), .. }));
    assert_eq!(sender.command(SenderCommand::Play).await, Err(SenderError::Playback(PlaybackError::NotOwner)));
    rx.handle.player_event(PlayerEvent::Loaded { gen: Gen(2), duration: Some(duration) });

    // DLNA transport control drives the same player the typed sender observes.
    for (action, args, effect, state) in [
        ("Play", "", PlayerCommand::Play, TransportState::Playing),
        ("Pause", "", PlayerCommand::Pause, TransportState::PausedPlayback),
        (
            "Seek",
            "<Unit>REL_TIME</Unit><Target>0:00:25</Target>",
            PlayerCommand::Seek { to: target },
            TransportState::PausedPlayback,
        ),
        ("Stop", "", PlayerCommand::Stop, TransportState::Stopped),
    ] {
        assert_eq!(avt(addr, action, args).await.status, 200);
        assert_eq!(next_command(&mut rx.commands).await, effect);
        let status = sender.status().await.unwrap();
        assert_eq!(status.state, state, "status is readable regardless of ownership");
        assert_eq!(status.duration, Some(duration));
    }

    // DLNA's seek refusal surfaces as a 710 fault, the same refusal the typed
    // sender read as SeekUnavailable while it owned the cast.
    rx.handle.player_event(PlayerEvent::Seekability { gen: Gen(2), seekable: false });
    let fault = avt(addr, "Seek", "<Unit>REL_TIME</Unit><Target>0:00:25</Target>").await;
    assert_eq!(fault.status, 500);
    assert!(fault.body.contains("<errorCode>710</errorCode>"), "{}", fault.body);
    let actions = avt(addr, "GetCurrentTransportActions", "").await;
    assert!(!actions.body.contains("Seek"), "{}", actions.body);

    rx.handle.shutdown().await;
}

#[tokio::test]
async fn sender_takeover_and_disconnect_preserve_the_current_cast() {
    use castable_net::{MediaDescriptor, PlaybackError, ScreenAction, ScreenCommand, SenderCommand, SenderError};

    let mut rx = castable_net::start(local_config()).await.unwrap();
    let first = rx.handle.sender();
    let second = rx.handle.sender();
    let url = "https://media.example.com/episode.mp4";

    first.command(SenderCommand::SetUri(MediaDescriptor::video(url))).await.unwrap();
    assert!(matches!(next_command(&mut rx.commands).await, PlayerCommand::Load { gen: Gen(1), .. }));
    let invalid = second.command(SenderCommand::SetUri(MediaDescriptor::video("file:///example.mp4"))).await;
    assert_eq!(invalid, Err(SenderError::Playback(PlaybackError::InvalidArgs)));
    first.command(SenderCommand::Play).await.unwrap();

    second.command(SenderCommand::SetUri(MediaDescriptor::video(url))).await.unwrap();
    assert!(matches!(next_command(&mut rx.commands).await, PlayerCommand::Load { gen: Gen(2), .. }));
    assert_eq!(first.command(SenderCommand::Stop).await, Err(SenderError::Playback(PlaybackError::NotOwner)));
    drop(first);
    let fault = avt(rx.http_addr, "Play", "").await;
    assert_eq!(fault.status, 500);
    assert!(fault.body.contains("<errorCode>701</errorCode>"));

    second.command(SenderCommand::Play).await.unwrap();
    rx.handle.player_event(PlayerEvent::Loaded { gen: Gen(1), duration: None });
    rx.handle.player_event(PlayerEvent::Loaded { gen: Gen(2), duration: Some(Duration::from_secs(90)) });
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Play);
    assert_eq!(second.status().await.unwrap().duration, Some(Duration::from_secs(90)));

    // While an identified sender owns the cast, DLNA advertises no invocable actions.
    let actions = avt(rx.http_addr, "GetCurrentTransportActions", "").await;
    assert!(actions.body.contains("<Actions></Actions>"), "{}", actions.body);
    drop(second);

    // The owner's disconnect releases ownership: the still-playing cast is communal
    // again, so anyone — a reconnected sender, DLNA — controls it without loading.
    let reconnected = rx.handle.sender();
    reconnected.command(SenderCommand::Pause).await.unwrap();
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Pause);
    let actions = avt(rx.http_addr, "GetCurrentTransportActions", "").await;
    assert!(actions.body.contains("Play"), "{}", actions.body);
    assert_eq!(avt(rx.http_addr, "Play", "").await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Play);
    rx.handle.screen_command(ScreenCommand { gen: Gen(2), command: ScreenAction::Pause });
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Pause);
    let set = avt(rx.http_addr, "SetAVTransportURI", &format!("<CurrentURI>{url}</CurrentURI>")).await;
    assert_eq!(set.status, 200);
    assert!(matches!(next_command(&mut rx.commands).await, PlayerCommand::Load { gen: Gen(3), .. }));
    assert_eq!(avt(rx.http_addr, "Play", "").await.status, 200);
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn competing_loads_publish_only_the_current_playback_after_takeover() {
    use castable_net::{MediaDescriptor, PlaybackError, SenderCommand, SenderError, TransportControl, TransportState};

    // Two identified senders load at the same time. Both loads are valid, so the
    // second takes over: only its video may play, the loser is locked out, late
    // player events for the replaced cast are dropped, and every notification
    // describes the current playback only.
    let mut rx = castable_net::start(local_config()).await.unwrap();
    let events = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let callback = format!("<http://{}/cb>", events.local_addr().unwrap());
    let subscription =
        http(rx.http_addr, "SUBSCRIBE", "/evt/avt", &[("CALLBACK", &callback), ("NT", "upnp:event")], "").await;
    assert_eq!(subscription.status, 200);
    assert!(next_event(&events).await.contains("NO_MEDIA_PRESENT"));

    let first = rx.handle.sender();
    let second = rx.handle.sender();
    let first_url = "https://media.example.com/first.mp4";
    let second_url = "https://media.example.com/second.mp4";
    let (first_load, second_load) = tokio::join!(
        first.command(SenderCommand::SetUri(MediaDescriptor::video(first_url))),
        second.command(SenderCommand::SetUri(MediaDescriptor::video(second_url))),
    );
    first_load.unwrap();
    second_load.unwrap();

    let mut load_urls = Vec::new();
    for generation in [Gen(1), Gen(2)] {
        let PlayerCommand::Load { gen, media } = next_command(&mut rx.commands).await else {
            panic!("a competing request should emit one load");
        };
        assert_eq!(gen, generation);
        let notification = next_event(&events).await;
        assert!(notification.contains("TRANSITIONING"), "{notification}");
        assert!(notification.contains(&media.url), "{notification}");
        load_urls.push(media.url);
    }
    assert_ne!(load_urls[0], load_urls[1]);
    let (owner, replaced) = if load_urls[1] == first_url { (first, second) } else { (second, first) };
    assert_eq!(replaced.command(SenderCommand::Play).await, Err(SenderError::Playback(PlaybackError::NotOwner)));
    // The loser's disconnect is not the owner's: the winner keeps its claim.
    drop(replaced);
    owner.command(SenderCommand::Play).await.unwrap();

    // A late Loaded for the replaced generation is dropped: no commands, no events,
    // and the status still belongs to the cast that won.
    rx.handle.player_event(PlayerEvent::Loaded { gen: Gen(1), duration: Some(Duration::from_secs(1)) });
    assert_eq!(owner.status().await.unwrap().state, TransportState::Transitioning);
    assert!(rx.commands.try_recv().is_err());

    rx.handle.player_event(PlayerEvent::Loaded { gen: Gen(2), duration: Some(Duration::from_secs(90)) });
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Play);
    let playing = next_event(&events).await;
    assert!(playing.contains("PLAYING") && playing.contains(&load_urls[1]), "{playing}");
    assert!(!playing.contains(&load_urls[0]), "{playing}");

    rx.handle.player_event(PlayerEvent::Seekability { gen: Gen(2), seekable: false });
    let unseekable = next_event(&events).await;
    assert!(unseekable.contains("PLAYING"), "{unseekable}");
    assert!(!unseekable.contains("Seek"), "{unseekable}");
    assert!(!owner.status().await.unwrap().controls.contains(&TransportControl::Seek));
    assert_eq!(
        owner.command(SenderCommand::Seek { to: Duration::from_secs(10) }).await,
        Err(SenderError::Playback(PlaybackError::SeekUnavailable))
    );
    assert!(rx.commands.try_recv().is_err());
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn competing_dlna_and_sender_loads_leave_exactly_one_owner() {
    use castable_net::{MediaDescriptor, PlaybackError, SenderCommand, SenderError};

    // The realistic two-phone race: a DLNA phone and an identified sender load
    // while the first load is still pending. Whichever load the session admits
    // second wins ownership regardless of protocol, and the loser's controls are
    // refused from then on. Both actor orders are driven explicitly: a concurrent
    // join cannot produce them, because `Sender::command` enqueues synchronously
    // while a SOAP request only reaches the actor after the HTTP task parses it.
    for dlna_loads_first in [true, false] {
        let pass = if dlna_loads_first { "DLNA first" } else { "sender first" };
        let mut rx = castable_net::start(local_config()).await.unwrap();
        let sender = rx.handle.sender();
        let dlna_url = "http://192.0.2.10/dlna.mp4";
        let sender_url = "https://media.example.com/sender.mp4";
        let dlna_args = format!("<CurrentURI>{dlna_url}</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>");
        let (first_url, second_url) = if dlna_loads_first { (dlna_url, sender_url) } else { (sender_url, dlna_url) };

        // Each load's admission is confirmed before the next is issued, so the
        // ordering is guaranteed rather than inferred from a race. Neither
        // generation is loaded yet when the second replaces the first.
        for (generation, url, via_dlna) in
            [(Gen(1), first_url, dlna_loads_first), (Gen(2), second_url, !dlna_loads_first)]
        {
            if via_dlna {
                let soap = avt(rx.http_addr, "SetAVTransportURI", &dlna_args).await;
                assert_eq!(soap.status, 200, "{pass}: {}", soap.body);
            } else {
                sender.command(SenderCommand::SetUri(MediaDescriptor::video(url))).await.unwrap();
            }
            match next_command(&mut rx.commands).await {
                PlayerCommand::Load { gen, media } => {
                    assert_eq!(gen, generation, "{pass}");
                    assert_eq!(media.url, url, "{pass}");
                }
                other => panic!("{pass}: expected Load, got {other:?}"),
            }
        }

        rx.handle.player_event(PlayerEvent::Loaded { gen: Gen(2), duration: Some(Duration::from_secs(90)) });
        if dlna_loads_first {
            let fault = avt(rx.http_addr, "Play", "<Speed>1</Speed>").await;
            assert_eq!(fault.status, 500, "{pass}: {}", fault.body);
            assert!(fault.body.contains("<errorCode>701</errorCode>"), "{pass}: {}", fault.body);
            sender.command(SenderCommand::Play).await.unwrap();
        } else {
            assert_eq!(
                sender.command(SenderCommand::Play).await,
                Err(SenderError::Playback(PlaybackError::NotOwner)),
                "{pass}"
            );
            assert_eq!(avt(rx.http_addr, "Play", "<Speed>1</Speed>").await.status, 200, "{pass}");
        }
        assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Play, "{pass}");
        let view: serde_json::Value = serde_json::from_str(&rx.views.borrow()).unwrap();
        assert_eq!(view["media"]["url"], second_url, "{pass}: {view}");
        rx.handle.shutdown().await;
    }
}

#[tokio::test]
async fn a_cancelled_or_failed_load_reports_no_position() {
    use castable_net::{CastError, ErrorCode, MediaDescriptor, SenderCommand};

    let mut rx = castable_net::start(local_config()).await.unwrap();
    let sender = rx.handle.sender();
    let url = "https://media.example.com/episode.mp4";

    // A seek sent while the cast is still loading is remembered as its start position.
    sender.command(SenderCommand::SetUri(MediaDescriptor::video(url))).await.unwrap();
    assert!(matches!(next_command(&mut rx.commands).await, PlayerCommand::Load { .. }));
    sender.command(SenderCommand::Seek { to: Duration::from_secs(30) }).await.unwrap();
    assert_eq!(sender.status().await.unwrap().position, Duration::from_secs(30));

    // Cancelling the load rewinds it: a retry starts over, and the status says so.
    sender.command(SenderCommand::Stop).await.unwrap();
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Close);
    let status = sender.status().await.unwrap();
    assert_eq!(status.position, Duration::ZERO);
    assert!(status.error.is_none());

    // A failed load rewinds the same way instead of reporting a position playback never reached.
    sender.command(SenderCommand::Play).await.unwrap();
    assert!(matches!(next_command(&mut rx.commands).await, PlayerCommand::Load { .. }));
    sender.command(SenderCommand::Seek { to: Duration::from_secs(30) }).await.unwrap();
    rx.handle.player_event(PlayerEvent::LoadFailed { gen: Gen(2), error: CastError::new(ErrorCode::PlayerCrashed) });
    let status = sender.status().await.unwrap();
    assert_eq!(status.position, Duration::ZERO);
    assert!(status.error.is_some());

    rx.handle.shutdown().await;
}

#[tokio::test]
async fn a_series_cast_shows_the_episode_title_and_only_web_artwork() {
    let mut rx = castable_net::start(local_config()).await.unwrap();
    // The SOAP envelope escapes the DIDL, which in turn escapes the title.
    for (artwork, expected) in [
        ("../cover.jpg", Some("https://media.example.com/cover.jpg")),
        ("http://192.0.2.10/cover.jpg", Some("http://192.0.2.10/cover.jpg")),
        ("http://127.1/cover.jpg", None),
        ("file:///cover.jpg", None),
    ] {
        let args = format!(
            concat!(
                "<CurrentURI>https://media.example.com/series/e2.mp4</CurrentURI>",
                "<CurrentURIMetaData>&lt;DIDL-Lite xmlns:dc=&quot;http://purl.org/dc/elements/1.1/&quot; ",
                "xmlns:upnp=&quot;urn:schemas-upnp-org:metadata-1-0/upnp/&quot;&gt;&lt;item&gt;",
                "&lt;dc:title&gt;Example Series&lt;/dc:title&gt;",
                "&lt;upnp:seriesTitle&gt;Example Series&lt;/upnp:seriesTitle&gt;",
                "&lt;upnp:programTitle&gt;Episode 2: Salt &amp;amp; Pepper&lt;/upnp:programTitle&gt;",
                "&lt;upnp:albumArtURI&gt;{}&lt;/upnp:albumArtURI&gt;",
                "&lt;/item&gt;&lt;/DIDL-Lite&gt;</CurrentURIMetaData>"
            ),
            artwork
        );
        let set = avt(rx.http_addr, "SetAVTransportURI", &args).await;
        assert_eq!(set.status, 200, "{}", set.body);
        let PlayerCommand::Load { gen, .. } = next_command(&mut rx.commands).await else {
            panic!("expected Load");
        };
        let view: serde_json::Value = serde_json::from_str(&rx.views.borrow()).unwrap();
        assert_eq!(view["phase"], "loading");
        assert_eq!(view["title"], "Episode 2: Salt & Pepper");
        assert_eq!(view["media"]["artworkUrl"].as_str(), expected);
        rx.handle.player_event(PlayerEvent::Loaded { gen, duration: None });
        let loaded = rx.views.wait_for(|view| view.contains(r#""phase":"loaded""#));
        let loaded = tokio::time::timeout(Duration::from_secs(3), loaded).await.expect("no loaded view").unwrap();
        let view: serde_json::Value = serde_json::from_str(&loaded).unwrap();
        assert_eq!(view["title"], "Episode 2: Salt & Pepper");
    }
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn bad_subscriptions_are_refused() {
    let rx = castable_net::start(local_config()).await.unwrap();
    let r = http(rx.http_addr, "SUBSCRIBE", "/evt/avt", &[("CALLBACK", "<http://127.0.0.1:1/>"), ("NT", "wrong")], "")
        .await;
    assert_eq!(r.status, 412);
    let r = http(
        rx.http_addr,
        "SUBSCRIBE",
        "/evt/avt",
        &[("CALLBACK", "<http://192.0.2.20:49495/events>"), ("NT", "upnp:event")],
        "",
    )
    .await;
    assert_eq!(r.status, 412, "a callback cannot target a different host");
    let r = http(rx.http_addr, "SUBSCRIBE", "/evt/avt", &[("SID", "uuid:unknown")], "").await;
    assert_eq!(r.status, 412);
}

#[tokio::test]
async fn http_only_exposes_dlna_routes_and_hands_only_web_media_to_the_player() {
    let mut rx = castable_net::start(local_config()).await.unwrap();
    let addr = rx.http_addr;
    assert_eq!(http(addr, "GET", "/sample.mp4", &[], "").await.status, 404, "not a file server");
    assert_eq!(http(addr, "CONNECT", "media.example.com:80", &[], "").await.status, 404, "not a proxy");
    for uri in ["file:///example.mp4", "smb://192.0.2.20/share.mp4", "http://localhost/example.mp4"] {
        let response = avt(addr, "SetAVTransportURI", &format!("<CurrentURI>{uri}</CurrentURI>")).await;
        assert_eq!(response.status, 500);
        assert!(response.body.contains("<errorCode>402</errorCode>"), "{}", response.body);
        assert!(matches!(rx.commands.try_recv(), Err(tokio::sync::mpsc::error::TryRecvError::Empty)));
    }
    let uri = "http://192.0.2.20/sample.mp4";
    let response = avt(
        addr,
        "SetAVTransportURI",
        &format!("<CurrentURI>{uri}</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>"),
    )
    .await;
    assert_eq!(response.status, 200, "{}", response.body);
    let PlayerCommand::Load { media, .. } = next_command(&mut rx.commands).await else {
        panic!("expected a media load");
    };
    assert_eq!(media.url, uri);
}

#[tokio::test(start_paused = true)]
async fn a_request_whose_body_never_arrives_gives_its_connection_back() {
    let rx = castable_net::start(local_config()).await.unwrap();
    let mut stalled = TcpStream::connect(rx.http_addr).await.unwrap();
    let head = "POST /ctl/avt HTTP/1.1\r\nHost: 192.0.2.1\r\nContent-Type: text/xml\r\nContent-Length: 1000\r\n\r\n<s:Envelope>";
    stalled.write_all(head.as_bytes()).await.unwrap();
    let mut raw = String::new();
    // The clock is paused and jumps ahead while everything waits, so this takes no real time.
    tokio::time::timeout(Duration::from_secs(60), stalled.read_to_string(&mut raw)).await.unwrap().unwrap();
    assert!(raw.starts_with("HTTP/1.1 408"), "{raw}");
}

#[cfg(unix)] // On Windows a reusable UDP socket can also bind non-exclusive ports.
#[tokio::test]
async fn discovery_recovers_when_the_port_becomes_available() {
    // This socket is exclusive; the receiver cannot bind until it goes away.
    let occupied = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let port = occupied.local_addr().unwrap().port();
    let mut rx =
        castable_net::start(Config { ssdp: castable_net::SsdpMode::Active(port), ..local_config() }).await.unwrap();
    let failed = tokio::time::timeout(
        Duration::from_secs(2),
        rx.discovery.wait_for(|d| d.status == DiscoveryStatus::BindFailed),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(failed.addresses.is_empty(), "loopback listener is not a LAN address");
    drop(failed);
    assert_eq!(http(rx.http_addr, "GET", "/desc.xml", &[], "").await.status, 200);

    drop(occupied);
    rx.handle.refresh_discovery();
    let recovered =
        tokio::time::timeout(Duration::from_secs(2), rx.discovery.wait_for(|d| d.status == DiscoveryStatus::NoNetwork))
            .await
            .unwrap()
            .unwrap();
    assert!(recovered.addresses.is_empty(), "a bound port is not evidence of LAN discovery");
    drop(recovered);
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn answers_m_search() {
    let port = {
        let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let rx =
        castable_net::start(Config { ssdp: castable_net::SsdpMode::Active(port), ..local_config() }).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let search = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
    client.send_to(search.as_bytes(), ("127.0.0.1", port)).await.unwrap();
    let mut buf = [0u8; 2048];
    let (n, _) = tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
        .await
        .expect("no SSDP answer")
        .unwrap();
    let answer = String::from_utf8_lossy(&buf[..n]);
    assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
    assert!(answer.contains(&format!(":{}/desc.xml", rx.http_addr.port())), "{answer}");
    assert!(answer.contains("ST: urn:schemas-upnp-org:device:MediaRenderer:1"));
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn restart_keeps_the_http_port_and_rebinds_ssdp_without_replacing_the_receiver() {
    let probe = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let ssdp = probe.local_addr().unwrap().port();
    drop(probe);
    let mut rx =
        castable_net::start(Config { ssdp: castable_net::SsdpMode::Active(ssdp), ..local_config() }).await.unwrap();
    let id = rx.handle.device().udn;
    assert_eq!(http(rx.http_addr, "GET", "/desc.xml", &[], "").await.status, 200);
    let mut existing = TcpStream::connect(rx.http_addr).await.unwrap();
    existing.write_all(b"GET /desc.xml HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
    let mut block = [0; 2048];
    tokio::time::timeout(Duration::from_secs(2), existing.read_exact(&mut block[..15])).await.unwrap().unwrap();
    assert_eq!(&block[..15], b"HTTP/1.1 200 OK");

    let bound = rx.handle.restart_network(None).await.unwrap();
    assert_eq!(bound, rx.http_addr, "restarting service must not invalidate a firewall exception");
    let mut remaining = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), existing.read_to_end(&mut remaining)).await.unwrap().unwrap();
    let description = http(bound, "GET", "/desc.xml", &[], "").await;
    assert!(description.body.contains(&id));
    let ready =
        tokio::time::timeout(Duration::from_secs(2), rx.discovery.wait_for(|d| d.status == DiscoveryStatus::NoNetwork))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(ready.http_port, Some(bound.port()));
    drop(ready);
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let search = "M-SEARCH * HTTP/1.1\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: upnp:rootdevice\r\n\r\n";
    client.send_to(search.as_bytes(), ("127.0.0.1", ssdp)).await.unwrap();
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut block)).await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&block[..n]).contains(&format!("LOCATION: http://{bound}/desc.xml")));
    rx.handle.shutdown().await;
    assert_eq!(rx.discovery.borrow().http_port, None);
    assert!(rx.discovery.borrow().addresses.is_empty());
    assert_eq!(rx.discovery.borrow().status, DiscoveryStatus::Disabled);
    assert!(TcpStream::connect(bound).await.is_err());
    assert_eq!(rx.handle.restart_network(None).await.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
}

#[tokio::test]
async fn an_explicit_port_change_preserves_the_listener_on_conflict() {
    let rx = castable_net::start(local_config()).await.unwrap();
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let requested = taken.local_addr().unwrap();
    let port = NonZeroU16::new(requested.port());
    assert!(rx.handle.restart_network(port).await.is_err());
    assert_eq!(http(rx.http_addr, "GET", "/desc.xml", &[], "").await.status, 200);
    assert_eq!(rx.discovery.borrow().http_port, Some(rx.http_addr.port()));

    drop(taken);
    assert_eq!(rx.handle.restart_network(port).await.unwrap(), requested);
    assert_eq!(rx.discovery.borrow().http_port, Some(requested.port()));
    assert!(TcpStream::connect(rx.http_addr).await.is_err(), "the old listening port must close");
    let rebound = rx.handle.restart_network(None).await.unwrap();
    assert_eq!(rebound, requested, "the selected port survives a receiver restart");
    assert_eq!(rx.discovery.borrow().http_port, Some(rebound.port()));
    assert_eq!(http(rebound, "GET", "/desc.xml", &[], "").await.status, 200);
    assert_eq!(rx.handle.restart_network(port).await.unwrap(), requested);
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn a_wildcard_rebind_cannot_claim_another_listeners_port() {
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reserved = occupied.local_addr().unwrap();
    let wildcard = SocketAddr::from((Ipv4Addr::UNSPECIFIED, reserved.port()));
    let rx = castable_net::start(Config { http: wildcard, ..local_config() }).await.unwrap();
    assert_ne!(rx.http_addr.port(), reserved.port(), "startup must not share the occupied port");
    let mut endpoint = reserved;
    endpoint.set_port(rx.http_addr.port());
    assert!(rx.handle.restart_network(NonZeroU16::new(reserved.port())).await.is_err());
    assert_eq!(http(endpoint, "GET", "/desc.xml", &[], "").await.status, 200);
    assert_eq!(rx.discovery.borrow().http_port, Some(endpoint.port()));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn ipv4_search_can_reach_a_dual_stack_http_listener() {
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let mut rx = castable_net::start(Config {
        http: "[::]:0".parse().unwrap(),
        ssdp: castable_net::SsdpMode::Active(port),
        ..local_config()
    })
    .await
    .unwrap();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, rx.http_addr.port()));
    // The machine's IPV6_V6ONLY default controls whether this socket is dual stack.
    let dual_stack = TcpStream::connect(addr).await.is_ok();
    tokio::time::timeout(Duration::from_secs(2), rx.discovery.wait_for(|d| d.status != DiscoveryStatus::Checking))
        .await
        .unwrap()
        .unwrap();
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let search = b"M-SEARCH * HTTP/1.1\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: upnp:rootdevice\r\n\r\n";
    client.send_to(search, ("127.0.0.1", port)).await.unwrap();
    let mut block = [0; 2048];
    let answer = tokio::time::timeout(Duration::from_secs(1), client.recv_from(&mut block)).await;
    if dual_stack {
        let (n, _) = answer.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&block[..n]).contains(&format!("LOCATION: http://{addr}/desc.xml")));
        assert_eq!(http(addr, "GET", "/desc.xml", &[], "").await.status, 200);
    } else {
        assert!(answer.is_err(), "IPv6-only listeners cannot advertise IPv4");
    }
}

/// An app draws its screen from `views`; presses on that screen come back
/// through `Handle::screen_command`.
#[tokio::test]
async fn the_view_follows_the_cast_and_screen_presses_work() {
    let mut rx = castable_net::start(local_config()).await.unwrap();
    let view = |rx: &castable_net::Receiver| serde_json::from_str::<serde_json::Value>(&rx.views.borrow()).unwrap();
    assert_eq!(view(&rx)["phase"], "idle");

    let set = avt(
        rx.http_addr,
        "SetAVTransportURI",
        "<CurrentURI>https://media.example.com/sample.mp4</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
    )
    .await;
    assert_eq!(set.status, 200);
    tokio::time::timeout(Duration::from_secs(2), rx.views.changed()).await.unwrap().unwrap();
    let v = view(&rx);
    assert_eq!(
        (v["phase"].as_str(), v["title"].as_str(), v["gen"].as_u64()),
        (Some("loading"), Some("sample"), Some(1))
    );
    let _load = next_command(&mut rx.commands).await;
    let addr = rx.handle.restart_network(None).await.unwrap();
    let transport = avt(addr, "GetTransportInfo", "").await;
    assert_eq!(transport.status, 200);
    assert!(transport.body.contains("<CurrentTransportState>TRANSITIONING</CurrentTransportState>"));
    assert_eq!(view(&rx)["gen"].as_u64(), Some(1));

    rx.handle.player_event(PlayerEvent::Loaded { gen: Gen(1), duration: Some(Duration::from_secs(60)) });
    // A press on the screen, made on cast 1: plays it.
    rx.handle.screen_command(castable_net::ScreenCommand { gen: Gen(1), command: castable_net::ScreenAction::Play });
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Play);
    tokio::time::timeout(Duration::from_secs(2), async {
        while view(&rx)["playback"] != "playing" {
            rx.views.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    rx.handle.shutdown().await;
}

/// A rename while running: the description and SSDP answers carry the new
/// name and a new description id; the identity stays.
#[tokio::test]
async fn a_rename_shows_at_once_and_keeps_the_identity() {
    let port = {
        let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let rx =
        castable_net::start(Config { ssdp: castable_net::SsdpMode::Active(port), ..local_config() }).await.unwrap();
    let udn = rx.handle.device().udn;
    assert_eq!(rx.handle.rename("  Bedroom \n"), Ok("Bedroom".to_owned()));
    assert_eq!(rx.handle.rename(" "), Err(castable_net::NameError::Empty));
    assert_eq!((rx.handle.device().udn, rx.handle.device().config_id), (udn, 2));

    let desc = http(rx.http_addr, "GET", "/desc.xml", &[], "").await;
    assert!(desc.body.contains("<friendlyName>Bedroom</friendlyName>"), "{}", desc.body);

    tokio::time::sleep(Duration::from_millis(600)).await;
    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let search = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: upnp:rootdevice\r\n\r\n";
    client.send_to(search.as_bytes(), ("127.0.0.1", port)).await.unwrap();
    let mut buf = [0u8; 2048];
    let (n, _) = tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
        .await
        .expect("no SSDP answer")
        .unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).contains("CONFIGID.UPNP.ORG: 2\r\n"));
    rx.handle.shutdown().await;
}

/// Paused SSDP keeps HTTP serving while holding UDP bind and announcements
/// until `enable_discovery` releases it, folds renames/refreshes made while
/// paused into the first announcement, survives restarts, and shuts down cleanly.
#[tokio::test]
async fn paused_ssdp_waits_for_enable_discovery_before_binding() {
    let port = {
        let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        probe.local_addr().unwrap().port()
    };
    let mut rx =
        castable_net::start(Config { ssdp: castable_net::SsdpMode::Paused(port), ..local_config() }).await.unwrap();
    let desc = http(rx.http_addr, "GET", "/desc.xml", &[], "").await;
    assert_eq!(desc.status, 200);
    assert_eq!(rx.discovery.borrow().status, castable_net::DiscoveryStatus::Checking);

    // Renames, refreshes, and network restarts while paused must not release SSDP.
    assert_eq!(rx.handle.rename("Renamed while paused"), Ok("Renamed while paused".to_owned()));
    rx.handle.refresh_discovery();
    let _ = rx.handle.restart_network(None).await.unwrap();

    let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let search = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: upnp:rootdevice\r\n\r\n";
    client.send_to(search.as_bytes(), ("127.0.0.1", port)).await.unwrap();
    let mut buf = [0u8; 2048];
    // Wait past SSDP's 500 ms max M-SEARCH jitter; on Windows, sending to an
    // unbound loopback UDP port delivers WSAECONNRESET (ConnectionReset).
    match tokio::time::timeout(Duration::from_millis(600), client.recv_from(&mut buf)).await {
        Err(_) => {}
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        Ok(Ok((n, _))) => {
            panic!("paused SSDP answered before enable_discovery: {}", String::from_utf8_lossy(&buf[..n]))
        }
        Ok(Err(error)) => panic!("unexpected UDP error while paused: {error}"),
    }

    rx.handle.enable_discovery();
    rx.handle.enable_discovery();
    tokio::time::timeout(
        Duration::from_secs(3),
        rx.discovery.wait_for(|d| d.status != castable_net::DiscoveryStatus::Checking),
    )
    .await
    .expect("discovery stayed Checking after enable_discovery")
    .unwrap();

    client.send_to(search.as_bytes(), ("127.0.0.1", port)).await.unwrap();
    let (n, _) = tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
        .await
        .expect("no SSDP answer after enable_discovery")
        .unwrap();
    let reply = String::from_utf8_lossy(&buf[..n]);
    assert!(reply.contains("upnp:rootdevice"), "{reply}");
    assert!(reply.contains("CONFIGID.UPNP.ORG: 2\r\n"), "stale pre-rename config id: {reply}");
    rx.handle.shutdown().await;

    // A receiver whose discovery is never enabled still shuts down cleanly.
    let never_enabled =
        castable_net::start(Config { ssdp: castable_net::SsdpMode::Paused(port), ..local_config() }).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), never_enabled.handle.shutdown())
        .await
        .expect("paused receiver hung on shutdown");
}

/// A taken port falls back to a free one, so a second receiver still starts.
#[tokio::test]
async fn a_taken_port_falls_back_to_a_free_one() {
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let rx = castable_net::start(Config { http: SocketAddr::from((Ipv4Addr::LOCALHOST, port)), ..local_config() })
        .await
        .unwrap();
    assert_ne!(rx.http_addr.port(), port);
    assert_ne!(rx.http_addr.port(), 0);
}

/// A player behind the proxy gets no headers, since the proxy sends them. DASH and
/// hosts without the proxy keep the sender's URL and headers.
#[tokio::test]
async fn media_with_headers_goes_through_an_enabled_stream_proxy() {
    use castable_net::StreamProxyMode::{Disabled, HlsAndMpegTs, MpegTsOnly};
    for (mode, file, proxied) in [
        (MpegTsOnly, "a.mp4", true),
        (MpegTsOnly, "a.m3u8", true),
        (HlsAndMpegTs, "a.mp3", true),
        (HlsAndMpegTs, "a.mpd", false),
        (Disabled, "a.mp4", false),
    ] {
        let mut config = local_config();
        config.stream_proxy = mode;
        let mut rx = castable_net::start(config).await.unwrap();
        let url = format!("https://media.example.com/{file}");
        let mut media = castable_net::MediaDescriptor::video(url.as_str());
        media.headers.insert("Referer".into(), "https://media.example.com/".into());
        rx.handle.replay(media);
        let PlayerCommand::Load { media, .. } = next_command(&mut rx.commands).await else {
            panic!("a replay loads its media");
        };
        assert_eq!(media.url != url, proxied, "{mode:?} {file}");
        assert_eq!(media.headers.is_empty(), proxied, "{mode:?} {file}");
        rx.handle.shutdown().await;
    }
}

/// With the stream proxy on, a labelled TS cast reaches the player as a
/// loopback URL that answers CORS preflight, and Close revokes its token.
/// An MP4 cast is handed over untouched.
#[tokio::test]
async fn stream_proxy_rewrites_labelled_loads_and_revokes_on_close() {
    let mut config = local_config();
    config.stream_proxy = castable_net::StreamProxyMode::HlsAndMpegTs;
    let mut rx = castable_net::start(config).await.unwrap();
    let proxy_addr = rx.stream_proxy_addr.expect("stream proxy bound");
    let addr = rx.http_addr;

    let set = avt(
        addr,
        "SetAVTransportURI",
        "<CurrentURI>http://media.example.com/live.ts</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.body);
    let (gen, media_url, media_mime) = match next_command(&mut rx.commands).await {
        PlayerCommand::Load { gen, media } => (gen, media.url, media.mime),
        other => panic!("expected Load, got {other:?}"),
    };
    assert_eq!(gen, Gen(1));
    assert_eq!(
        media_mime.as_deref(),
        Some("video/mp2t"),
        "suffix-only TS keeps its label on the extensionless proxy URL"
    );
    let path = media_url.strip_prefix(&format!("http://127.0.0.1:{}/", proxy_addr.port())).expect("loopback proxy URL");
    let preflight =
        http(proxy_addr, "OPTIONS", &format!("/{path}"), &[("Origin", "https://receiver.example")], "").await;
    assert_eq!(preflight.status, 204, "{}", preflight.head);
    assert!(preflight.head.contains("access-control-allow-origin"), "{}", preflight.head);

    rx.handle.player_event(PlayerEvent::Loaded { gen, duration: None });
    rx.handle.screen_command(castable_net::ScreenCommand { gen, command: castable_net::ScreenAction::Close });
    assert!(matches!(next_command(&mut rx.commands).await, PlayerCommand::Stop), "stop before close");
    assert!(matches!(next_command(&mut rx.commands).await, PlayerCommand::Close), "close");
    // The actor revokes before forwarding Close, so by the time the
    // player saw it the token is already dead.
    let after = http(proxy_addr, "OPTIONS", &format!("/{path}"), &[("Origin", "https://receiver.example")], "").await;
    assert_eq!(after.status, 404, "{}", after.head);

    let set = avt(
        addr,
        "SetAVTransportURI",
        "<CurrentURI>http://media.example.com/movie.mp4</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.body);
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { media, .. } => assert_eq!(media.url, "http://media.example.com/movie.mp4"),
        other => panic!("expected Load, got {other:?}"),
    }
    rx.handle.shutdown().await;
}

/// MPEG-TS-only mode is for a host whose native player keeps HLS: HLS stays
/// direct while standalone TS still gets the WebView-safe loopback URL.
#[tokio::test]
async fn mpegts_only_stream_proxy_leaves_hls_direct() {
    let mut config = local_config();
    config.stream_proxy = castable_net::StreamProxyMode::MpegTsOnly;
    let mut rx = castable_net::start(config).await.unwrap();
    assert!(rx.stream_proxy_addr.is_some());
    let addr = rx.http_addr;

    let set = avt(
        addr,
        "SetAVTransportURI",
        "<CurrentURI>http://media.example.com/index.m3u8</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.body);
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { media, .. } => assert_eq!(media.url, "http://media.example.com/index.m3u8"),
        other => panic!("expected HLS Load, got {other:?}"),
    }

    let set = avt(
        addr,
        "SetAVTransportURI",
        "<CurrentURI>http://media.example.com/live.ts</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.body);
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { media, .. } => {
            assert!(media.url.starts_with("http://127.0.0.1:"), "TS was not proxied: {}", media.url);
            assert_eq!(media.mime.as_deref(), Some("video/mp2t"));
        }
        other => panic!("expected TS Load, got {other:?}"),
    }
    rx.handle.shutdown().await;
}

/// A receiver-generated playlist is served for a native player too (ME-202):
/// with the stream proxy `Disabled` — the native desktop path, where sender
/// loads pass through untouched — a generated registration still binds the
/// proxy, serves its playlist locally with references rewritten, fetches the
/// byte source with only its registered allowlisted headers (a range seek
/// included), and is revoked when a sender cast replaces it. The upstream
/// test server sits on this host's LAN address because generated sources
/// must pass the cast host rule, which loopback never does; without a
/// routable local address the fetch half of this proof cannot run.
#[tokio::test]
async fn generated_playback_is_served_for_a_native_player_and_revoked_by_a_cast() {
    use castable_net::{GeneratedRejection, GeneratedSource};
    use std::net::IpAddr;
    use std::sync::{Arc, Mutex};

    let Some(lan) = castable_net::local_ip().filter(|ip| !ip.is_loopback() && !ip.is_unspecified()) else {
        return;
    };
    let IpAddr::V4(lan) = lan else { return };

    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = TcpListener::bind(("0.0.0.0", 0)).await.unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let recorded = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = upstream.accept().await {
            let recorded = recorded.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut request = Vec::new();
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            request.extend_from_slice(&buf[..n]);
                            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let text = String::from_utf8_lossy(&request).into_owned();
                recorded.lock().unwrap().push(text.clone());
                let body: &[u8] = b"0123456789ABCDEFGHIJ";
                let range = text
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("range:").map(|v| v.trim().to_owned()));
                let (head, slice): (String, &[u8]) = match range
                    .as_deref()
                    .and_then(|r| r.strip_prefix("bytes="))
                    .and_then(|r| r.split_once('-'))
                {
                    Some((start, end)) => {
                        let start: usize = start.parse().unwrap_or(0);
                        let end: usize =
                            if end.is_empty() { body.len() - 1 } else { end.parse().unwrap_or(body.len() - 1) };
                        let slice = &body[start..=end.min(body.len() - 1)];
                        (
                            format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes {start}-{}/{total}\r\nAccept-Ranges: bytes\r\n",
                                start + slice.len() - 1,
                                total = body.len()
                            ),
                            slice,
                        )
                    }
                    None => ("HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\n".to_owned(), body),
                };
                let _ = stream
                    .write_all(format!("{head}Content-Length: {}\r\nConnection: close\r\n\r\n", slice.len()).as_bytes())
                    .await;
                let _ = stream.write_all(slice).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    // No `stream_proxy` mode set: the native path. The listener still binds.
    let mut rx = castable_net::start(local_config()).await.unwrap();
    let proxy_addr = rx.stream_proxy_addr.expect("proxy binds for generated playback even when Disabled");
    let source = format!("http://{lan}:{upstream_port}/media.mp4");
    let playlist = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"{source}\",BYTERANGE=\"16@0\"\n#EXTINF:4.000,\n#EXT-X-BYTERANGE:4@10\n{source}\n#EXT-X-ENDLIST\n"
    );
    let url = rx
        .handle
        .activate_generated(
            &playlist,
            &[GeneratedSource {
                url: source.clone(),
                headers: vec![
                    ("Referer".into(), "https://example.com/watch".into()),
                    ("Cookie".into(), "secret=1".into()),
                    ("Authorization".into(), "Bearer secret".into()),
                ],
            }],
        )
        .await
        .unwrap();
    let path =
        url.strip_prefix(&format!("http://127.0.0.1:{}/", proxy_addr.port())).expect("loopback proxy URL").to_owned();

    // A loopback byte source is refused at the public seam, and the failed
    // registration leaves the live one serving.
    let loopback = format!("http://127.0.0.1:{upstream_port}/media.mp4");
    let rejected =
        rx.handle.activate_generated(&playlist, &[GeneratedSource { url: loopback, headers: Vec::new() }]).await;
    assert_eq!(rejected, Err(GeneratedRejection::UnfetchableSource));

    let served = http(proxy_addr, "GET", &format!("/{path}"), &[("Cookie", "player=1")], "").await;
    assert_eq!(served.status, 200, "{}", served.head);
    assert!(served.body.contains("URI=\"/p/"), "{}", served.body);
    assert!(!served.body.contains(&source), "source rewritten to a proxy path: {}", served.body);

    // The token's entry serves the source's bytes, seeked by range, with the
    // registered Referer upstream and neither registered nor player secrets.
    let seeked =
        http(proxy_addr, "GET", &format!("/{path}/0"), &[("Range", "bytes=10-13"), ("Cookie", "player=1")], "").await;
    assert_eq!(seeked.status, 206, "{}", seeked.head);
    assert_eq!(seeked.body, "ABCD");
    let seen = seen.lock().unwrap().join("\n").to_ascii_lowercase();
    assert!(seen.contains("referer: https://example.com/watch"), "{seen}");
    assert!(!seen.contains("cookie:"), "no cookie reaches upstream: {seen}");
    assert!(!seen.contains("authorization:"), "no authorization reaches upstream: {seen}");

    // A sender cast replaces the generated session and revokes its token;
    // under Disabled the cast itself reaches the player untouched.
    let set = avt(
        rx.http_addr,
        "SetAVTransportURI",
        "<CurrentURI>http://media.example.com/movie.mp4</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>",
    )
    .await;
    assert_eq!(set.status, 200, "{}", set.body);
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { media, .. } => assert_eq!(media.url, "http://media.example.com/movie.mp4"),
        other => panic!("expected Load, got {other:?}"),
    }
    let after = http(proxy_addr, "GET", &format!("/{path}"), &[], "").await;
    assert_eq!(after.status, 404, "{}", after.head);
    rx.handle.shutdown().await;
}

#[cfg(feature = "fcast")]
mod fcast {
    use super::*;
    use serde_json::json;

    const PLAY: u8 = 1;
    const PAUSE: u8 = 2;
    const RESUME: u8 = 3;
    const STOP: u8 = 4;
    const SEEK: u8 = 5;
    const PLAYBACK_UPDATE: u8 = 6;
    const VOLUME_UPDATE: u8 = 7;
    const SET_VOLUME: u8 = 8;
    const PLAYBACK_ERROR: u8 = 9;
    const SET_SPEED: u8 = 10;
    const VERSION: u8 = 11;
    const PING: u8 = 12;
    const PONG: u8 = 13;

    async fn start() -> (castable_net::Receiver, SocketAddr, tokio::task::JoinHandle<std::io::Result<()>>) {
        let receiver = castable_net::start(local_config()).await.unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(castable_net::fcast::serve(listener, receiver.handle.clone()));
        (receiver, addr, server)
    }

    async fn shutdown(receiver: castable_net::Receiver, server: tokio::task::JoinHandle<std::io::Result<()>>) {
        server.abort();
        receiver.handle.shutdown().await;
    }

    async fn send(stream: &mut TcpStream, opcode: u8, body: &str) {
        stream.write_u32_le((body.len() + 1) as u32).await.unwrap();
        stream.write_u8(opcode).await.unwrap();
        stream.write_all(body.as_bytes()).await.unwrap();
    }

    async fn packet(stream: &mut TcpStream) -> (u8, Vec<u8>) {
        let size = stream.read_u32_le().await.unwrap();
        let opcode = stream.read_u8().await.unwrap();
        let mut body = vec![0; size as usize - 1];
        stream.read_exact(&mut body).await.unwrap();
        (opcode, body)
    }

    async fn receive(stream: &mut TcpStream, expected: u8) -> serde_json::Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (opcode, body) = packet(stream).await;
                if opcode == expected {
                    return if body.is_empty() {
                        serde_json::Value::Null
                    } else {
                        serde_json::from_slice(&body).unwrap()
                    };
                }
            }
        })
        .await
        .expect("FCast response")
    }

    async fn expect_eof(stream: &mut TcpStream) {
        let mut body = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut body))
            .await
            .expect("FCast connection stayed open")
            .unwrap();
    }

    async fn receive_without_timeout(stream: &mut TcpStream, expected: u8) -> serde_json::Value {
        loop {
            let (opcode, body) = packet(stream).await;
            if opcode == expected {
                return if body.is_empty() { serde_json::Value::Null } else { serde_json::from_slice(&body).unwrap() };
            }
        }
    }

    async fn receive_on_clock(stream: &mut TcpStream, expected: u8) -> serde_json::Value {
        let mut waiting = Box::pin(receive_without_timeout(stream, expected));
        for _ in 0..120 {
            let ready = tokio::select! {
                biased;
                value = &mut waiting => Some(value),
                _ = tokio::task::yield_now() => None,
            };
            if let Some(value) = ready {
                return value;
            }
            tokio::time::advance(Duration::from_millis(100)).await;
        }
        panic!("FCast response did not arrive while the clock advanced");
    }

    async fn eof_on_clock(stream: &mut TcpStream) {
        let mut body = Vec::new();
        let mut waiting = Box::pin(stream.read_to_end(&mut body));
        for _ in 0..120 {
            let ready = tokio::select! {
                biased;
                result = &mut waiting => Some(result),
                _ = tokio::task::yield_now() => None,
            };
            if let Some(result) = ready {
                result.expect("FCast connection failed before EOF");
                return;
            }
            tokio::time::advance(Duration::from_millis(100)).await;
        }
        panic!("FCast connection stayed open while the clock advanced");
    }

    async fn play_sample(client: &mut TcpStream, receiver: &mut castable_net::Receiver, url: &str) -> Gen {
        let play = json!({ "container": "video/mp4", "url": url });
        send(client, PLAY, &play.to_string()).await;
        let PlayerCommand::Load { gen, .. } = next_command(&mut receiver.commands).await else {
            panic!("FCast must load through the shared player");
        };
        receiver.handle.player_event(PlayerEvent::Loaded { gen, duration: Some(Duration::from_secs(90)) });
        assert_eq!(next_command(&mut receiver.commands).await, PlayerCommand::Play);
        gen
    }

    #[tokio::test]
    async fn controls_the_shared_player_and_validates_input() {
        let (mut receiver, addr, server) = start().await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        assert_eq!(receive(&mut client, VERSION).await["version"], 2);

        for (opcode, body) in [
            (PLAY, r#"{"container":"video/mp4","url":"file:///sample.mp4"}"#),
            (PLAY, r#"{"container":"video/mp4","content":"not a URL"}"#),
            (PLAY, r#"{"container":"video/mp4","url":"https://media.example.com/sample.mp4","speed":2}"#),
            (
                PLAY,
                r#"{"container":"video/mp4","url":"https://media.example.com/sample.mp4","headers":{"Authorization":"example"}}"#,
            ),
            (PLAY, r#"{"container":"image/png","url":"https://media.example.com/sample.png"}"#),
            (PLAY, r#"{"container":"application/json","url":"https://media.example.com/playlist.json"}"#),
            (SET_SPEED, r#"{"speed":2}"#),
            (SET_VOLUME, r#"{"volume":-0.5}"#),
            (SEEK, "malformed"),
            (SEEK, r#"{"time":-1}"#),
        ] {
            send(&mut client, opcode, body).await;
            assert!(
                receive(&mut client, PLAYBACK_ERROR).await["message"].is_string(),
                "{opcode} {body} must be rejected"
            );
        }
        assert!(receiver.commands.try_recv().is_err());

        let url = "https://media.example.com/sample.mp4";
        let play = json!({
            "container": "video/mp4",
            "url": url,
            "time": 10,
            "speed": 1,
        });
        send(&mut client, PLAY, &play.to_string()).await;
        let PlayerCommand::Load { gen, media } = next_command(&mut receiver.commands).await else {
            panic!("FCast must load through the shared player");
        };
        assert_eq!(gen, Gen(1));
        assert_eq!(media.url, url);
        assert_eq!(media.mime.as_deref(), Some("video/mp4"));
        receiver.handle.player_event(PlayerEvent::Loaded { gen, duration: Some(Duration::from_secs(90)) });
        assert_eq!(next_command(&mut receiver.commands).await, PlayerCommand::Seek { to: Duration::from_secs(10) });
        assert_eq!(next_command(&mut receiver.commands).await, PlayerCommand::Play);

        let status = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = receive(&mut client, PLAYBACK_UPDATE).await;
                if status["state"] == 1 {
                    return status;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(status["time"], 10.0);
        assert_eq!(status["duration"], 90.0);
        assert_eq!(status["speed"], 1.0);

        send(&mut client, PAUSE, "").await;
        assert_eq!(next_command(&mut receiver.commands).await, PlayerCommand::Pause);
        send(&mut client, SEEK, r#"{"time":25}"#).await;
        assert_eq!(next_command(&mut receiver.commands).await, PlayerCommand::Seek { to: Duration::from_secs(25) });
        send(&mut client, STOP, "").await;
        assert_eq!(next_command(&mut receiver.commands).await, PlayerCommand::Stop);
        shutdown(receiver, server).await;
    }

    #[tokio::test]
    async fn plays_the_formats_dlna_plays() {
        let (mut receiver, addr, server) = start().await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        for (container, file, format) in [
            ("application/vnd.apple.mpegurl", "a", Some("hls")),
            ("video/mp4", "a.m3u8", Some("hls")),
            ("application/dash+xml", "a.mpd", Some("dash")),
            ("video/x-matroska", "a.mkv", Some("matroska")),
            ("video/webm", "a.webm", Some("webm")),
            ("video/mp2t", "a.ts", Some("mpegts")),
            ("audio/mpeg", "a.mp3", Some("mp3")),
            ("video/x-msvideo", "a.avi", None),
        ] {
            let url = format!("https://media.example.com/{file}");
            send(&mut client, PLAY, &json!({ "container": container, "url": url }).to_string()).await;
            let media = loop {
                if let PlayerCommand::Load { media, .. } = next_command(&mut receiver.commands).await {
                    break media;
                }
            };
            assert_eq!((media.url.as_str(), media.mime.as_deref()), (url.as_str(), Some(container)));
            assert_eq!(media.format(), format, "{container}");
        }
        shutdown(receiver, server).await;
    }

    #[tokio::test]
    async fn referer_and_user_agent_reach_the_player() {
        let (mut receiver, addr, server) = start().await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        let play = json!({
            "container": "video/mp4",
            "url": "https://media.example.com/sample.mp4",
            "headers": { "referer": "https://media.example.com/", "User-Agent": "Sample/1.0" },
        });
        send(&mut client, PLAY, &play.to_string()).await;
        let PlayerCommand::Load { media, .. } = next_command(&mut receiver.commands).await else {
            panic!("FCast must load through the shared player");
        };
        let headers: Vec<_> = media.headers.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        assert_eq!(headers, [("Referer", "https://media.example.com/"), ("User-Agent", "Sample/1.0")]);
        shutdown(receiver, server).await;
    }

    #[tokio::test]
    async fn volume_is_shared_by_every_sender() {
        let (mut receiver, addr, server) = start().await;
        let mut first = TcpStream::connect(addr).await.unwrap();
        let mut second = TcpStream::connect(addr).await.unwrap();
        assert!(receive(&mut first, VOLUME_UPDATE).await["volume"].is_number(), "a new sender learns the volume");
        receive(&mut second, VOLUME_UPDATE).await;

        for (asked, set) in [(0.25, 25), (1.5, 100)] {
            send(&mut first, SET_VOLUME, &json!({ "volume": asked }).to_string()).await;
            assert_eq!(next_command(&mut receiver.commands).await, PlayerCommand::SetVolume { volume: set });
            assert_eq!(receive(&mut second, VOLUME_UPDATE).await["volume"], f64::from(set) / 100.0);
        }
        shutdown(receiver, server).await;
    }

    #[tokio::test]
    async fn ownership_releases_to_communal_control_on_disconnect() {
        let (mut receiver, addr, server) = start().await;
        let mut owner = TcpStream::connect(addr).await.unwrap();
        assert_eq!(receive(&mut owner, VERSION).await["version"], 2);
        play_sample(&mut owner, &mut receiver, "https://media.example.com/reconnect.mp4").await;
        send(&mut owner, PAUSE, "").await;
        assert_eq!(next_command(&mut receiver.commands).await, PlayerCommand::Pause);

        // A concurrent second connection does not own the cast: control is refused.
        let mut other = TcpStream::connect(addr).await.unwrap();
        assert_eq!(receive(&mut other, VERSION).await["version"], 2);
        send(&mut other, RESUME, "").await;
        assert!(receive(&mut other, PLAYBACK_ERROR).await["message"].is_string());
        assert!(receiver.commands.try_recv().is_err(), "a concurrent connection must not control the owned cast");

        // The owner's disconnect releases ownership: the paused cast turns communal,
        // so the same foreign connection controls it now without loading again.
        drop(owner);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                send(&mut other, RESUME, "").await;
                tokio::select! {
                    command = receiver.commands.recv() => {
                        assert_eq!(command, Some(PlayerCommand::Play));
                        break;
                    }
                    error = receive_without_timeout(&mut other, PLAYBACK_ERROR) => {
                        assert_eq!(error["message"], "sender does not own the current cast");
                        tokio::task::yield_now().await;
                    }
                }
            }
        })
        .await
        .expect("owner disconnect releases the cast");

        let gen = play_sample(&mut other, &mut receiver, "https://media.example.com/reconnected-load.mp4").await;
        assert_eq!(gen, Gen(2));
        shutdown(receiver, server).await;
    }

    #[tokio::test]
    async fn a_dlna_load_takes_over_and_locks_the_stale_fcast_sender() {
        let (mut receiver, addr, server) = start().await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        assert_eq!(receive(&mut client, VERSION).await["version"], 2);
        play_sample(&mut client, &mut receiver, "https://media.example.com/fcast.mp4").await;

        let url = "https://media.example.com/dlna.mp4";
        let set = avt(receiver.http_addr, "SetAVTransportURI", &format!("<CurrentURI>{url}</CurrentURI>")).await;
        assert_eq!(set.status, 200);
        assert!(matches!(next_command(&mut receiver.commands).await, PlayerCommand::Load { gen: Gen(2), .. }));

        send(&mut client, PAUSE, "").await;
        assert!(receive(&mut client, PLAYBACK_ERROR).await["message"].is_string());
        assert!(receiver.commands.try_recv().is_err(), "a stale FCast connection must not control the DLNA cast");
        shutdown(receiver, server).await;
    }

    #[tokio::test]
    async fn invalid_frame_sizes_close_the_connection() {
        let (receiver, addr, server) = start().await;
        for size in [0, 32_001, u32::MAX] {
            let mut client = TcpStream::connect(addr).await.unwrap();
            assert_eq!(receive(&mut client, VERSION).await["version"], 2);
            client.write_u32_le(size).await.unwrap();
            expect_eof(&mut client).await;
        }
        shutdown(receiver, server).await;
    }

    #[tokio::test(start_paused = true)]
    async fn idle_connections_answer_ping_or_close() {
        let (receiver, addr, server) = start().await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        assert_eq!(receive(&mut client, VERSION).await["version"], 2);
        receive_on_clock(&mut client, PING).await;
        send(&mut client, PONG, "").await;
        receive_on_clock(&mut client, PING).await;
        eof_on_clock(&mut client).await;
        shutdown(receiver, server).await;
    }
}

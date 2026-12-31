//! End-to-end acceptance for enhanced page-link playback (ME-203).
//!
//! A fake extractor emits canned JSON for made-up page links; a loopback test
//! server stands in for a CDN. The actor turns the page link into a generated
//! byte-range HLS playlist served through the stream proxy, and every failure
//! falls back to the sender's original load untouched.

use castable_net::enhance::ExtractFuture;
use castable_net::{
    Config, EnhanceConfig, EnhanceError, Extraction, Extractor, Gen, PlayerCapabilities, PlayerCommand,
};
use serde_json::json;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

struct HttpResponse {
    status: u16,
    head: String,
    body: Vec<u8>,
}

async fn http(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> HttpResponse {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    req += "\r\n";
    req += body;
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("HTTP head");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    HttpResponse { status, head, body }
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

async fn cast(addr: SocketAddr, url: &str) -> HttpResponse {
    avt(addr, "SetAVTransportURI", &format!("<CurrentURI>{url}</CurrentURI><CurrentURIMetaData></CurrentURIMetaData>"))
        .await
}

async fn next_command(rx: &mut tokio::sync::mpsc::UnboundedReceiver<PlayerCommand>) -> PlayerCommand {
    tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("no command").unwrap()
}

fn local_config() -> Config {
    Config {
        http: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        ssdp: castable_net::SsdpMode::Disabled,
        ..Config::named("Test receiver")
    }
}

fn enhanced_config(extractor: Arc<dyn Extractor>, timeout: Duration) -> Config {
    let mut config = local_config();
    let mut enhance = EnhanceConfig::new(extractor, PlayerCapabilities::default());
    enhance.timeout = timeout;
    config.enhance = Some(enhance);
    config
}

/// This host's LAN address: generated sources must pass the cast host rule,
/// which loopback never does. Without a routable local address the proof
/// cannot run.
fn lan_ipv4() -> Option<Ipv4Addr> {
    match castable_net::local_ip().filter(|ip| !ip.is_loopback() && !ip.is_unspecified()) {
        Some(IpAddr::V4(ip)) => Some(ip),
        _ => None,
    }
}

/// One minimal fragmented-MP4 stream: ftyp, a 64-byte moov, a version-1 sidx
/// describing one 100-byte fragment, then that fragment. Total length 244.
fn indexed_stream(fill: u8) -> Vec<u8> {
    let bx = |typ: &[u8; 4], payload: &[u8]| {
        let mut out = (payload.len() as u32 + 8).to_be_bytes().to_vec();
        out.extend_from_slice(typ);
        out.extend_from_slice(payload);
        out
    };
    let mut sidx = vec![1, 0, 0, 0];
    sidx.extend_from_slice(&1u32.to_be_bytes());
    sidx.extend_from_slice(&16000u32.to_be_bytes());
    sidx.extend_from_slice(&0u64.to_be_bytes());
    sidx.extend_from_slice(&0u64.to_be_bytes());
    sidx.extend_from_slice(&[0, 0]);
    sidx.extend_from_slice(&1u16.to_be_bytes());
    sidx.extend_from_slice(&100u32.to_be_bytes());
    sidx.extend_from_slice(&8000u32.to_be_bytes());
    sidx.extend_from_slice(&0u32.to_be_bytes());
    let mut head = bx(b"ftyp", b"isom\0\0\0\0isom");
    head.extend_from_slice(&bx(b"moov", &[7u8; 64]));
    head.extend_from_slice(&bx(b"sidx", &sidx));
    assert_eq!(head.len(), 144);
    head.extend_from_slice(&[fill; 100]);
    head
}

/// A stream head claiming more fragments than a proxy playlist may hold:
/// 65535 one-byte references make the generated media playlist exceed the
/// proxy's 2 MiB playlist bound, so registration rejects it.
fn oversized_index_stream() -> Vec<u8> {
    let bx = |typ: &[u8; 4], payload: &[u8]| {
        let mut out = (payload.len() as u32 + 8).to_be_bytes().to_vec();
        out.extend_from_slice(typ);
        out.extend_from_slice(payload);
        out
    };
    let count = u16::MAX;
    let mut sidx = vec![1, 0, 0, 0];
    sidx.extend_from_slice(&1u32.to_be_bytes());
    sidx.extend_from_slice(&16000u32.to_be_bytes());
    sidx.extend_from_slice(&0u64.to_be_bytes());
    sidx.extend_from_slice(&0u64.to_be_bytes());
    sidx.extend_from_slice(&[0, 0]);
    sidx.extend_from_slice(&count.to_be_bytes());
    for _ in 0..count {
        sidx.extend_from_slice(&1u32.to_be_bytes());
        sidx.extend_from_slice(&8000u32.to_be_bytes());
        sidx.extend_from_slice(&0u32.to_be_bytes());
    }
    let mut head = bx(b"ftyp", b"isom\0\0\0\0isom");
    head.extend_from_slice(&bx(b"moov", &[7u8; 64]));
    head.extend_from_slice(&bx(b"sidx", &sidx));
    head
}

/// The `/unindexed` payload: an `ftyp` box header around a text body — real
/// enough for the head sniff to call it MP4-family, with no `sidx` anywhere.
const UNINDEXED: &[u8] = b"\x00\x00\x00\x18ftypisom\x00\x00\x00\x00isomthis is not an indexed stream";

struct Upstream {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
}

/// Local media server on every interface: honours a byte range, returns 404
/// for `/missing`, and serves a small unindexed body for `/unindexed`.
async fn start_upstream(body: Vec<u8>) -> Upstream {
    let listener = TcpListener::bind(("0.0.0.0", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let body = Arc::new(body);
    let recorded = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let recorded = recorded.clone();
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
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
                let path = text.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or("");
                if path.starts_with("/missing") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    let _ = stream.shutdown().await;
                    return;
                }
                if path.starts_with("/redirect") {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: /media.mp4\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                    return;
                }
                if path.ends_with(".m3u8") {
                    let playlist = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\n/media.mp4\n#EXT-X-ENDLIST\n";
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        playlist.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(playlist).await;
                    let _ = stream.shutdown().await;
                    return;
                }
                let payload: &[u8] = if path.starts_with("/unindexed") { UNINDEXED } else { &body };
                let lower = text.to_ascii_lowercase();
                let range = lower
                    .lines()
                    .find_map(|line| line.strip_prefix("range:").map(|v| v.trim().to_owned()))
                    .and_then(|value| {
                        let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
                        let start: usize = start.parse().ok()?;
                        let end: usize =
                            end.parse().ok().unwrap_or(payload.len().saturating_sub(1)).min(payload.len() - 1);
                        Some((start, end))
                    });
                let (extra, slice) = match range {
                    Some((start, end)) if start < payload.len() => {
                        let end = end.min(payload.len() - 1);
                        let extra =
                            format!("206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\n", payload.len());
                        (extra, &payload[start..=end])
                    }
                    Some(_) => {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        let _ = stream.shutdown().await;
                        return;
                    }
                    None => ("200 OK\r\n".to_owned(), payload),
                };
                let head = format!(
                    "HTTP/1.1 {}Content-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    extra,
                    slice.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(slice).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Upstream { addr, seen }
}

/// A fake extractor whose answer is canned JSON decoded by the real parser.
struct JsonExtractor {
    json: Vec<u8>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Extractor for JsonExtractor {
    fn extract<'a>(&'a self, url: &'a str) -> ExtractFuture<'a> {
        self.seen.lock().unwrap().push(url.to_owned());
        let json = self.json.clone();
        Box::pin(async move { Extraction::parse(&json) })
    }
}

struct FailingExtractor(EnhanceError);

impl Extractor for FailingExtractor {
    fn extract<'a>(&'a self, _url: &'a str) -> ExtractFuture<'a> {
        let error = self.0;
        Box::pin(async move { Err(error) })
    }
}

struct PanicExtractor;

impl Extractor for PanicExtractor {
    fn extract<'a>(&'a self, _url: &'a str) -> ExtractFuture<'a> {
        Box::pin(async { panic!("fake extractor panic") })
    }
}

struct PendingExtractor;

impl Extractor for PendingExtractor {
    fn extract<'a>(&'a self, _url: &'a str) -> ExtractFuture<'a> {
        Box::pin(std::future::pending())
    }
}

/// A fake extractor that reports when it was asked and waits until released.
struct GatedExtractor {
    json: Vec<u8>,
    started: Arc<Semaphore>,
    gate: Arc<Semaphore>,
}

impl Extractor for GatedExtractor {
    fn extract<'a>(&'a self, _url: &'a str) -> ExtractFuture<'a> {
        Box::pin(async move {
            self.started.add_permits(1);
            let _permit = self.gate.acquire().await.map_err(|_| EnhanceError::ExtractorFailed)?;
            Extraction::parse(&self.json)
        })
    }
}

fn format_json(url: &str, video: &str, audio: &str, height: u32, tbr: f64) -> serde_json::Value {
    json!({
        "url": url,
        "vcodec": video,
        "acodec": audio,
        "width": height * 16 / 9,
        "height": height,
        "tbr": tbr,
        "ext": "mp4",
        "http_headers": {
            "Referer": "https://media.example.com/watch",
            "Cookie": "secret=1"
        }
    })
}

fn canned(title: &str, formats: Vec<serde_json::Value>) -> Vec<u8> {
    serde_json::to_vec(&json!({ "title": title, "formats": formats })).unwrap()
}

/// An extractor entry for an HLS variant: `m3u8` delivery, same header shape
/// as `format_json`.
fn hls_format_json(url: &str, video: &str, height: u32, tbr: f64) -> serde_json::Value {
    json!({
        "url": url,
        "protocol": "m3u8_native",
        "vcodec": video,
        "acodec": "mp4a.40.2",
        "width": height * 16 / 9,
        "height": height,
        "tbr": tbr,
        "ext": "mp4",
        "http_headers": {
            "Referer": "https://media.example.com/watch",
            "Cookie": "secret=1"
        }
    })
}

#[tokio::test]
async fn a_page_link_load_becomes_a_byte_range_playlist_served_through_the_proxy() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0xAB)).await;
    let media_url = format!("http://{lan}:{}/media.mp4", upstream.addr.port());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let extractor = Arc::new(JsonExtractor {
        json: canned("Enhanced Sample", vec![format_json(&media_url, "avc1.640028", "mp4a.40.2", 1080, 2000.0)]),
        seen: seen.clone(),
    });
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_secs(5))).await.unwrap();
    let proxy_addr = rx.stream_proxy_addr.expect("proxy binds on desktop");
    let page = "http://media.example.com/watch/episode";

    let reply = cast(rx.http_addr, page).await;
    assert_eq!(reply.status, 200, "{}", reply.head);

    // The old media is silenced first (its replacement is being extracted),
    // then the enhanced loopback load replaces the sender's page link.
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let media = match next_command(&mut rx.commands).await {
        PlayerCommand::Load { gen, media } => {
            assert_eq!(gen, Gen(1));
            media
        }
        other => panic!("expected Load, got {other:?}"),
    };
    assert_eq!(*seen.lock().unwrap(), vec![page.to_owned()]);
    let origin = format!("http://127.0.0.1:{}", proxy_addr.port());
    assert!(media.url.starts_with(&format!("{origin}/p/")), "not the loopback proxy URL: {}", media.url);
    assert_eq!(media.mime.as_deref(), Some("application/vnd.apple.mpegurl"));
    assert_eq!(media.title.as_deref(), Some("Enhanced Sample"));

    // The loopback playlist is the generated byte-range HLS document, with
    // its source rewritten to a proxy path.
    let path = media.url.strip_prefix(&origin).unwrap().to_owned();
    let token = path.split('/').nth(2).unwrap().to_owned();
    let playlist = http(proxy_addr, "GET", &path, &[], "").await;
    assert_eq!(playlist.status, 200, "{}", playlist.head);
    let text = String::from_utf8(playlist.body).unwrap();
    assert!(text.contains("#EXTM3U"), "{text}");
    assert!(text.contains("#EXT-X-MAP:URI=\"/p/"), "{text}");
    assert!(text.contains("#EXT-X-BYTERANGE:100@144"), "{text}");
    assert!(text.contains("#EXT-X-ENDLIST"), "{text}");
    assert!(!text.contains(&media_url), "source URL was not rewritten: {text}");

    // Fetching the indexed fragment through the proxy reaches upstream with
    // the range and the extractor's allowlisted Referer only.
    let fragment =
        http(proxy_addr, "GET", &format!("/p/{token}/0"), &[("Range", "bytes=144-243"), ("Cookie", "player=1")], "")
            .await;
    assert_eq!(fragment.status, 206, "{}", fragment.head);
    assert_eq!(fragment.body, vec![0xAB; 100]);
    let upstream_requests = upstream.seen.lock().unwrap().join("\n").to_ascii_lowercase();
    assert!(upstream_requests.contains("range: bytes=144-243"), "{upstream_requests}");
    assert!(upstream_requests.contains("accept-encoding: identity"), "{upstream_requests}");
    assert!(!upstream_requests.contains("accept-encoding: gzip"), "{upstream_requests}");
    assert!(upstream_requests.contains("referer: https://media.example.com/watch"), "{upstream_requests}");
    assert!(!upstream_requests.contains("cookie:"), "cookie reached upstream: {upstream_requests}");
    assert!(!upstream_requests.contains("secret=1"), "extractor cookie reached upstream: {upstream_requests}");

    rx.handle.shutdown().await;
}

#[tokio::test]
async fn a_redirecting_stream_head_is_followed_to_the_indexed_bytes() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0x72)).await;
    let media_url = format!("http://{lan}:{}/redirect.mp4", upstream.addr.port());
    let extractor = Arc::new(JsonExtractor {
        json: canned("Redirected Sample", vec![format_json(&media_url, "avc1.640028", "mp4a.40.2", 1080, 2000.0)]),
        seen: Arc::new(Mutex::new(Vec::new())),
    });
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_secs(5))).await.unwrap();
    let proxy_addr = rx.stream_proxy_addr.expect("proxy binds on desktop");
    let page = "http://media.example.com/watch/redirect";
    assert_eq!(cast(rx.http_addr, page).await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let media = match next_command(&mut rx.commands).await {
        PlayerCommand::Load { media, .. } => media,
        other => panic!("expected Load, got {other:?}"),
    };

    let origin = format!("http://127.0.0.1:{}", proxy_addr.port());
    assert!(media.url.starts_with(&format!("{origin}/p/")), "redirecting stream fell back: {}", media.url);
    assert!(upstream.seen.lock().unwrap().iter().any(|request| request.starts_with("GET /media.mp4 ")));

    rx.handle.shutdown().await;
}

#[tokio::test]
async fn a_leniently_accepted_url_is_encoded_before_playlist_generation() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0x5A)).await;
    // reqwest accepts this spelling and percent-encodes the quote when it
    // fetches; the generated playlist must use that encoded URL, not the raw
    // extractor string that would terminate the URI attribute early.
    let media_url = format!("http://{lan}:{}/stream\"x.mp4", upstream.addr.port());
    let extractor = Arc::new(JsonExtractor {
        json: canned("Encoded Sample", vec![format_json(&media_url, "avc1.640028", "mp4a.40.2", 1080, 2000.0)]),
        seen: Arc::new(Mutex::new(Vec::new())),
    });
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_secs(5))).await.unwrap();
    let proxy_addr = rx.stream_proxy_addr.expect("proxy binds on desktop");
    assert_eq!(cast(rx.http_addr, "http://media.example.com/watch/encoded").await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let media = match next_command(&mut rx.commands).await {
        PlayerCommand::Load { media, .. } => media,
        other => panic!("expected Load, got {other:?}"),
    };
    let origin = format!("http://127.0.0.1:{}", proxy_addr.port());
    let path = media.url.strip_prefix(&origin).unwrap().to_owned();
    let token = path.split('/').nth(2).unwrap().to_owned();

    let playlist = http(proxy_addr, "GET", &path, &[], "").await;
    assert_eq!(playlist.status, 200, "{}", playlist.head);
    let text = String::from_utf8(playlist.body).unwrap();
    assert!(
        text.contains(&format!("#EXT-X-MAP:URI=\"/p/{token}/0\",BYTERANGE=\"92@0\"")),
        "map URI was not rewritten as one attribute: {text}"
    );

    rx.handle.shutdown().await;
}

#[tokio::test]
async fn split_streams_are_served_as_a_multivariant_playlist_with_generated_sub_playlists() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0xCD)).await;
    let port = upstream.addr.port();
    let video_url = format!("http://{lan}:{port}/video.mp4");
    let audio_url = format!("http://{lan}:{port}/audio.mp4");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let extractor = Arc::new(JsonExtractor {
        json: canned(
            "Split Sample",
            vec![
                format_json(&video_url, "avc1.640028", "none", 1080, 2000.0),
                format_json(&audio_url, "none", "mp4a.40.2", 0, 128.0),
            ],
        ),
        seen,
    });
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_secs(5))).await.unwrap();
    let proxy_addr = rx.stream_proxy_addr.unwrap();
    assert_eq!(cast(rx.http_addr, "http://media.example.com/watch/split").await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let media = match next_command(&mut rx.commands).await {
        PlayerCommand::Load { media, .. } => media,
        other => panic!("expected Load, got {other:?}"),
    };
    let origin = format!("http://127.0.0.1:{}", proxy_addr.port());
    let path = media.url.strip_prefix(&origin).unwrap().to_owned();
    let token = path.split('/').nth(2).unwrap().to_owned();

    // Main multivariant playlist: both generated.invalid sub-playlists are
    // rewritten to local proxy entries.
    let main = http(proxy_addr, "GET", &path, &[], "").await;
    assert_eq!(main.status, 200, "{}", main.head);
    let main = String::from_utf8(main.body).unwrap();
    assert!(main.contains("#EXT-X-STREAM-INF:"), "{main}");
    assert!(main.contains(&format!("URI=\"/p/{token}/1\"")), "audio sub-playlist rewritten: {main}");
    assert!(main.contains(&format!("\n/p/{token}/0\n")), "video sub-playlist rewritten: {main}");
    assert!(!main.contains("generated.invalid"), "{main}");

    // The video sub-playlist is served locally and points at its source's
    // byte path (the first source registered after the two generated docs).
    let video = http(proxy_addr, "GET", &format!("/p/{token}/0"), &[], "").await;
    assert_eq!(video.status, 200, "{}", video.head);
    let video = String::from_utf8(video.body).unwrap();
    assert!(video.contains("#EXT-X-BYTERANGE:100@144"), "{video}");
    assert!(video.contains(&format!("/p/{token}/2")), "{video}");
    assert!(!video.contains(&video_url), "{video}");

    // Its bytes come through the same proxy entry, range-seeked upstream.
    let fragment = http(proxy_addr, "GET", &format!("/p/{token}/2"), &[("Range", "bytes=144-243")], "").await;
    assert_eq!(fragment.status, 206, "{}", fragment.head);
    assert_eq!(fragment.body, vec![0xCD; 100]);
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn an_unindexed_stream_plays_as_a_plain_file_through_the_proxy() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0xAB)).await;
    let media_url = format!("http://{lan}:{}/unindexed.mp4", upstream.addr.port());
    let extractor = Arc::new(JsonExtractor {
        json: canned("Unindexed Sample", vec![format_json(&media_url, "avc1.640028", "mp4a.40.2", 1080, 2000.0)]),
        seen: Arc::new(Mutex::new(Vec::new())),
    });
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_secs(5))).await.unwrap();
    let proxy_addr = rx.stream_proxy_addr.expect("proxy binds on desktop");
    assert_eq!(cast(rx.http_addr, "http://media.example.com/watch/plain").await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let media = match next_command(&mut rx.commands).await {
        PlayerCommand::Load { media, .. } => media,
        other => panic!("expected Load, got {other:?}"),
    };

    // No generated playlist: the loopback URL is an ordinary upstream
    // session, and the played MIME is the file's container, not HLS.
    let origin = format!("http://127.0.0.1:{}", proxy_addr.port());
    assert!(media.url.starts_with(&format!("{origin}/p/")), "not the loopback proxy URL: {}", media.url);
    assert_eq!(media.mime.as_deref(), Some("video/mp4"));
    assert_eq!(media.title.as_deref(), Some("Unindexed Sample"));

    // The player fetches the file itself; the proxy passes it through with
    // the extractor's allowlisted Referer and no cookie.
    let path = media.url.strip_prefix(&origin).unwrap().to_owned();
    let body = http(proxy_addr, "GET", &path, &[], "").await;
    assert_eq!(body.status, 200, "{}", body.head);
    assert_eq!(body.body.as_slice(), UNINDEXED);
    let upstream_requests = upstream.seen.lock().unwrap().join("\n").to_ascii_lowercase();
    assert!(upstream_requests.contains("referer: https://media.example.com/watch"), "{upstream_requests}");
    assert!(!upstream_requests.contains("cookie:"), "cookie reached upstream: {upstream_requests}");

    rx.handle.shutdown().await;
}

#[tokio::test]
async fn an_hls_manifest_plays_through_the_proxy_playlist_rewrite() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0xAB)).await;
    let manifest_url = format!("http://{lan}:{}/master.m3u8", upstream.addr.port());
    let extractor = Arc::new(JsonExtractor {
        json: canned("HLS Sample", vec![hls_format_json(&manifest_url, "avc1.640028", 1080, 2000.0)]),
        seen: Arc::new(Mutex::new(Vec::new())),
    });
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_secs(5))).await.unwrap();
    let proxy_addr = rx.stream_proxy_addr.expect("proxy binds on desktop");
    assert_eq!(cast(rx.http_addr, "http://media.example.com/watch/hls").await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let media = match next_command(&mut rx.commands).await {
        PlayerCommand::Load { media, .. } => media,
        other => panic!("expected Load, got {other:?}"),
    };

    // The upstream manifest becomes an ordinary proxy session: playlist MIME,
    // extractor title, loopback URL.
    let origin = format!("http://127.0.0.1:{}", proxy_addr.port());
    assert!(media.url.starts_with(&format!("{origin}/p/")), "not the loopback proxy URL: {}", media.url);
    assert_eq!(media.mime.as_deref(), Some("application/vnd.apple.mpegurl"));
    assert_eq!(media.title.as_deref(), Some("HLS Sample"));

    // The playlist the player fetches is the upstream's, rewritten to proxy
    // paths — the same treatment a directly-cast .m3u8 gets.
    let path = media.url.strip_prefix(&origin).unwrap().to_owned();
    let token = path.split('/').nth(2).unwrap().to_owned();
    let playlist = http(proxy_addr, "GET", &path, &[], "").await;
    assert_eq!(playlist.status, 200, "{}", playlist.head);
    let text = String::from_utf8(playlist.body).unwrap();
    assert!(text.contains("#EXTM3U"), "{text}");
    assert!(text.contains(&format!("/p/{token}/0")), "segment not rewritten: {text}");
    assert!(!text.contains("/media.mp4"), "upstream URL leaked: {text}");

    // Its segment resolves through the proxy to the upstream bytes.
    let segment = http(proxy_addr, "GET", &format!("/p/{token}/0"), &[], "").await;
    assert_eq!(segment.status, 200, "{}", segment.head);
    assert_eq!(segment.body, indexed_stream(0xAB));
    let upstream_requests = upstream.seen.lock().unwrap().join("\n").to_ascii_lowercase();
    assert!(upstream_requests.contains("referer: https://media.example.com/watch"), "{upstream_requests}");
    assert!(!upstream_requests.contains("cookie:"), "cookie reached upstream: {upstream_requests}");

    rx.handle.shutdown().await;
}

/// The original descriptor a page link produces with enhancement disabled:
/// every fallback must forward exactly this load.
async fn baseline_page_load(page: &str) -> castable_net::MediaDescriptor {
    let mut rx = castable_net::start(local_config()).await.unwrap();
    assert_eq!(cast(rx.http_addr, page).await.status, 200);
    let media = match next_command(&mut rx.commands).await {
        PlayerCommand::Load { gen, media } => {
            assert_eq!(gen, Gen(1));
            media
        }
        other => panic!("expected Load, got {other:?}"),
    };
    rx.handle.shutdown().await;
    media
}

#[tokio::test]
async fn every_enhancement_failure_falls_back_to_the_original_load_untouched() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0xAB)).await;
    let port = upstream.addr.port();
    let page = "http://media.example.com/watch/episode";
    let baseline = baseline_page_load(page).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let cases: Vec<(&str, Arc<dyn Extractor>, Duration)> = vec![
        (
            "extractor unavailable",
            Arc::new(FailingExtractor(EnhanceError::ExtractorUnavailable)),
            Duration::from_secs(5),
        ),
        ("extractor failed", Arc::new(FailingExtractor(EnhanceError::ExtractorFailed)), Duration::from_secs(5)),
        ("extractor panics", Arc::new(PanicExtractor), Duration::from_secs(5)),
        (
            "extractor output not JSON",
            Arc::new(JsonExtractor { json: b"not json".to_vec(), seen: seen.clone() }),
            Duration::from_secs(5),
        ),
        (
            "no usable format",
            Arc::new(JsonExtractor { json: canned("Nothing", vec![]), seen: seen.clone() }),
            Duration::from_secs(5),
        ),
        (
            "format fetch fails",
            Arc::new(JsonExtractor {
                json: canned(
                    "Missing",
                    vec![format_json(&format!("http://{lan}:{port}/missing.mp4"), "avc1", "mp4a", 1080, 1.0)],
                ),
                seen: seen.clone(),
            }),
            Duration::from_secs(5),
        ),
        ("extractor never answers", Arc::new(PendingExtractor), Duration::from_millis(50)),
    ];
    for (name, extractor, timeout) in cases {
        let mut rx = castable_net::start(enhanced_config(extractor, timeout)).await.unwrap();
        assert_eq!(cast(rx.http_addr, page).await.status, 200, "{name}");
        assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop, "{name}: old media stopped");
        match next_command(&mut rx.commands).await {
            PlayerCommand::Load { gen, media } => {
                assert_eq!(gen, Gen(1), "{name}");
                assert_eq!(media, baseline, "{name}: fallback load changed");
            }
            other => panic!("{name}: expected the original Load, got {other:?}"),
        }
        // Nothing follows the fallback load.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.commands.recv()).await.is_err(),
            "{name}: unexpected extra command"
        );
        rx.handle.shutdown().await;
    }
    // Each canned-JSON extractor saw the page link it answered for.
    assert!(!seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_rejected_generated_playlist_falls_back_to_the_original_load() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(oversized_index_stream()).await;
    let page = "http://media.example.com/watch/long";
    let baseline = baseline_page_load(page).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let extractor = Arc::new(JsonExtractor {
        json: canned(
            "Too Many Fragments",
            vec![format_json(
                &format!("http://{lan}:{}/bulk.mp4", upstream.addr.port()),
                "avc1.640028",
                "mp4a.40.2",
                1080,
                2000.0,
            )],
        ),
        seen,
    });
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_secs(5))).await.unwrap();
    assert_eq!(cast(rx.http_addr, page).await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { gen, media } => {
            assert_eq!(gen, Gen(1));
            assert_eq!(media, baseline);
        }
        other => panic!("expected the original Load, got {other:?}"),
    }
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn an_extractor_timeout_falls_back_to_the_original_load() {
    let page = "http://media.example.com/watch/slow";
    let baseline = baseline_page_load(page).await;
    let mut rx =
        castable_net::start(enhanced_config(Arc::new(PendingExtractor), Duration::from_millis(50))).await.unwrap();
    assert_eq!(cast(rx.http_addr, page).await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { gen, media } => {
            assert_eq!(gen, Gen(1));
            assert_eq!(media, baseline);
        }
        other => panic!("expected the original Load, got {other:?}"),
    }
    rx.handle.shutdown().await;
}

/// A server that accepts and then never answers, standing in for a stalled CDN.
async fn start_silent_upstream() -> u16 {
    let listener = TcpListener::bind(("0.0.0.0", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _stream = stream;
                std::future::pending::<()>().await;
            });
        }
    });
    port
}

#[tokio::test]
async fn a_stalled_stream_head_times_out_the_whole_enhancement() {
    let Some(lan) = lan_ipv4() else { return };
    let port = start_silent_upstream().await;
    let page = "http://media.example.com/watch/stalled";
    let baseline = baseline_page_load(page).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let extractor = Arc::new(JsonExtractor {
        json: canned(
            "Stalled",
            vec![format_json(&format!("http://{lan}:{port}/media.mp4"), "avc1.640028", "mp4a.40.2", 1080, 2000.0)],
        ),
        seen,
    });
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_millis(50))).await.unwrap();
    assert_eq!(cast(rx.http_addr, page).await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { gen, media } => {
            assert_eq!(gen, Gen(1));
            assert_eq!(media, baseline, "a stalled CDN must not hold the original load hostage");
        }
        other => panic!("expected the original Load, got {other:?}"),
    }
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn stop_while_enhancement_is_pending_drops_the_late_answer() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0xAB)).await;
    let json = canned(
        "Late",
        vec![format_json(
            &format!("http://{lan}:{}/media.mp4", upstream.addr.port()),
            "avc1.640028",
            "mp4a.40.2",
            1080,
            2000.0,
        )],
    );
    let started = Arc::new(Semaphore::new(0));
    let gate = Arc::new(Semaphore::new(0));
    let extractor = Arc::new(GatedExtractor { json, started: started.clone(), gate: gate.clone() });
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_secs(5))).await.unwrap();
    assert_eq!(cast(rx.http_addr, "http://media.example.com/watch/gated").await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let _started = tokio::time::timeout(Duration::from_secs(2), started.acquire()).await.unwrap().unwrap();

    // Nothing is loaded while the extractor runs.
    assert!(tokio::time::timeout(Duration::from_millis(100), rx.commands.recv()).await.is_err());

    // Stop cancels the withheld load; its answer arriving later is ignored.
    assert_eq!(avt(rx.http_addr, "Stop", "").await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Close);
    gate.add_permits(1);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), rx.commands.recv()).await.is_err(),
        "a stopped cast must not load late"
    );
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn a_new_load_cancels_a_pending_enhancement() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0xAB)).await;
    let json = canned(
        "Stale",
        vec![format_json(
            &format!("http://{lan}:{}/media.mp4", upstream.addr.port()),
            "avc1.640028",
            "mp4a.40.2",
            1080,
            2000.0,
        )],
    );
    let started = Arc::new(Semaphore::new(0));
    let gate = Arc::new(Semaphore::new(0));
    let extractor = Arc::new(GatedExtractor { json, started: started.clone(), gate: gate.clone() });
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_secs(5))).await.unwrap();
    assert_eq!(cast(rx.http_addr, "http://media.example.com/watch/old").await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let _started = tokio::time::timeout(Duration::from_secs(2), started.acquire()).await.unwrap().unwrap();

    // A replacement direct file loads immediately and cancels the old attempt.
    let direct = "http://media.example.com/movie.mp4";
    assert_eq!(cast(rx.http_addr, direct).await.status, 200);
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { gen, media } => {
            assert_eq!(gen, Gen(2));
            assert_eq!(media.url, direct);
        }
        other => panic!("expected direct Load, got {other:?}"),
    }
    gate.add_permits(1);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), rx.commands.recv()).await.is_err(),
        "the replaced cast's enhancement must not load"
    );
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn stopping_a_pending_enhancement_aborts_its_task() {
    struct DropGuard(Arc<AtomicUsize>);
    impl Drop for DropGuard {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct StuckExtractor {
        started: Arc<Semaphore>,
        dropped: Arc<AtomicUsize>,
    }
    impl Extractor for StuckExtractor {
        fn extract<'a>(&'a self, _url: &'a str) -> ExtractFuture<'a> {
            Box::pin(async move {
                let _guard = DropGuard(self.dropped.clone());
                self.started.add_permits(1);
                std::future::pending::<Result<Extraction, EnhanceError>>().await
            })
        }
    }

    let started = Arc::new(Semaphore::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let extractor = Arc::new(StuckExtractor { started: started.clone(), dropped: dropped.clone() });
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_secs(5))).await.unwrap();
    assert_eq!(cast(rx.http_addr, "http://media.example.com/watch/stuck").await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let _started = tokio::time::timeout(Duration::from_secs(2), started.acquire()).await.unwrap().unwrap();

    assert_eq!(avt(rx.http_addr, "Stop", "").await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    for _ in 0..100 {
        if dropped.load(Ordering::SeqCst) != 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(dropped.load(Ordering::SeqCst), 1, "the pending extraction was not aborted");
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn enhancement_is_invisible_when_unconfigured_and_never_touches_direct_files() {
    let extractor_calls = Arc::new(AtomicUsize::new(0));
    struct CountingExtractor(Arc<AtomicUsize>);
    impl Extractor for CountingExtractor {
        fn extract<'a>(&'a self, _url: &'a str) -> ExtractFuture<'a> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(EnhanceError::ExtractorUnavailable) })
        }
    }

    // No enhance config: a page link loads straight through, no Stop first.
    let page = "http://media.example.com/watch/episode";
    let baseline = baseline_page_load(page).await;
    let mut rx = castable_net::start(local_config()).await.unwrap();
    assert_eq!(cast(rx.http_addr, page).await.status, 200);
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { gen, media } => {
            assert_eq!(gen, Gen(1));
            assert_eq!(media, baseline);
        }
        other => panic!("expected direct Load, got {other:?}"),
    }
    rx.handle.shutdown().await;

    // Enhance configured: an explicit direct file is never probed.
    let extractor = Arc::new(CountingExtractor(extractor_calls.clone()));
    let mut rx = castable_net::start(enhanced_config(extractor, Duration::from_secs(5))).await.unwrap();
    let direct = "http://media.example.com/movie.mp4";
    assert_eq!(cast(rx.http_addr, direct).await.status, 200);
    match next_command(&mut rx.commands).await {
        PlayerCommand::Load { gen, media } => {
            assert_eq!(gen, Gen(1));
            assert_eq!(media.url, direct);
        }
        other => panic!("expected direct Load, got {other:?}"),
    }
    assert_eq!(extractor_calls.load(Ordering::SeqCst), 0, "a direct file URL was sent to the extractor");
    rx.handle.shutdown().await;
}

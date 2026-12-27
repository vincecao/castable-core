//! End-to-end acceptance for the ingestion endpoint (ME-204): a phone shares
//! a video page link over `POST /cast` — bare, or as the extraction JSON it
//! produced itself — and the receiver plays it. A phone-supplied extraction
//! enhances even a receiver with no extractor of its own; a share with
//! nothing on offer plays exactly as the same cast always did, and a web
//! page still cannot reach the endpoint.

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

async fn share(addr: SocketAddr, body: &str) -> HttpResponse {
    http(addr, "POST", "/cast", &[], body).await
}

async fn next_command(rx: &mut tokio::sync::mpsc::UnboundedReceiver<PlayerCommand>) -> PlayerCommand {
    tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("no command").unwrap()
}

async fn next_load(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<PlayerCommand>,
) -> (Gen, castable_net::MediaDescriptor) {
    match next_command(rx).await {
        PlayerCommand::Load { gen, media } => (gen, media),
        other => panic!("expected Load, got {other:?}"),
    }
}

fn local_config() -> Config {
    Config {
        http: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        ssdp: castable_net::SsdpMode::Disabled,
        ..Config::named("Test receiver")
    }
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

/// Local media server honouring byte ranges, standing in for a CDN.
async fn start_upstream(body: Vec<u8>) -> SocketAddr {
    let listener = TcpListener::bind(("0.0.0.0", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = Arc::new(body);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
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
                let lower = text.to_ascii_lowercase();
                let range = lower
                    .lines()
                    .find_map(|line| line.strip_prefix("range:").map(|v| v.trim().to_owned()))
                    .and_then(|value| {
                        let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
                        let start: usize = start.parse().ok()?;
                        let end: usize = end.parse().ok().unwrap_or(body.len().saturating_sub(1)).min(body.len() - 1);
                        Some((start, end))
                    });
                let (extra, slice) = match range {
                    Some((start, end)) if start < body.len() => {
                        let end = end.min(body.len() - 1);
                        let extra =
                            format!("206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\n", body.len());
                        (extra, &body[start..=end])
                    }
                    _ => ("200 OK\r\n".to_owned(), &body[..]),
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
    addr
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

/// An extractor that never offers anything: the conservative check says no,
/// and extraction must never be attempted.
struct ShyExtractor {
    calls: Arc<AtomicUsize>,
}

impl Extractor for ShyExtractor {
    fn could_extract(&self, _url: &str) -> bool {
        false
    }

    fn extract<'a>(&'a self, _url: &'a str) -> ExtractFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(EnhanceError::ExtractorUnavailable) })
    }
}

fn extraction_json(page: &str, media_url: &str) -> String {
    json!({
        "webpage_url": page,
        "title": "Shared Episode",
        "formats": [{
            "url": media_url,
            "vcodec": "avc1.640028",
            "acodec": "mp4a.40.2",
            "width": 1920,
            "height": 1080,
            "tbr": 2000.0,
            "ext": "mp4",
            "http_headers": {
                "Referer": "https://media.example.com/watch",
                "Cookie": "secret=1"
            }
        }]
    })
    .to_string()
}

#[tokio::test]
async fn a_shared_bare_link_plays_exactly_as_a_cast_would() {
    let mut rx = castable_net::start(local_config()).await.unwrap();
    let page = "http://media.example.com/watch/episode";

    let reply = share(rx.http_addr, page).await;
    assert_eq!(reply.status, 204, "{}", reply.head);

    // Nothing enhances: the very first command is the load itself, carrying
    // the page link untouched.
    let (gen, media) = next_load(&mut rx.commands).await;
    assert_eq!(gen, Gen(1));
    assert_eq!(media.url, page);
    assert_eq!(media.format(), None, "a page link must stay a page link");
    assert!(rx.stream_proxy_addr.is_some(), "the proxy binds on desktop even when nothing registers with it");

    // The fire-and-forget sender is gone: the cast is communal and any
    // controller — here a DLNA one — operates it.
    assert_eq!(avt(rx.http_addr, "Stop", "").await.status, 200);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn a_shared_bundle_plays_enhanced_with_no_extractor_on_the_receiver() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0xAB)).await;
    let media_url = format!("http://{lan}:{}/media.mp4", upstream.port());
    let page = "http://media.example.com/watch/shared";
    // No enhance config at all: this receiver has no extractor, yet the
    // phone-supplied extraction still enhances.
    let mut rx = castable_net::start(local_config()).await.unwrap();
    let proxy_addr = rx.stream_proxy_addr.expect("proxy binds on desktop");

    let reply = share(rx.http_addr, &extraction_json(page, &media_url)).await;
    assert_eq!(reply.status, 204, "{}", reply.head);

    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let (gen, media) = next_load(&mut rx.commands).await;
    assert_eq!(gen, Gen(1));
    let origin = format!("http://127.0.0.1:{}", proxy_addr.port());
    assert!(media.url.starts_with(&format!("{origin}/p/")), "not enhanced: {}", media.url);
    assert_eq!(media.mime.as_deref(), Some("application/vnd.apple.mpegurl"));
    assert_eq!(media.title.as_deref(), Some("Shared Episode"));

    // The generated playlist serves the phone-extracted stream by byte range.
    let path = media.url.strip_prefix(&origin).unwrap().to_owned();
    let token = path.split('/').nth(2).unwrap().to_owned();
    let playlist = http(proxy_addr, "GET", &path, &[], "").await;
    assert_eq!(playlist.status, 200, "{}", playlist.head);
    let text = String::from_utf8(playlist.body).unwrap();
    assert!(text.contains("#EXT-X-BYTERANGE:100@144"), "{text}");
    let fragment =
        http(proxy_addr, "GET", &format!("/p/{token}/0"), &[("Range", "bytes=144-243"), ("Cookie", "player=1")], "")
            .await;
    assert_eq!(fragment.status, 206, "{}", fragment.head);
    assert_eq!(fragment.body, vec![0xAB; 100]);
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn a_bundle_is_consumed_once_and_the_next_share_plays_as_before() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0xCD)).await;
    let media_url = format!("http://{lan}:{}/media.mp4", upstream.port());
    let page = "http://media.example.com/watch/shared";
    let mut rx = castable_net::start(local_config()).await.unwrap();
    let proxy_addr = rx.stream_proxy_addr.expect("proxy binds on desktop");

    assert_eq!(share(rx.http_addr, &extraction_json(page, &media_url)).await.status, 204);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let (_, media) = next_load(&mut rx.commands).await;
    assert!(media.url.starts_with(&format!("http://{proxy_addr}")), "first share not enhanced: {}", media.url);

    // The same page shared again — bare this time — has nothing left on
    // offer: no gate, no Stop first, the link itself loads.
    assert_eq!(share(rx.http_addr, page).await.status, 204);
    let (gen, media) = next_load(&mut rx.commands).await;
    assert_eq!(gen, Gen(2));
    assert_eq!(media.url, page, "a consumed bundle must not enhance twice");
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn a_bare_link_uses_the_receivers_own_extractor_when_it_offers_one() {
    let Some(lan) = lan_ipv4() else { return };
    let upstream = start_upstream(indexed_stream(0x72)).await;
    let media_url = format!("http://{lan}:{}/media.mp4", upstream.port());
    let page = "http://media.example.com/watch/local";
    let seen = Arc::new(Mutex::new(Vec::new()));
    let extractor =
        Arc::new(JsonExtractor { json: extraction_json(page, &media_url).into_bytes(), seen: seen.clone() });
    let mut config = local_config();
    config.enhance = Some(EnhanceConfig::new(extractor, PlayerCapabilities::default()));
    let mut rx = castable_net::start(config).await.unwrap();

    assert_eq!(share(rx.http_addr, page).await.status, 204);
    assert_eq!(next_command(&mut rx.commands).await, PlayerCommand::Stop);
    let (_, media) = next_load(&mut rx.commands).await;
    assert!(media.url.starts_with("http://127.0.0.1:"), "not enhanced by the local extractor: {}", media.url);
    assert_eq!(*seen.lock().unwrap(), vec![page.to_owned()], "the local extractor answered for the shared link");
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn the_gate_stays_closed_when_no_venue_offers_the_link() {
    let calls = Arc::new(AtomicUsize::new(0));
    let extractor = Arc::new(ShyExtractor { calls: calls.clone() });
    let mut config = local_config();
    config.enhance = Some(EnhanceConfig::new(extractor, PlayerCapabilities::default()));
    let mut rx = castable_net::start(config).await.unwrap();
    let page = "http://media.example.com/watch/unoffered";

    assert_eq!(share(rx.http_addr, page).await.status, 204);
    // No venue offers the link: no Stop-first, no extraction, the plain load.
    let (gen, media) = next_load(&mut rx.commands).await;
    assert_eq!(gen, Gen(1));
    assert_eq!(media.url, page);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "extraction was attempted for a link nobody offered");
    rx.handle.shutdown().await;
}

#[tokio::test]
async fn hostile_and_malformed_shares_are_refused_without_reaching_the_session() {
    let mut rx = castable_net::start(local_config()).await.unwrap();
    let page = "http://media.example.com/watch/episode";

    // Bodies that are neither a castable link nor extraction JSON: 400.
    for body in [
        "not a url at all",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "http://127.0.0.1/secret",
        "http://2130706433/secret",
        "http://[::1]/secret",
        "{",
        r#"{"url": "not a url"}"#,
        r#"{"webpage_url": "http://127.0.0.1/watch", "formats": []}"#,
        r#"{"unrelated": true}"#,
    ] {
        let reply = share(rx.http_addr, body).await;
        assert_eq!(reply.status, 400, "{body}: {}", reply.head);
    }

    // A body beyond the bound never reaches parsing: 413.
    let huge = format!("http://media.example.com/watch/{}", "x".repeat(4 * 1024 * 1024));
    assert_eq!(share(rx.http_addr, &huge).await.status, 413);

    // A web page — anything the browser marks with an Origin — may not cast:
    // the state-changing route is refused before parsing. An extension a
    // person installed is a sender like an app and may.
    let evil = http(rx.http_addr, "POST", "/cast", &[("Origin", "https://evil.example.com")], page).await;
    assert_eq!(evil.status, 403, "{}", evil.head);
    let sandboxed = http(rx.http_addr, "POST", "/cast", &[("Origin", "null")], page).await;
    assert_eq!(sandboxed.status, 403, "{}", sandboxed.head);
    let extension = http(rx.http_addr, "POST", "/cast", &[("Origin", "chrome-extension://senderapp")], page).await;
    assert_eq!(extension.status, 204, "{}", extension.head);
    let (gen, _) = next_load(&mut rx.commands).await;
    assert_eq!(gen, Gen(1));

    // The endpoint answers POSTs only.
    assert_eq!(http(rx.http_addr, "GET", "/cast", &[], "").await.status, 404);

    // Every refusal above produced exactly one cast — the extension's.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.commands.recv()).await.is_err(),
        "a refused share reached the session"
    );
    rx.handle.shutdown().await;
}

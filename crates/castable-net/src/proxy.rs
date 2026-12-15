//! A loopback-only stream proxy that gives WebView players CORS.
//!
//! hls.js and mpegts.js can only read a stream the browser is allowed to
//! fetch, and a sender's media server usually sends no CORS headers. The
//! proxy fetches the cast URL itself (in the receiver, not the page) and
//! serves the bytes back from loopback with CORS headers, so seeking works
//! for those feeds too. It is a byte-for-byte forwarder: no decode, no
//! transcode, nothing is stored.
//!
//! Security shape (ME-117, following ME-92/ME-93/ME-94):
//! - The only upstream URLs it will fetch are the ones the actor registers
//!   from the active cast: the cast URL itself, plus URLs a playlist served
//!   from it references. A request can only name an index into that list,
//!   never a URL (no arbitrary proxying, no SSRF by request).
//! - Playlist-referenced and redirect targets must pass the same host rule
//!   as a cast URL (`castable_core::web_url`: http/https, not this computer
//!   in any spelling), or be on the same host as the URL that referenced
//!   them. A public playlist therefore cannot make the receiver fetch its
//!   own loopback services.
//! - The listener binds 127.0.0.1 only, peers must be loopback, and every
//!   path carries an unguessable per-cast token, so other web pages and LAN
//!   devices cannot drive it. The token is revoked when the cast is
//!   replaced or closed.
//! - Bounds: at most 64 client connections and 16 concurrent upstream
//!   fetches, 10 s to connect, 15 s to upstream response headers, 30 s
//!   between streamed chunks, 5 redirects, playlists buffered up to 2 MiB
//!   (media streams through chunk by chunk, never buffered whole), and at
//!   most 16384 playlist-referenced URLs per cast.
//! - The page's `Origin`, `Cookie` and `Authorization` are never forwarded
//!   upstream, and upstream `Set-Cookie` is never forwarded back. The only
//!   sender-supplied request headers sent on are the descriptor's Referer
//!   and User-Agent, which exist for exactly that. URLs are never logged.

//!
//! Desktop/WebView only: on Android/iOS this module is a stub (loads pass
//! through) and reqwest is not linked, so mobile builds gain no TLS stack.

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod imp {
    use bytes::Bytes;
    use castable_core::{extension, web_url, MediaDescriptor, MediaKind};
    use http_body_util::combinators::BoxBody;
    use http_body_util::{BodyExt, Full, StreamBody};
    use hyper::body::{Frame, Incoming};
    use hyper::header::{HeaderMap, HeaderValue, CONTENT_LENGTH, CONTENT_TYPE, ORIGIN, VARY};
    use hyper::{Method, Request, Response, StatusCode};
    use std::collections::HashMap;
    use std::io;
    use std::net::SocketAddr;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch, Semaphore};

    type BoxError = Box<dyn std::error::Error + Send + Sync>;
    type Resp = Response<BoxBody<Bytes, BoxError>>;

    /// The proxy a descriptor's loads are rewritten to, when enabled.
    pub(crate) struct Proxy {
        port: u16,
        client: reqwest::Client,
        session: Mutex<Option<Session>>,
        upstream: Arc<Semaphore>,
    }

    struct Session {
        token: String,
        gen: u64,
        main: String,
        main_url: reqwest::Url,
        main_is_hls: bool,
        referer: Option<String>,
        user_agent: Option<String>,
        /// Playlist-referenced URLs, in discovery order. A request names an
        /// index here; it can never name a URL of its own.
        entries: Vec<String>,
        defines: HashMap<String, String>,
        define_params: HashMap<String, String>,
    }

    /// What one proxied request is allowed to fetch, copied out of the session
    /// so no lock is held across an upstream fetch.
    struct Snapshot {
        url: reqwest::Url,
        referer: Option<String>,
        user_agent: Option<String>,
        is_main_hls: bool,
    }

    const MAX_CONNECTIONS: usize = 64;
    const MAX_UPSTREAM: usize = 16;
    const MAX_ENTRIES: usize = 16384;
    const MAX_PLAYLIST: usize = 2 * 1024 * 1024;
    const MAX_REDIRECTS: usize = 5;
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
    const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
    const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
    const CLIENT_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

    /// Whether a load goes through the proxy: labelled HLS or MPEG-TS from a
    /// web URL (the same labelling `MediaDescriptor::format` gives the logs),
    /// never an image. Everything else plays exactly as before.
    pub(crate) fn eligible(media: &MediaDescriptor) -> bool {
        media.kind != MediaKind::Image
            && matches!(media.format(), Some("hls" | "mpegts"))
            && web_url(&media.url).is_some()
    }

    impl Proxy {
        pub(crate) async fn bind() -> io::Result<(Arc<Self>, TcpListener)> {
            let client = reqwest::Client::builder()
                // Redirects are followed by hand in `fetch`, so each hop gets
                // the host check a cast URL gets.
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(CONNECT_TIMEOUT)
                .user_agent(concat!("Castable/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|e| io::Error::other(format!("stream proxy client: {e}")))?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            Ok((
                Arc::new(Self {
                    port,
                    client,
                    session: Mutex::new(None),
                    upstream: Arc::new(Semaphore::new(MAX_UPSTREAM)),
                }),
                listener,
            ))
        }

        pub(crate) fn addr(&self) -> SocketAddr {
            SocketAddr::from(([127, 0, 0, 1], self.port))
        }

        /// Registers (or reuses) the session for this load and returns the
        /// loopback URL the player should load instead of the cast URL. The
        /// same cast loaded again keeps its token and its playlist entries, so
        /// a one-shot sender URL is not spent twice by a reopen.
        pub(crate) fn activate(&self, gen: u64, media: &MediaDescriptor) -> String {
            let mut session = self.lock();
            let reuse = session.as_ref().is_some_and(|s| s.gen == gen && s.main == media.url);
            if !reuse {
                let Ok(main_url) = reqwest::Url::parse(&media.url) else {
                    return media.url.clone();
                };
                let header = |name: &str| {
                    media
                        .headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(name))
                        .map(|(_, v)| v.clone())
                        .filter(|v| !v.trim().is_empty())
                };
                *session = Some(Session {
                    token: uuid::Uuid::new_v4().simple().to_string(),
                    gen,
                    main: media.url.clone(),
                    main_is_hls: media.format() == Some("hls"),
                    main_url,
                    referer: header("referer"),
                    user_agent: header("user-agent"),
                    entries: Vec::new(),
                    defines: HashMap::new(),
                    define_params: HashMap::new(),
                });
            }
            let token = &session.as_ref().expect("session just registered").token;
            format!("http://127.0.0.1:{}/p/{}", self.port, token)
        }

        /// Revokes the token: replacement casts, ineligible loads and Close
        /// all land here, through the actor.
        pub(crate) fn revoke(&self) {
            *self.lock() = None;
        }

        fn lock(&self) -> MutexGuard<'_, Option<Session>> {
            self.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        /// The snapshot for `token` + optional entry index, if the token is
        /// the live session's and the index was registered.
        fn snapshot(&self, token: &str, index: Option<u32>) -> Option<Snapshot> {
            let session = self.lock();
            let s = session.as_ref()?;
            if s.token != token {
                return None;
            }
            let url = match index {
                None => s.main_url.clone(),
                Some(i) => reqwest::Url::parse(s.entries.get(i as usize)?).ok()?,
            };
            Some(Snapshot {
                url,
                referer: s.referer.clone(),
                user_agent: s.user_agent.clone(),
                is_main_hls: index.is_none() && s.main_is_hls,
            })
        }

        /// Registers a playlist-referenced URL and returns its proxy path, or
        /// `None` when the proxy will not fetch it (left as written, for the
        /// player to fetch or fail as it would have without a proxy).
        fn register(&self, session: &mut Session, token: &str, base: &reqwest::Url, uri: &str) -> Option<String> {
            if uri.starts_with("data:") || uri.starts_with("blob:") {
                return None;
            }
            let expanded = expand_defines(uri, &session.defines)?;
            let url = base.join(&expanded).ok()?;
            if !fetchable(&url, base) {
                return None;
            }
            if let Some(i) = session.entries.iter().position(|e| e == url.as_str()) {
                return Some(format!("/p/{token}/{i}"));
            }
            if session.entries.len() >= MAX_ENTRIES {
                return None;
            }
            let index = session.entries.len() as u32;
            session.entries.push(url.as_str().to_owned());
            Some(format!("/p/{token}/{index}"))
        }

        /// Rewrites a playlist body: segment, variant, key, map and subtitle
        /// URIs become proxy paths. Runs under the session lock so indices
        /// stay consistent while other requests register theirs.
        fn rewrite_playlist(&self, token: &str, base: &reqwest::Url, text: &str) -> String {
            let mut session = self.lock();
            let Some(s) = session.as_mut() else { return text.to_owned() };
            if s.token != token {
                return text.to_owned();
            }
            for raw in text.split_inclusive('\n') {
                let line = raw.trim_end_matches(['\r', '\n']);
                if let Some(def) = line.strip_prefix("#EXT-X-DEFINE:") {
                    parse_define(def, &mut s.defines, &mut s.define_params);
                }
            }
            for (name, param) in s.define_params.clone() {
                if let Some((_, value)) = base.query_pairs().find(|(k, _)| k == &param) {
                    s.defines.insert(name, value.into_owned());
                }
            }
            let mut out = String::with_capacity(text.len());
            for raw in text.split_inclusive('\n') {
                let (line, ending) = match raw.split_once('\n') {
                    Some((l, _)) => (l.strip_suffix('\r').unwrap_or(l), "\r\n"),
                    None => (raw.strip_suffix('\r').unwrap_or(raw), ""),
                };
                let rewritten = if line.starts_with('#') {
                    rewrite_uri_attributes(line, |uri| self.register(s, token, base, uri))
                } else if line.trim().is_empty() {
                    line.to_owned()
                } else {
                    self.register(s, token, base, line.trim()).unwrap_or_else(|| line.to_owned())
                };
                out.push_str(&rewritten);
                out.push_str(ending);
            }
            out
        }

        /// Fetches `snap` upstream, following at most `MAX_REDIRECTS`
        /// redirects by hand. Every hop must be a web URL or stay on the
        /// original host. The status is the failure the player should see.
        async fn fetch(
            &self,
            snap: &Snapshot,
            method: Method,
            req_headers: &HeaderMap,
            suppress_range: bool,
        ) -> Result<reqwest::Response, StatusCode> {
            let mut url = snap.url.clone();
            let mut method = if method == Method::HEAD { reqwest::Method::HEAD } else { reqwest::Method::GET };
            for hop in 0..=MAX_REDIRECTS {
                if resolves_to_loopback(&url).await {
                    return Err(StatusCode::BAD_GATEWAY);
                }
                let mut request = self.client.request(method.clone(), url.clone());
                if let Some(user_agent) = &snap.user_agent {
                    request = request.header(reqwest::header::USER_AGENT, user_agent.as_str());
                }
                if let Some(referer) = &snap.referer {
                    request = request.header(reqwest::header::REFERER, referer.as_str());
                }
                if !suppress_range {
                    for name in ["range", "if-range", "if-none-match", "if-modified-since"] {
                        if let Some(value) = req_headers.get(name) {
                            request = request.header(name, value.clone());
                        }
                    }
                }
                let response = match tokio::time::timeout(HEADER_TIMEOUT, request.send()).await {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => {
                        tracing::debug!(
                            timeout = e.is_timeout(),
                            connect = e.is_connect(),
                            "stream proxy upstream failed"
                        );
                        return Err(StatusCode::BAD_GATEWAY);
                    }
                    Err(_) => return Err(StatusCode::GATEWAY_TIMEOUT),
                };
                if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                    return Ok(response);
                }
                if hop == MAX_REDIRECTS {
                    return Err(StatusCode::BAD_GATEWAY);
                }
                let Some(location) = response.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok())
                else {
                    return Ok(response);
                };
                let Some(next) = url.join(location).ok().filter(|u| fetchable(u, &snap.url)) else {
                    return Err(StatusCode::BAD_GATEWAY);
                };
                if response.status().as_u16() == 303 && method != reqwest::Method::HEAD {
                    method = reqwest::Method::GET;
                }
                url = next;
            }
            Err(StatusCode::BAD_GATEWAY)
        }
    }

    /// Whether the proxy may fetch `url` on behalf of a playlist that sits at
    /// `base`: a web URL by the cast rule, or the base's own host (the server
    /// that served the playlist is the one a cast URL already trusts).
    fn fetchable(url: &reqwest::Url, base: &reqwest::Url) -> bool {
        if web_url(url.as_str()).is_some() {
            return true;
        }
        match (url.host_str(), base.host_str()) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        }
    }

    /// Rewrites every `URI="..."` attribute value in a playlist tag line.
    fn rewrite_uri_attributes(line: &str, mut resolve: impl FnMut(&str) -> Option<String>) -> String {
        let mut out = String::with_capacity(line.len());
        let mut rest = line;
        while let Some(pos) = rest.find("URI=\"") {
            let after = &rest[pos + 5..];
            let Some(end) = after.find('"') else { break };
            out.push_str(&rest[..pos + 5]);
            let uri = &after[..end];
            out.push_str(&resolve(uri).unwrap_or_else(|| uri.to_owned()));
            out.push('"');
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        out
    }

    /// Expands `{$name}` EXT-X-DEFINE variables in a playlist URI. `None`
    /// when a referenced variable is undefined: the URI then stays as
    /// written instead of joining to a placeholder URL only we would fetch.
    fn expand_defines(uri: &str, defines: &HashMap<String, String>) -> Option<String> {
        if !uri.contains("{$") {
            return Some(uri.to_owned());
        }
        let mut out = String::with_capacity(uri.len());
        let mut rest = uri;
        while let Some(start) = rest.find("{$") {
            let after = &rest[start + 2..];
            let name = &after[..after.find('}')?];
            out.push_str(&rest[..start]);
            out.push_str(defines.get(name)?);
            rest = &after[name.len() + 1..];
        }
        out.push_str(rest);
        Some(out)
    }

    /// Records one `#EXT-X-DEFINE:NAME=..,VALUE=..` tag (quoted or bare
    /// values) for this cast's later URI expansions.
    /// Records one `#EXT-X-DEFINE` tag for this cast's later URI
    /// expansions: `VALUE=` materializes now, `QUERYPARAM=` is resolved
    /// against each playlist URL's query at rewrite time.
    fn parse_define(attrs: &str, defines: &mut HashMap<String, String>, params: &mut HashMap<String, String>) {
        fn attr<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
            let rest = &attrs[attrs.find(&format!("{key}="))? + key.len() + 1..];
            if let Some(quoted) = rest.strip_prefix('"') {
                quoted.split('"').next()
            } else {
                Some(rest.split(',').next().unwrap_or(rest))
            }
        }
        if let Some(name) = attr(attrs, "NAME") {
            if let Some(value) = attr(attrs, "VALUE") {
                defines.insert(name.to_owned(), value.to_owned());
            } else if let Some(param) = attr(attrs, "QUERYPARAM") {
                params.insert(name.to_owned(), param.to_owned());
            }
        }
    }
    /// Whether `url`'s host is a name resolving to this computer's
    /// loopback. IP literals skip the check: URL admission (`web_url` and
    /// `fetchable`) already refused those spellings. LAN and public
    /// addresses pass. Best-effort: a rebind between this lookup and the
    /// connect is not pinned out.
    async fn resolves_to_loopback(url: &reqwest::Url) -> bool {
        let Some(host) = url.host_str() else { return false };
        if host.parse::<std::net::IpAddr>().is_ok() {
            return false;
        }
        let port = url.port_or_known_default().unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
        match tokio::net::lookup_host((host, port)).await {
            Ok(addrs) => addrs.into_iter().any(|a| a.ip().is_loopback()),
            Err(_) => false,
        }
    }

    fn looks_like_playlist_url(url: &str) -> bool {
        matches!(extension(url).as_str(), "m3u8" | "m3u")
    }

    fn is_playlist(snap: &Snapshot, response: &reqwest::Response) -> bool {
        if snap.is_main_hls {
            return true;
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        content_type.contains("mpegurl") || looks_like_playlist_url(response.url().as_str())
    }

    /// The response body as a stream of frames, fed by the pump task.
    struct BodyStream {
        rx: mpsc::Receiver<Result<Frame<Bytes>, BoxError>>,
    }

    impl futures_core::Stream for BodyStream {
        type Item = Result<Frame<Bytes>, BoxError>;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
            self.rx.poll_recv(cx)
        }
    }

    fn full(bytes: Bytes) -> BoxBody<Bytes, BoxError> {
        BoxBody::new(Full::new(bytes).map_err(|never| match never {}))
    }

    fn empty(status: StatusCode) -> Resp {
        let mut r = Response::new(full(Bytes::new()));
        *r.status_mut() = status;
        r
    }

    /// What a browser may read cross-origin, and which origin: the request's
    /// own, echoed only ever alongside a validated token.
    fn allow_origin(req_headers: &HeaderMap) -> String {
        req_headers
            .get(ORIGIN)
            .and_then(|v| v.to_str().ok())
            .filter(|o| !o.is_empty() && !o.contains(['\r', '\n']))
            .map_or_else(|| "*".to_owned(), str::to_owned)
    }

    fn with_cors(mut resp: Resp, req_headers: &HeaderMap) -> Resp {
        let headers = resp.headers_mut();
        if let Ok(value) = HeaderValue::from_str(&allow_origin(req_headers)) {
            headers.insert("access-control-allow-origin", value);
        }
        headers.insert(
            "access-control-expose-headers",
            HeaderValue::from_static("content-length, content-range, accept-ranges, content-type, etag, last-modified"),
        );
        headers.append(VARY, HeaderValue::from_static("Origin"));
        resp
    }

    fn preflight(req_headers: &HeaderMap) -> Resp {
        let mut resp = empty(StatusCode::NO_CONTENT);
        let allow_headers = req_headers
            .get("access-control-request-headers")
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static("range, if-range, if-none-match, if-modified-since"));
        let headers = resp.headers_mut();
        headers.insert("access-control-allow-methods", HeaderValue::from_static("GET, HEAD, OPTIONS"));
        headers.insert("access-control-allow-headers", allow_headers);
        headers.insert("access-control-max-age", HeaderValue::from_static("600"));
        with_cors(resp, req_headers)
    }

    /// Upstream headers a player may see. Anything else (notably Set-Cookie
    /// and any server identification of the upstream) stays upstream.
    const FORWARDED_RESPONSE_HEADERS: [&str; 8] = [
        "content-type",
        "content-length",
        "content-range",
        "accept-ranges",
        "cache-control",
        "etag",
        "last-modified",
        "expires",
    ];

    async fn handle(
        req: Request<Incoming>,
        proxy: Arc<Proxy>,
        peer: SocketAddr,
    ) -> Result<Resp, std::convert::Infallible> {
        let started = std::time::Instant::now();
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        let req_headers = req.headers().clone();
        let resp = serve(req_headers.clone(), &path, &method, &proxy, peer).await;
        tracing::debug!(
            peer = %peer.ip(),
            method = %method,
            status = resp.status().as_u16(),
            elapsed_us = started.elapsed().as_micros() as u64,
            "stream proxy"
        );
        Ok(resp)
    }

    async fn serve(req_headers: HeaderMap, path: &str, method: &Method, proxy: &Proxy, peer: SocketAddr) -> Resp {
        if !peer.ip().is_loopback() {
            return with_cors(empty(StatusCode::FORBIDDEN), &req_headers);
        }
        let mut segments = path.split('/');
        let (token, index) = match (segments.next(), segments.next(), segments.next(), segments.next()) {
            (Some(""), Some("p"), Some(token), rest) if !token.is_empty() => {
                let index = match rest {
                    Some("") | None => None,
                    Some(i) => match i.parse::<u32>() {
                        Ok(i) => Some(i),
                        Err(_) => return with_cors(empty(StatusCode::NOT_FOUND), &req_headers),
                    },
                };
                (token.to_owned(), index)
            }
            _ => return with_cors(empty(StatusCode::NOT_FOUND), &req_headers),
        };
        let Some(snap) = proxy.snapshot(&token, index) else {
            return with_cors(empty(StatusCode::NOT_FOUND), &req_headers);
        };
        match *method {
            Method::OPTIONS => return preflight(&req_headers),
            Method::GET | Method::HEAD => {}
            _ => {
                let mut r = with_cors(empty(StatusCode::METHOD_NOT_ALLOWED), &req_headers);
                r.headers_mut().insert("allow", HeaderValue::from_static("GET, HEAD, OPTIONS"));
                return r;
            }
        }
        let Ok(permit) = proxy.upstream.clone().try_acquire_owned() else {
            return with_cors(empty(StatusCode::SERVICE_UNAVAILABLE), &req_headers);
        };
        // A playlist must arrive whole to be rewritten, so never ask upstream
        // for part of one.
        let suppress_range = snap.is_main_hls || looks_like_playlist_url(snap.url.as_str());
        let mut upstream = match proxy.fetch(&snap, method.clone(), &req_headers, suppress_range).await {
            Ok(r) => r,
            Err(status) => return with_cors(empty(status), &req_headers),
        };
        let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);

        if is_playlist(&snap, &upstream) && upstream.status().is_success() && upstream.status().as_u16() != 206 {
            // Buffered, bounded: a playlist is the one response the proxy
            // holds whole, and only so it can rewrite the URLs inside it.
            let mut buf: Vec<u8> = Vec::new();
            let mut failed = false;
            loop {
                match tokio::time::timeout(BODY_IDLE_TIMEOUT, upstream.chunk()).await {
                    Ok(Ok(Some(chunk))) => {
                        if buf.len() + chunk.len() > MAX_PLAYLIST {
                            failed = true;
                            break;
                        }
                        buf.extend_from_slice(&chunk);
                    }
                    Ok(Ok(None)) => break,
                    Ok(Err(_)) | Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            if failed {
                return with_cors(empty(StatusCode::BAD_GATEWAY), &req_headers);
            }
            drop(permit);
            let bytes = Bytes::from(buf);
            let decoded = String::from_utf8_lossy(&bytes);
            let text = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
            if !text.trim_start().starts_with("#EXTM3U") {
                // Labelled as a playlist but not one: serve the bytes as-is.
                let mut r = Response::new(full(bytes));
                *r.status_mut() = status;
                forward_into(r.headers_mut(), upstream.headers());
                return with_cors(r, &req_headers);
            }
            let rewritten = Bytes::from(proxy.rewrite_playlist(&token, upstream.url(), text));
            let mut r = Response::new(full(rewritten.clone()));
            *r.status_mut() = status;
            forward_into(r.headers_mut(), upstream.headers());
            r.headers_mut().insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(&rewritten.len().to_string()).unwrap_or_else(|_| HeaderValue::from_static("0")),
            );
            if !r.headers().contains_key(CONTENT_TYPE) {
                r.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/vnd.apple.mpegurl"));
            }
            return with_cors(r, &req_headers);
        }

        let mut response_headers = HeaderMap::new();
        forward_into(&mut response_headers, upstream.headers());
        if *method == Method::HEAD {
            drop(permit);
            let mut r = Response::new(full(Bytes::new()));
            *r.status_mut() = status;
            *r.headers_mut() = response_headers;
            return with_cors(r, &req_headers);
        }
        // Media streams through: the pump task owns the upstream response and
        // the semaphore permit, applies the idle timeout between chunks, and
        // stops when the player goes away (the bounded channel closes).
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            let _permit = permit;
            let mut upstream = upstream;
            while let Ok(Ok(Some(chunk))) = tokio::time::timeout(BODY_IDLE_TIMEOUT, upstream.chunk()).await {
                if tx.send(Ok(Frame::data(chunk))).await.is_err() {
                    break;
                }
            }
        });
        let mut r = Response::new(BoxBody::new(StreamBody::new(BodyStream { rx })));
        *r.status_mut() = status;
        *r.headers_mut() = response_headers;
        with_cors(r, &req_headers)
    }

    /// Copies the forwardable upstream headers into a response header map.
    fn forward_into(into: &mut HeaderMap, upstream: &reqwest::header::HeaderMap) {
        for name in FORWARDED_RESPONSE_HEADERS {
            if let Some(value) = upstream.get(name) {
                into.insert(name, value.clone());
            }
        }
    }

    /// Serves the proxy listener until `stop` flips, then closes the
    /// listener and every open connection.
    pub(crate) async fn serve_listener(listener: TcpListener, proxy: Arc<Proxy>, mut stop: watch::Receiver<bool>) {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                _ = connections.join_next(), if !connections.is_empty() => {},
                accepted = listener.accept() => {
                    let Ok((stream, peer)) = accepted else { continue };
                    if connections.len() >= MAX_CONNECTIONS {
                        drop(stream);
                        continue;
                    }
                    let proxy = proxy.clone();
                    connections.spawn(async move {
                        let svc = hyper::service::service_fn(move |req| handle(req, proxy.clone(), peer));
                        let conn = hyper::server::conn::http1::Builder::new()
                            .timer(hyper_util::rt::TokioTimer::new())
                            .header_read_timeout(CLIENT_HEADER_TIMEOUT)
                            .serve_connection(hyper_util::rt::TokioIo::new(stream), svc);
                        if let Err(e) = conn.await {
                            tracing::debug!(error = %e, "stream proxy connection ended");
                        }
                    });
                }
            }
        }
        connections.shutdown().await;
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        const FEED: &[u8] = b"TSFEEDDATA";
        const MASTER: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nvariant.m3u8\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",URI=\"subs.m3u8\"\nhttps://cdn.example.com/seg2.ts\n/absseg.ts\nhttp://localhost:9/evil.ts\n";
        const VARIANT: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg9.ts\n#EXT-X-ENDLIST\n";

        struct Upstream {
            addr: SocketAddr,
            seen: Arc<Mutex<Vec<String>>>,
        }

        fn fixed(head: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
            let mut out = format!("{head}\r\n").into_bytes();
            for (k, v) in headers {
                out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
            }
            out.extend_from_slice(format!("Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes());
            out.extend_from_slice(body);
            out
        }

        fn chunked(head: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
            let mut out = format!("{head}\r\nTransfer-Encoding: chunked\r\n").into_bytes();
            for (k, v) in headers {
                out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
            }
            out.extend_from_slice(b"Connection: close\r\n\r\n");
            for part in body.chunks(3) {
                out.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
                out.extend_from_slice(part);
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(b"0\r\n\r\n");
            out
        }

        fn respond(path: &str, range: Option<&str>) -> Vec<u8> {
            match path {
            "/feed.ts" => chunked("HTTP/1.1 200 OK", &[("Content-Type", "video/mp2t")], FEED),
            "/master.m3u8" => fixed("HTTP/1.1 200 OK", &[("Content-Type", "application/vnd.apple.mpegurl")], MASTER.as_bytes()),
            "/variant.m3u8" => fixed("HTTP/1.1 200 OK", &[("Content-Type", "application/vnd.apple.mpegurl")], VARIANT.as_bytes()),
            "/big.m3u8" => {
                let mut body = b"#EXTM3U\n".to_vec();
                body.resize(MAX_PLAYLIST + 16, b'x');
                fixed("HTTP/1.1 200 OK", &[("Content-Type", "application/vnd.apple.mpegurl")], &body)
            }
            "/redir.ts" => b"HTTP/1.1 302 Found\r\nLocation: /feed.ts\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            "/redir-evil.ts" => b"HTTP/1.1 302 Found\r\nLocation: http://localhost:9/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            "/seg1.ts" if range == Some("bytes=2-5") => fixed(
                "HTTP/1.1 206 Partial Content",
                &[("Content-Type", "video/mp2t"), ("Content-Range", "bytes 2-5/9"), ("Accept-Ranges", "bytes")],
                b"2345",
            ),
            p if p.starts_with("/seg") || p == "/absseg.ts" || p == "/key.bin" || p == "/init.mp4" => {
                fixed("HTTP/1.1 200 OK", &[("Content-Type", "application/octet-stream")], format!("DATA:{p}").as_bytes())
            }
            "/bom.m3u8" => {
                let mut body = vec![0xEF, 0xBB, 0xBF];
                body.extend_from_slice(VARIANT.as_bytes());
                fixed("HTTP/1.1 200 OK", &[("Content-Type", "application/vnd.apple.mpegurl")], &body)
            }
            "/list.m3u" => fixed("HTTP/1.1 200 OK", &[("Content-Type", "text/plain")], VARIANT.as_bytes()),
            "/def.m3u8" => fixed(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-DEFINE:NAME=\"cdn\",VALUE=\"https://cdn.example.com\"\n#EXTINF:4,\n{$cdn}/seg2.ts\n#EXT-X-ENDLIST\n",
            ),
            "/gz.m3u8" => fixed(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "application/vnd.apple.mpegurl"), ("Content-Encoding", "gzip")],
                &[31, 139, 8, 0, 0, 0, 0, 0, 2, 19, 83, 118, 141, 8, 241, 53, 14, 229, 82, 6, 210, 186, 17, 186, 33, 142, 65, 238, 174, 33, 46, 161, 65, 142, 33, 158, 254, 126, 86, 38, 96, 113, 79, 63, 55, 43, 19, 29, 174, 226, 212, 116, 75, 189, 146, 98, 152, 82, 87, 63, 23, 31, 207, 224, 16, 46, 0, 236, 137, 170, 223, 66, 0, 0, 0],
            ),
            "/defq.m3u8" => fixed(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-DEFINE:NAME=\"q\",QUERYPARAM=\"quality\"\n#EXTINF:4,\nseg{$q}.ts\n#EXT-X-ENDLIST\n",
            ),
            "/defmaster.m3u8" => fixed(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-DEFINE:NAME=\"q\",QUERYPARAM=\"quality\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nvariantq.m3u8?quality=720\n#EXT-X-STREAM-INF:BANDWIDTH=2\nvariantq.m3u8?quality=480\n",
            ),
            "/variantq.m3u8" => fixed(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-DEFINE:NAME=\"q\",QUERYPARAM=\"quality\"\n#EXTINF:4,\nseg{$q}.ts\n#EXT-X-ENDLIST\n",
            ),
            _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        }
        }

        async fn start_upstream() -> Upstream {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let recorded = seen.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else { continue };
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
                        let mut lines = text.lines();
                        let first = lines.next().unwrap_or("").to_owned();
                        let path =
                            first.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_owned();
                        let range = lines.find_map(|l| {
                            let lower = l.to_ascii_lowercase();
                            lower.strip_prefix("range:").map(|v| v.trim().to_owned())
                        });
                        let _ = stream.write_all(&respond(&path, range.as_deref())).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            Upstream { addr, seen }
        }

        struct ClientResponse {
            status: u16,
            headers: HashMap<String, String>,
            body: String,
        }

        fn dechunk(data: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            let mut rest = data;
            while let Some(end) = rest.windows(2).position(|w| w == b"\r\n") {
                let Ok(size) = usize::from_str_radix(String::from_utf8_lossy(&rest[..end]).trim(), 16) else { break };
                if size == 0 {
                    break;
                }
                let start = end + 2;
                out.extend_from_slice(&rest[start..start + size]);
                rest = &rest[start + size + 2..];
            }
            out
        }

        async fn request(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)]) -> ClientResponse {
            let mut s = TcpStream::connect(addr).await.unwrap();
            let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
            for (k, v) in headers {
                req += &format!("{k}: {v}\r\n");
            }
            req += "\r\n";
            s.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            s.read_to_end(&mut raw).await.unwrap();
            let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("response head");
            let head = String::from_utf8_lossy(&raw[..split]).into_owned();
            let mut response_headers = HashMap::new();
            for line in head.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    response_headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                }
            }
            let body_bytes = if response_headers.get("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
                dechunk(&raw[split + 4..])
            } else {
                raw[split + 4..].to_vec()
            };
            ClientResponse {
                status: head.split_whitespace().nth(1).unwrap().parse().unwrap(),
                headers: response_headers,
                body: String::from_utf8_lossy(&body_bytes).into_owned(),
            }
        }

        fn path_of(url: &str) -> String {
            reqwest::Url::parse(url).unwrap().path().to_owned()
        }

        async fn setup(main_path: &str) -> (Upstream, Arc<Proxy>, SocketAddr, String) {
            let upstream = start_upstream().await;
            let (proxy, listener) = Proxy::bind().await.unwrap();
            let addr = proxy.addr();
            let (sender, stop) = watch::channel(false);
            let served = proxy.clone();
            tokio::spawn(async move {
                let _sender = sender;
                super::serve_listener(listener, served, stop).await;
            });
            let media = MediaDescriptor::video(format!("http://127.0.0.1:{}{}", upstream.addr.port(), main_path));
            let proxy_url = proxy.activate(1, &media);
            (upstream, proxy, addr, proxy_url)
        }

        #[test]
        fn eligible_only_labels_ts_and_hls_web_urls() {
            assert!(eligible(&MediaDescriptor::video("https://media.example.com/a.ts")));
            assert!(eligible(&MediaDescriptor::video("https://media.example.com/a.m3u8")));
            assert!(eligible(&MediaDescriptor::from_url_and_mime(
                "https://media.example.com/live",
                Some("video/mp2t".into())
            )));
            assert!(!eligible(&MediaDescriptor::video("https://media.example.com/a.mp4")));
            assert!(!eligible(&MediaDescriptor::video("http://127.0.0.1:8080/a.ts")));
            let mut image = MediaDescriptor::video("https://media.example.com/a.ts");
            image.kind = MediaKind::Image;
            assert!(!eligible(&image));
        }

        #[tokio::test]
        async fn proxies_a_sequential_feed_with_cors_and_strips_browser_headers() {
            let (upstream, _proxy, addr, url) = setup("/feed.ts").await;
            let r =
                request(addr, "GET", &path_of(&url), &[("Origin", "https://receiver.example"), ("Cookie", "secret=1")])
                    .await;
            assert_eq!(r.status, 200);
            assert_eq!(r.body, "TSFEEDDATA");
            assert_eq!(
                r.headers.get("access-control-allow-origin").map(String::as_str),
                Some("https://receiver.example")
            );
            assert!(r.headers.get("access-control-expose-headers").is_some_and(|v| v.contains("content-range")));
            assert!(!r.headers.contains_key("set-cookie"));
            let seen = upstream.seen.lock().unwrap().join("\n").to_ascii_lowercase();
            assert!(!seen.contains("cookie:"), "browser cookie must not reach upstream: {seen}");
            assert!(!seen.contains("origin:"), "browser origin must not reach upstream: {seen}");
        }

        #[tokio::test]
        async fn answers_preflight_and_refuses_wrong_tokens_and_methods() {
            let (_up, _proxy, addr, url) = setup("/feed.ts").await;
            let path = path_of(&url);
            let r = request(
                addr,
                "OPTIONS",
                &path,
                &[("Origin", "https://receiver.example"), ("Access-Control-Request-Headers", "range")],
            )
            .await;
            assert_eq!(r.status, 204);
            assert_eq!(
                r.headers.get("access-control-allow-origin").map(String::as_str),
                Some("https://receiver.example")
            );
            assert!(r.headers.get("access-control-allow-headers").is_some_and(|v| v.contains("range")));
            assert!(r.headers.get("access-control-allow-methods").is_some_and(|v| v.contains("GET")));
            assert_eq!(request(addr, "GET", "/p/deadbeef", &[]).await.status, 404);
            assert_eq!(request(addr, "POST", &path, &[]).await.status, 405);
        }

        #[tokio::test]
        async fn forwards_ranges() {
            let (_up, _proxy, addr, url) = setup("/seg1.ts").await;
            let r = request(addr, "GET", &path_of(&url), &[("Range", "bytes=2-5")]).await;
            assert_eq!(r.status, 206);
            assert_eq!(r.body, "2345");
            assert_eq!(r.headers.get("content-range").map(String::as_str), Some("bytes 2-5/9"));
        }

        #[tokio::test]
        async fn rewrites_playlists_and_registers_only_referenced_urls() {
            let (_up, _proxy, addr, url) = setup("/master.m3u8").await;
            let token = path_of(&url).split('/').nth(2).unwrap().to_owned();
            let r = request(addr, "GET", &path_of(&url), &[]).await;
            assert_eq!(r.status, 200, "{}", r.body);
            for index in 0..=5 {
                assert!(r.body.contains(&format!("/p/{token}/{index}")), "entry {index} in {}", r.body);
            }
            assert!(!r.body.contains("cdn.example.com"), "external segment must be proxied: {}", r.body);
            assert!(
                r.body.contains("http://localhost:9/evil.ts"),
                "loopback segment must not be registered: {}",
                r.body
            );
            let variant = request(addr, "GET", &format!("/p/{token}/2"), &[]).await;
            assert_eq!(variant.status, 200);
            assert!(variant.body.contains(&format!("/p/{token}/6")), "variant segment registered: {}", variant.body);
            let seg = request(addr, "GET", &format!("/p/{token}/6"), &[]).await;
            assert_eq!(seg.body, "DATA:/seg9.ts");
            assert_eq!(request(addr, "GET", &format!("/p/{token}/99"), &[]).await.status, 404);
        }

        #[tokio::test]
        async fn follows_same_host_redirects_and_refuses_loopback_ones() {
            let (upstream, proxy, addr, url) = setup("/redir.ts").await;
            let r = request(addr, "GET", &path_of(&url), &[]).await;
            assert_eq!(r.status, 200);
            assert_eq!(r.body, "TSFEEDDATA");
            let evil = MediaDescriptor::video(format!("http://127.0.0.1:{}/redir-evil.ts", upstream.addr.port()));
            let evil_url = proxy.activate(2, &evil);
            assert_eq!(request(addr, "GET", &path_of(&evil_url), &[]).await.status, 502);
        }

        #[tokio::test]
        async fn refuses_oversized_playlists() {
            let (_up, _proxy, addr, url) = setup("/big.m3u8").await;
            assert_eq!(request(addr, "GET", &path_of(&url), &[]).await.status, 502);
        }

        #[tokio::test]
        async fn rewrites_bom_m3u_and_gzipped_playlists() {
            for path in ["/bom.m3u8", "/list.m3u", "/gz.m3u8"] {
                let (_up, _proxy, addr, url) = setup(path).await;
                let token = path_of(&url).split('/').nth(2).unwrap().to_owned();
                let r = request(addr, "GET", &path_of(&url), &[]).await;
                assert_eq!(r.status, 200, "{path}: {}", r.body);
                assert!(r.body.contains(&format!("/p/{token}/0")), "{path} segment proxied: {}", r.body);
                assert!(!r.body.contains('\u{feff}'), "{path} BOM stripped");
            }
        }

        #[tokio::test]
        async fn expands_ext_x_define_variables() {
            let (_up, _proxy, addr, url) = setup("/def.m3u8").await;
            let token = path_of(&url).split('/').nth(2).unwrap().to_owned();
            let r = request(addr, "GET", &path_of(&url), &[]).await;
            assert_eq!(r.status, 200, "{}", r.body);
            assert!(r.body.contains(&format!("/p/{token}/0")), "defined segment proxied: {}", r.body);
            assert!(!r.body.contains("{$cdn}"), "variable expanded: {}", r.body);
        }

        #[tokio::test]
        async fn keeps_one_token_per_cast_and_revokes_it() {
            let (upstream, proxy, addr, url) = setup("/feed.ts").await;
            let media = MediaDescriptor::video(format!("http://127.0.0.1:{}/feed.ts", upstream.addr.port()));
            assert_eq!(proxy.activate(1, &media), url, "the same cast keeps its token");
            assert_eq!(request(addr, "GET", &path_of(&url), &[]).await.status, 200);
            let next = proxy.activate(2, &media);
            assert_ne!(next, url);
            assert_eq!(request(addr, "GET", &path_of(&url), &[]).await.status, 404, "replaced cast token revoked");
            assert_eq!(request(addr, "GET", &path_of(&next), &[]).await.status, 200);
            proxy.revoke();
            assert_eq!(request(addr, "GET", &path_of(&next), &[]).await.status, 404, "closed cast token revoked");
        }
        #[tokio::test]
        async fn query_defined_variables_follow_the_current_playlist() {
            let (_up, _proxy, addr, url) = setup("/defmaster.m3u8").await;
            let token = path_of(&url).split('/').nth(2).unwrap().to_owned();
            let master = request(addr, "GET", &path_of(&url), &[]).await;
            assert_eq!(master.status, 200, "{}", master.body);
            let hi = request(addr, "GET", &format!("/p/{token}/0"), &[]).await;
            assert!(hi.body.contains(&format!("/p/{token}/2")), "720p segment registered: {}", hi.body);
            assert_eq!(request(addr, "GET", &format!("/p/{token}/2"), &[]).await.body, "DATA:/seg720.ts");
            let lo = request(addr, "GET", &format!("/p/{token}/1"), &[]).await;
            assert!(lo.body.contains(&format!("/p/{token}/3")), "480p segment registered after switch: {}", lo.body);
            assert_eq!(request(addr, "GET", &format!("/p/{token}/3"), &[]).await.body, "DATA:/seg480.ts");
        }

        #[tokio::test]
        async fn expands_query_defined_variables() {
            let (_up, _proxy, addr, url) = setup("/defq.m3u8?quality=720").await;
            let token = path_of(&url).split('/').nth(2).unwrap().to_owned();
            let r = request(addr, "GET", &path_of(&url), &[]).await;
            assert_eq!(r.status, 200, "{}", r.body);
            assert!(r.body.contains(&format!("/p/{token}/0")), "query-defined segment proxied: {}", r.body);
            let seg = request(addr, "GET", &format!("/p/{token}/0"), &[]).await;
            assert_eq!(seg.body, "DATA:/seg720.ts");
        }

        #[tokio::test]
        async fn refuses_names_resolving_to_loopback() {
            let upstream = start_upstream().await;
            let (proxy, listener) = Proxy::bind().await.unwrap();
            let addr = proxy.addr();
            let (sender, stop) = watch::channel(false);
            let served = proxy.clone();
            tokio::spawn(async move {
                let _sender = sender;
                super::serve_listener(listener, served, stop).await;
            });
            let media = MediaDescriptor::video(format!("http://localhost:{}/feed.ts", upstream.addr.port()));
            let url = proxy.activate(1, &media);
            assert_eq!(request(addr, "GET", &path_of(&url), &[]).await.status, 502);
        }
    }
}

pub(crate) use imp::{eligible, serve_listener, Proxy};

/// Mobile stub: the proxy is a desktop/WebView facility (ME-117) and
/// mobile hosts never enable it, so loads pass through untouched and no
/// TLS client is linked into mobile builds.
#[cfg(any(target_os = "android", target_os = "ios"))]
mod imp {
    use castable_core::MediaDescriptor;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio::sync::watch;

    pub(crate) struct Proxy;

    impl Proxy {
        pub(crate) async fn bind() -> std::io::Result<(Arc<Self>, TcpListener)> {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            Ok((Arc::new(Self), listener))
        }

        pub(crate) fn addr(&self) -> SocketAddr {
            SocketAddr::from(([127, 0, 0, 1], 0))
        }

        pub(crate) fn activate(&self, _gen: u64, media: &MediaDescriptor) -> String {
            media.url.clone()
        }

        pub(crate) fn revoke(&self) {}
    }

    pub(crate) fn eligible(_media: &MediaDescriptor) -> bool {
        false
    }

    pub(crate) async fn serve_listener(_listener: TcpListener, _proxy: Arc<Proxy>, mut stop: watch::Receiver<bool>) {
        let _ = stop.changed().await;
    }
}

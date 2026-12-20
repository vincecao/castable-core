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
//!   them. The HTTP client's DNS resolver then filters loopback and
//!   unspecified answers at connect time, so validation and connection use
//!   the same answer with no rebind gap.
//! - The listener binds 127.0.0.1 only, peers must be loopback, and every
//!   path carries an unguessable per-cast token, so other web pages and LAN
//!   devices cannot drive it. The token is revoked when the cast is
//!   replaced or closed.
//! - Bounds: at most 64 client connections and 16 concurrent upstream
//!   fetches, 10 s to connect, 15 s to upstream response headers, 30 s
//!   between streamed chunks, 5 redirects, playlists buffered up to 2 MiB
//!   (media streams through chunk by chunk, never buffered whole), and a
//!   least-recently-used registry of at most 16384 playlist-referenced URLs
//!   or 8 MiB of URL bytes per cast.
//! - The page's `Origin`, `Cookie` and `Authorization` are never forwarded
//!   upstream, and upstream `Set-Cookie` is never forwarded back. The only
//!   sender-supplied request headers sent on are the descriptor's Referer
//!   and User-Agent, which exist for exactly that. Without a descriptor
//!   User-Agent, the WebView's own playback User-Agent is preserved. URLs
//!   are never logged.

//!
//! Desktop/WebView only: on Android/iOS this module is a stub (loads pass
//! through) and reqwest is not linked, so mobile builds gain no TLS stack.

const PROXY_PATH_PREFIX: &str = "/p/";

/// The loopback proxy URL with its bearer path hidden, when `url` is one.
/// Redaction is deliberately independent of whether the rest of the path is
/// well-formed: a malformed proxy URL must not make a token loggable.
pub(crate) fn redacted_proxy_url(url: &str) -> Option<String> {
    let (origin, _) = url.split_once(PROXY_PATH_PREFIX)?;
    origin.starts_with("http://127.0.0.1:").then(|| format!("{origin}/p/…"))
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod imp {
    use super::PROXY_PATH_PREFIX;
    use crate::StreamProxyMode;
    use bytes::Bytes;
    use castable_core::{extension, web_url, MediaDescriptor, MediaKind};
    use http_body_util::combinators::BoxBody;
    use http_body_util::{BodyExt, Full, StreamBody};
    use hyper::body::{Frame, Incoming};
    use hyper::header::{HeaderMap, HeaderValue, CONTENT_LENGTH, CONTENT_TYPE, ORIGIN, VARY};
    use hyper::{Method, Request, Response, StatusCode};
    use reqwest::dns::{Addrs, Name, Resolve, Resolving};
    use std::collections::{BTreeSet, HashMap};
    use std::fmt;
    use std::io;
    use std::net::{IpAddr, SocketAddr};
    use std::pin::Pin;
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};

    type BoxError = Box<dyn std::error::Error + Send + Sync>;
    type Resp = Response<BoxBody<Bytes, BoxError>>;
    type PlaylistVariables = HashMap<String, String>;

    /// One concrete variable declaration, plus the playlist line that made it.
    /// The position enforces the specification's no-forward-reference rule
    /// without letting definitions persist across playlist reloads.
    struct VariableDefinition {
        value: String,
        position: usize,
    }

    type VariableDefinitions = HashMap<String, VariableDefinition>;

    /// The immutable context one playlist rewrite registers URIs within.
    struct PlaylistRewrite<'a> {
        token: &'a str,
        base: &'a reqwest::Url,
        definitions: &'a VariableDefinitions,
        in_multivariant: bool,
    }

    /// The parsed shape of the three valid `EXT-X-DEFINE` forms. Every form
    /// resolves to a concrete value before the rewritten playlist is emitted.
    enum DefineForm {
        Value { name: String, value: String },
        Import { name: String },
        QueryParam { name: String },
        Invalid,
    }

    /// The proxy a descriptor's loads are rewritten to, when enabled.
    pub(crate) struct Proxy {
        port: u16,
        mode: StreamProxyMode,
        client: reqwest::Client,
        session: Mutex<Option<Session>>,
        upstream: Arc<Semaphore>,
    }

    /// A playlist-referenced URL. Indices are never reused; eviction removes
    /// the least-recently-used entry while old proxy paths simply become 404.
    struct Entry {
        url: Arc<str>,
        referenced_by_multivariant: bool,
        last_used: u64,
    }

    struct Session {
        token: String,
        gen: u64,
        main: String,
        main_url: reqwest::Url,
        main_is_hls: bool,
        referer: Option<String>,
        user_agent: Option<String>,
        /// Variables declared by the current multivariant playlist. Media
        /// playlists may import them; there is one active multivariant root
        /// per cast, so this does not accumulate per playlist reload.
        multivariant_variables: Option<PlaylistVariables>,
        /// Playlist-referenced URLs by stable index. A request names an index;
        /// it can never name a URL of its own.
        entries: HashMap<u64, Entry>,
        entry_indices: HashMap<Arc<str>, u64>,
        /// `(last_used, index)`, so eviction is oldest-first without scanning.
        lru: BTreeSet<(u64, u64)>,
        next_entry: u64,
        entry_bytes: usize,
        use_clock: u64,
    }

    impl Session {
        fn new(token: String, gen: u64, media: &MediaDescriptor, main_url: reqwest::Url) -> Self {
            let header = |name: &str| {
                media
                    .headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map(|(_, v)| v.clone())
                    .filter(|v| !v.trim().is_empty())
            };
            Self {
                token,
                gen,
                main: media.url.clone(),
                main_is_hls: media.format() == Some("hls"),
                main_url,
                referer: header("referer"),
                user_agent: header("user-agent"),
                multivariant_variables: None,
                entries: HashMap::new(),
                entry_indices: HashMap::new(),
                lru: BTreeSet::new(),
                next_entry: 0,
                entry_bytes: 0,
                use_clock: 0,
            }
        }

        fn touch_entry(&mut self, index: u64) {
            let Some(entry) = self.entries.get_mut(&index) else { return };
            self.lru.remove(&(entry.last_used, index));
            self.use_clock += 1;
            entry.last_used = self.use_clock;
            self.lru.insert((entry.last_used, index));
        }

        fn evict_oldest_entry(&mut self) -> bool {
            let Some(key) = self.lru.first().copied() else { return false };
            self.lru.remove(&key);
            let Some(entry) = self.entries.remove(&key.1) else { return false };
            self.entry_indices.remove(&entry.url);
            self.entry_bytes = self.entry_bytes.saturating_sub(entry.url.len());
            true
        }

        fn ensure_entry_capacity(&mut self, bytes: usize) -> bool {
            if bytes > MAX_ENTRY_BYTES {
                return false;
            }
            while self.entries.len() >= MAX_ENTRIES || self.entry_bytes.saturating_add(bytes) > MAX_ENTRY_BYTES {
                if !self.evict_oldest_entry() {
                    return false;
                }
            }
            true
        }

        fn insert_entry(&mut self, url: reqwest::Url, referenced_by_multivariant: bool) -> u64 {
            let url: Arc<str> = url.as_str().into();
            let index = self.next_entry;
            self.next_entry += 1;
            self.use_clock += 1;
            let last_used = self.use_clock;
            self.entry_bytes += url.len();
            self.entry_indices.insert(url.clone(), index);
            self.entries.insert(index, Entry { url, referenced_by_multivariant, last_used });
            self.lru.insert((last_used, index));
            index
        }
    }

    /// What one proxied request is allowed to fetch, copied out of the session
    /// so no lock is held across an upstream fetch.
    enum SnapshotTarget {
        Main { is_hls: bool },
        Entry { referenced_by_multivariant: bool },
    }

    struct Snapshot {
        url: reqwest::Url,
        target: SnapshotTarget,
        referer: Option<String>,
        user_agent: Option<String>,
    }

    impl Snapshot {
        fn is_main_hls(&self) -> bool {
            matches!(&self.target, SnapshotTarget::Main { is_hls: true })
        }
    }

    /// The loopback path grammar in one place: `/p/<token>` for the cast URL
    /// and `/p/<token>/<index>` for a playlist-referenced URL.
    #[derive(Clone, Copy)]
    struct ProxyPath<'a> {
        token: &'a str,
        index: Option<u64>,
    }

    impl<'a> ProxyPath<'a> {
        fn parse(path: &'a str) -> Option<Self> {
            let rest = path.strip_prefix(PROXY_PATH_PREFIX)?;
            let (token, index) = match rest.split_once('/') {
                None => (rest, None),
                Some((token, "")) => (token, None),
                Some((token, index)) if !index.contains('/') => (token, Some(index.parse().ok()?)),
                _ => return None,
            };
            (!token.is_empty()).then_some(Self { token, index })
        }
    }

    impl fmt::Display for ProxyPath<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}{}", PROXY_PATH_PREFIX, self.token)?;
            if let Some(index) = self.index {
                write!(f, "/{index}")?;
            }
            Ok(())
        }
    }

    fn proxy_path(token: &str, index: Option<u64>) -> String {
        ProxyPath { token, index }.to_string()
    }

    /// DNS resolution used for every upstream connection. Filtering happens
    /// inside the resolver so the validated addresses are the very addresses
    /// reqwest connects to; there is no lookup/connect rebind gap.
    struct LoopbackShieldResolver;

    impl Resolve for LoopbackShieldResolver {
        fn resolve(&self, name: Name) -> Resolving {
            let host = name.as_str().to_owned();
            Box::pin(async move {
                let resolved = tokio::net::lookup_host((host.as_str(), 0)).await?;
                let allowed: Vec<SocketAddr> = resolved.filter(|addr| !forbidden_destination_ip(addr.ip())).collect();
                if allowed.is_empty() {
                    return Err(Box::new(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "upstream host resolved only to loopback or unspecified addresses",
                    )) as BoxError);
                }
                Ok(Box::new(allowed.into_iter()) as Addrs)
            })
        }
    }

    const MAX_CONNECTIONS: usize = 64;
    const MAX_UPSTREAM: usize = 16;
    const MAX_ENTRIES: usize = 16384;
    const MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;
    const MAX_PLAYLIST: usize = 2 * 1024 * 1024;
    const MAX_REDIRECTS: usize = 5;
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
    const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
    const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
    const CLIENT_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

    /// Whether a load goes through the proxy in `mode`: a labelled web URL
    /// (the same labelling `MediaDescriptor::format` gives the logs), never an
    /// image. Everything else plays exactly as before.
    pub(crate) fn eligible(media: &MediaDescriptor, mode: StreamProxyMode) -> bool {
        let labelled = match mode {
            StreamProxyMode::Disabled => false,
            StreamProxyMode::HlsAndMpegTs => matches!(media.format(), Some("hls" | "mpegts")),
            StreamProxyMode::MpegTsOnly => media.format() == Some("mpegts"),
        };
        media.kind != MediaKind::Image && labelled && web_url(&media.url).is_some()
    }

    impl Proxy {
        pub(crate) async fn bind(mode: StreamProxyMode) -> io::Result<(Arc<Self>, TcpListener)> {
            let client = reqwest::Client::builder()
                // Redirects are followed by hand in `fetch`, so each hop gets
                // the host rule a cast URL gets. DNS answers are filtered in
                // the resolver itself, closing the lookup/connect rebind gap.
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(CONNECT_TIMEOUT)
                .dns_resolver(Arc::new(LoopbackShieldResolver))
                .build()
                .map_err(|e| io::Error::other(format!("stream proxy client: {e}")))?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let port = listener.local_addr()?.port();
            Ok((
                Arc::new(Self {
                    port,
                    mode,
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

        pub(crate) fn eligible(&self, media: &MediaDescriptor) -> bool {
            eligible(media, self.mode)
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
                *session = Some(Session::new(uuid::Uuid::new_v4().simple().to_string(), gen, media, main_url));
            }
            let token = &session.as_ref().expect("session just registered").token;
            format!("http://127.0.0.1:{}{}", self.port, proxy_path(token, None))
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
        fn snapshot(&self, token: &str, index: Option<u64>) -> Option<Snapshot> {
            let mut session = self.lock();
            let s = session.as_mut()?;
            if s.token != token {
                return None;
            }
            let (url, target) = match index {
                None => (s.main_url.clone(), SnapshotTarget::Main { is_hls: s.main_is_hls }),
                Some(index) => {
                    s.touch_entry(index);
                    let entry = s.entries.get(&index)?;
                    (
                        reqwest::Url::parse(entry.url.as_ref()).ok()?,
                        SnapshotTarget::Entry { referenced_by_multivariant: entry.referenced_by_multivariant },
                    )
                }
            };
            Some(Snapshot { url, target, referer: s.referer.clone(), user_agent: s.user_agent.clone() })
        }

        /// Registers a playlist-referenced URL and returns its proxy path, or
        /// `None` when the proxy will not fetch it (left as written, for the
        /// player to fetch or fail as it would have without a proxy). When the
        /// registry is full, the least-recently-used URL is evicted instead of
        /// exhausting every later live-playlist reload.
        fn register(
            &self,
            session: &mut Session,
            uri: &str,
            position: usize,
            rewrite: &PlaylistRewrite<'_>,
        ) -> Option<String> {
            if uri.starts_with("data:") || uri.starts_with("blob:") {
                return None;
            }
            let expanded = expand_defines(uri, rewrite.definitions, position)?;
            let url = rewrite.base.join(&expanded).ok()?;
            if !fetchable(&url, rewrite.base) {
                return None;
            }
            if let Some(index) = session.entry_indices.get(url.as_str()).copied() {
                if rewrite.in_multivariant {
                    if let Some(entry) = session.entries.get_mut(&index) {
                        entry.referenced_by_multivariant = true;
                    }
                }
                session.touch_entry(index);
                return Some(proxy_path(rewrite.token, Some(index)));
            }
            if !session.ensure_entry_capacity(url.as_str().len()) {
                return None;
            }
            let index = session.insert_entry(url, rewrite.in_multivariant);
            Some(proxy_path(rewrite.token, Some(index)))
        }

        /// Rewrites a playlist body: segment, variant, key, map and subtitle
        /// URIs become proxy paths. `EXT-X-DEFINE` declarations are resolved
        /// for this one playlist load and re-emitted as concrete NAME/VALUE
        /// declarations, so the player does not depend on the original query
        /// string or multivariant context that the opaque proxy URL no longer
        /// carries. Runs under the session lock so indices stay consistent
        /// while other requests register theirs.
        fn rewrite_playlist(&self, token: &str, snap: &Snapshot, base: &reqwest::Url, text: &str) -> String {
            let mut session = self.lock();
            let Some(s) = session.as_mut() else { return text.to_owned() };
            if s.token != token {
                return text.to_owned();
            }
            let importable = match &snap.target {
                SnapshotTarget::Entry { referenced_by_multivariant: true } => s.multivariant_variables.as_ref(),
                _ => None,
            };
            let mut definitions = VariableDefinitions::new();
            let mut define_replacements: HashMap<usize, String> = HashMap::new();
            for (position, raw) in text.split_inclusive('\n').enumerate() {
                let (line, _) = playlist_line(raw);
                let Some(attrs) = line.strip_prefix("#EXT-X-DEFINE:") else { continue };
                let Some((name, value)) = resolve_define(attrs, base, importable) else { continue };
                if !valid_variable_value(&value) || definitions.contains_key(&name) {
                    continue;
                }
                definitions.insert(name.clone(), VariableDefinition { value: value.clone(), position });
                define_replacements.insert(position, format!("#EXT-X-DEFINE:NAME=\"{name}\",VALUE=\"{value}\""));
            }
            let in_multivariant = is_multivariant_playlist(text);
            if in_multivariant {
                s.multivariant_variables = (!definitions.is_empty()).then(|| {
                    definitions
                        .iter()
                        .map(|(name, definition)| (name.clone(), definition.value.clone()))
                        .collect::<PlaylistVariables>()
                });
            }

            let rewrite = PlaylistRewrite { token, base, definitions: &definitions, in_multivariant };
            let mut out = String::with_capacity(text.len());
            for (position, raw) in text.split_inclusive('\n').enumerate() {
                let (line, ending) = playlist_line(raw);
                let rewritten = if line.starts_with("#EXT-X-DEFINE:") {
                    define_replacements.get(&position).cloned().unwrap_or_else(|| line.to_owned())
                } else if line.starts_with('#') {
                    rewrite_uri_attributes(line, |uri| self.register(s, uri, position, &rewrite))
                } else if line.trim().is_empty() {
                    line.to_owned()
                } else {
                    self.register(s, line.trim(), position, &rewrite).unwrap_or_else(|| line.to_owned())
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
                let mut request = self.client.request(method.clone(), url.clone());
                if let Some(user_agent) = &snap.user_agent {
                    request = request.header(reqwest::header::USER_AGENT, user_agent.as_str());
                } else if let Some(user_agent) = req_headers.get(reqwest::header::USER_AGENT) {
                    // Without a sender override, playback upstream should look
                    // like the WebView playback it replaces, not like a new
                    // Castable-specific client some servers will not key on.
                    request = request.header(reqwest::header::USER_AGENT, user_agent.clone());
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

    /// One playlist physical line split from its original line ending.
    fn playlist_line(raw: &str) -> (&str, &str) {
        if let Some(line) = raw.strip_suffix('\n') {
            return match line.strip_suffix('\r') {
                Some(line) => (line, "\r\n"),
                None => (line, "\n"),
            };
        }
        match raw.strip_suffix('\r') {
            Some(line) => (line, "\r"),
            None => (raw, ""),
        }
    }

    /// Splits an HLS attribute list on commas outside quoted strings.
    /// Returned quoted values have their surrounding quotes removed.
    fn parse_attribute_list(attrs: &str) -> Vec<(&str, &str)> {
        let mut parts = Vec::new();
        let mut start = 0;
        let mut quoted = false;
        for (index, byte) in attrs.bytes().enumerate() {
            match byte {
                b'"' => quoted = !quoted,
                b',' if !quoted => {
                    parts.push(&attrs[start..index]);
                    start = index + 1;
                }
                _ => {}
            }
        }
        parts.push(&attrs[start..]);
        parts
            .into_iter()
            .filter_map(|part| {
                let (name, value) = part.split_once('=')?;
                let value = value.trim();
                let value = if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
                    &value[1..value.len() - 1]
                } else {
                    value
                };
                Some((name.trim(), value))
            })
            .collect()
    }

    fn parse_define_form(attrs: &str) -> DefineForm {
        let attrs = parse_attribute_list(attrs);
        let attr = |key: &str| attrs.iter().find(|(name, _)| *name == key).map(|(_, value)| *value);
        match (attr("NAME"), attr("IMPORT"), attr("QUERYPARAM")) {
            (Some(name), None, None) => match attr("VALUE") {
                Some(value) => DefineForm::Value { name: name.to_owned(), value: value.to_owned() },
                None => DefineForm::Invalid,
            },
            (None, Some(name), None) => DefineForm::Import { name: name.to_owned() },
            (None, None, Some(name)) => DefineForm::QueryParam { name: name.to_owned() },
            _ => DefineForm::Invalid,
        }
    }

    fn valid_variable_name(name: &str) -> bool {
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }

    fn valid_variable_value(value: &str) -> bool {
        !value.contains(['"', '\r', '\n'])
    }

    fn query_parameter(url: &reqwest::Url, name: &str) -> Option<String> {
        url.query_pairs().find(|(key, _)| key.as_ref() == name).map(|(_, value)| value.into_owned())
    }

    /// Resolves the one valid definition form a define tag may carry. Invalid
    /// or unresolvable tags are left untouched so the player fails them as a
    /// playlist error instead of silently receiving a wrong substitution.
    fn resolve_define(
        attrs: &str,
        playlist_url: &reqwest::Url,
        importable: Option<&PlaylistVariables>,
    ) -> Option<(String, String)> {
        match parse_define_form(attrs) {
            DefineForm::Value { name, value } if valid_variable_name(&name) => Some((name, value)),
            DefineForm::Import { name } if valid_variable_name(&name) => {
                importable?.get(&name).map(|value| (name, value.clone()))
            }
            DefineForm::QueryParam { name } if valid_variable_name(&name) => {
                query_parameter(playlist_url, &name).map(|value| (name, value))
            }
            _ => None,
        }
    }

    /// Expands `{$name}` EXT-X-DEFINE variables in a playlist URI. `None`
    /// when a referenced variable is undefined or declared only later: the URI
    /// then stays as written instead of joining to a placeholder URL only we
    /// would fetch. Replacement values are inserted once, never reparsed.
    fn expand_defines(uri: &str, definitions: &VariableDefinitions, position: usize) -> Option<String> {
        if !uri.contains("{$") {
            return Some(uri.to_owned());
        }
        let mut out = String::with_capacity(uri.len());
        let mut rest = uri;
        while let Some(start) = rest.find("{$") {
            let after = &rest[start + 2..];
            let name = &after[..after.find('}')?];
            let definition = definitions.get(name)?;
            if definition.position >= position {
                return None;
            }
            out.push_str(&rest[..start]);
            out.push_str(&definition.value);
            rest = &after[name.len() + 1..];
        }
        out.push_str(rest);
        Some(out)
    }

    fn is_multivariant_playlist(text: &str) -> bool {
        text.lines().any(|line| {
            line.starts_with("#EXT-X-STREAM-INF")
                || line.starts_with("#EXT-X-I-FRAME-STREAM-INF")
                || line.starts_with("#EXT-X-MEDIA:")
        })
    }

    /// Destination addresses a media URL must never resolve to. Canonicalizing
    /// first makes IPv4-mapped IPv6 loopback (`::ffff:127.0.0.1`) compare as
    /// the IPv4 loopback it really is.
    fn forbidden_destination_ip(ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        ip.is_loopback() || ip.is_unspecified()
    }

    fn looks_like_playlist_url(url: &str) -> bool {
        matches!(extension(url).as_str(), "m3u8" | "m3u")
    }

    fn is_playlist(snap: &Snapshot, response: &reqwest::Response) -> bool {
        if snap.is_main_hls() {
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
        let Some(proxy_target) = ProxyPath::parse(path) else {
            return with_cors(empty(StatusCode::NOT_FOUND), &req_headers);
        };
        let Some(snap) = proxy.snapshot(proxy_target.token, proxy_target.index) else {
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
        let suppress_range = snap.is_main_hls() || looks_like_playlist_url(snap.url.as_str());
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
            let rewritten = Bytes::from(proxy.rewrite_playlist(proxy_target.token, &snap, upstream.url(), text));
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
        spawn_upstream_pump(upstream, permit, tx, BODY_IDLE_TIMEOUT);
        let mut r = Response::new(BoxBody::new(StreamBody::new(BodyStream { rx })));
        *r.status_mut() = status;
        *r.headers_mut() = response_headers;
        with_cors(r, &req_headers)
    }

    /// Pumps an upstream media body into the downstream response. End of
    /// stream stays silent (a clean EOF), while an upstream chunk error or an
    /// idle timeout is forwarded as a body error so a length-less stream does
    /// not look complete when it failed.
    fn spawn_upstream_pump(
        mut upstream: reqwest::Response,
        permit: OwnedSemaphorePermit,
        tx: mpsc::Sender<Result<Frame<Bytes>, BoxError>>,
        idle_timeout: Duration,
    ) {
        tokio::spawn(async move {
            let _permit = permit;
            loop {
                match tokio::time::timeout(idle_timeout, upstream.chunk()).await {
                    Ok(Ok(Some(chunk))) => {
                        if tx.send(Ok(Frame::data(chunk))).await.is_err() {
                            return;
                        }
                    }
                    Ok(Ok(None)) => return,
                    Ok(Err(error)) => {
                        let _ = tx.send(Err(Box::new(error) as BoxError)).await;
                        return;
                    }
                    Err(_) => {
                        let error = io::Error::new(io::ErrorKind::TimedOut, "upstream body idle timeout");
                        let _ = tx.send(Err(Box::new(error) as BoxError)).await;
                        return;
                    }
                }
            }
        });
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
        let mut accept_failures = 0u32;
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                _ = connections.join_next(), if !connections.is_empty() => {},
                accepted = listener.accept() => {
                    let (stream, peer) = match accepted {
                        Ok(accepted) => {
                            accept_failures = 0;
                            accepted
                        }
                        Err(error) => {
                            accept_failures = accept_failures.saturating_add(1);
                            let backoff = Duration::from_millis(25 * (1 << accept_failures.min(5)));
                            tracing::debug!(
                                error = %error,
                                consecutive = accept_failures,
                                backoff_ms = backoff.as_millis() as u64,
                                "stream proxy accept failed"
                            );
                            tokio::time::sleep(backoff).await;
                            continue;
                        }
                    };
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
            "/nested/variant.m3u8" => fixed(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nsegnested.ts\n#EXT-X-ENDLIST\n",
            ),
            "/playlist" => fixed("HTTP/1.1 200 OK", &[("Content-Type", "application/vnd.apple.mpegurl")], VARIANT.as_bytes()),
            "/ll.m3u8" => fixed(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n#EXT-X-PART:DURATION=0.5,URI=\"part0.ts\"\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part1.ts\"\n",
            ),
            "/big.m3u8" => {
                let mut body = b"#EXTM3U\n".to_vec();
                body.resize(MAX_PLAYLIST + 16, b'x');
                fixed("HTTP/1.1 200 OK", &[("Content-Type", "application/vnd.apple.mpegurl")], &body)
            }
            "/redir.ts" => b"HTTP/1.1 302 Found\r\nLocation: /feed.ts\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            "/redir-evil.ts" => b"HTTP/1.1 302 Found\r\nLocation: http://localhost:9/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            "/redir-hls.m3u8" => b"HTTP/1.1 302 Found\r\nLocation: /nested/variant.m3u8\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            "/redir-defq.m3u8" => b"HTTP/1.1 302 Found\r\nLocation: /defq.m3u8?q=720\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            "/seg1.ts" if range == Some("bytes=2-5") => fixed(
                "HTTP/1.1 206 Partial Content",
                &[("Content-Type", "video/mp2t"), ("Content-Range", "bytes 2-5/9"), ("Accept-Ranges", "bytes")],
                b"2345",
            ),
            p if p.starts_with("/seg") || p.starts_with("/part") || p == "/nested/segnested.ts" || p == "/absseg.ts" || p == "/key.bin" || p == "/init.mp4" => {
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
                b"#EXTM3U\n#EXT-X-DEFINE:QUERYPARAM=\"q\"\n#EXTINF:4,\nseg{$q}.ts\n#EXT-X-ENDLIST\n",
            ),
            "/defmaster.m3u8" => fixed(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nvariantq.m3u8?q=720\n#EXT-X-STREAM-INF:BANDWIDTH=2\nvariantq.m3u8?q=480\n",
            ),
            "/variantq.m3u8" => fixed(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-DEFINE:QUERYPARAM=\"q\"\n#EXTINF:4,\nseg{$q}.ts\n#EXT-X-ENDLIST\n",
            ),
            "/defimportmaster.m3u8" => fixed(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-DEFINE:QUERYPARAM=\"quality\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\ndefimportvariant.m3u8\n",
            ),
            "/defimportvariant.m3u8" => fixed(
                "HTTP/1.1 200 OK",
                &[("Content-Type", "application/vnd.apple.mpegurl")],
                b"#EXTM3U\n#EXT-X-DEFINE:IMPORT=\"quality\"\n#EXTINF:4,\nseg{$quality}.ts\n#EXT-X-ENDLIST\n",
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
            setup_with_headers(main_path, &[]).await
        }

        async fn setup_with_headers(
            main_path: &str,
            headers: &[(&str, &str)],
        ) -> (Upstream, Arc<Proxy>, SocketAddr, String) {
            let upstream = start_upstream().await;
            let (proxy, listener) = Proxy::bind(StreamProxyMode::HlsAndMpegTs).await.unwrap();
            let addr = proxy.addr();
            let (sender, stop) = watch::channel(false);
            let served = proxy.clone();
            tokio::spawn(async move {
                let _sender = sender;
                super::serve_listener(listener, served, stop).await;
            });
            let mut media = MediaDescriptor::video(format!("http://127.0.0.1:{}{}", upstream.addr.port(), main_path));
            for (name, value) in headers {
                media.headers.insert((*name).to_owned(), (*value).to_owned());
            }
            let proxy_url = proxy.activate(1, &media);
            (upstream, proxy, addr, proxy_url)
        }

        #[test]
        fn eligible_only_labels_the_modes_web_urls() {
            let ts = MediaDescriptor::video("https://media.example.com/a.ts");
            let hls = MediaDescriptor::video("https://media.example.com/a.m3u8");
            let mts = MediaDescriptor::video("https://media.example.com/a.mts");
            let mp2t_params = MediaDescriptor::from_url_and_mime(
                "https://media.example.com/live",
                Some("video/mp2t; codecs=avc1".into()),
            );
            let dlna_ts = MediaDescriptor::from_url_and_mime(
                "https://media.example.com/live",
                Some("video/vnd.dlna.mpeg-tts".into()),
            );
            let mp2t = MediaDescriptor::from_url_and_mime("https://media.example.com/live", Some("video/mp2t".into()));
            for media in [&ts, &mts, &mp2t_params, &dlna_ts, &mp2t] {
                assert!(eligible(media, StreamProxyMode::HlsAndMpegTs));
                assert!(eligible(media, StreamProxyMode::MpegTsOnly));
                assert!(!eligible(media, StreamProxyMode::Disabled));
            }
            assert!(eligible(&hls, StreamProxyMode::HlsAndMpegTs));
            assert!(!eligible(&hls, StreamProxyMode::MpegTsOnly));
            assert!(!eligible(
                &MediaDescriptor::video("https://media.example.com/a.mp4"),
                StreamProxyMode::HlsAndMpegTs
            ));
            assert!(!eligible(&MediaDescriptor::video("http://127.0.0.1:8080/a.ts"), StreamProxyMode::HlsAndMpegTs));
            let mut image = MediaDescriptor::video("https://media.example.com/a.ts");
            image.kind = MediaKind::Image;
            assert!(!eligible(&image, StreamProxyMode::HlsAndMpegTs));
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
            for path in ["/bom.m3u8", "/list.m3u", "/playlist", "/gz.m3u8"] {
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
            assert!(
                r.body.contains("#EXT-X-DEFINE:NAME=\"cdn\",VALUE=\"https://cdn.example.com\""),
                "concrete define emitted: {}",
                r.body
            );
            assert!(!r.body.contains("{$cdn}"), "variable expanded: {}", r.body);
        }

        #[tokio::test]
        async fn redirected_playlists_resolve_relative_urls_and_query_variables_from_the_final_url() {
            let (_up, _proxy, addr, url) = setup("/redir-hls.m3u8").await;
            let token = path_of(&url).split('/').nth(2).unwrap().to_owned();
            let playlist = request(addr, "GET", &path_of(&url), &[]).await;
            assert_eq!(playlist.status, 200, "{}", playlist.body);
            assert!(
                playlist.body.contains(&format!("/p/{token}/0")),
                "redirected segment registered: {}",
                playlist.body
            );
            assert_eq!(request(addr, "GET", &format!("/p/{token}/0"), &[]).await.body, "DATA:/nested/segnested.ts");

            let (_up, _proxy, addr, url) = setup("/redir-defq.m3u8").await;
            let token = path_of(&url).split('/').nth(2).unwrap().to_owned();
            let playlist = request(addr, "GET", &path_of(&url), &[]).await;
            assert_eq!(playlist.status, 200, "{}", playlist.body);
            assert!(
                playlist.body.contains("#EXT-X-DEFINE:NAME=\"q\",VALUE=\"720\""),
                "queryparam resolved against the final redirected playlist URL: {}",
                playlist.body
            );
            assert_eq!(request(addr, "GET", &format!("/p/{token}/0"), &[]).await.body, "DATA:/seg720.ts");
        }

        #[tokio::test]
        async fn rewrites_low_latency_part_and_preload_hint_uris() {
            let (_up, _proxy, addr, url) = setup("/ll.m3u8").await;
            let token = path_of(&url).split('/').nth(2).unwrap().to_owned();
            let playlist = request(addr, "GET", &path_of(&url), &[]).await;
            assert_eq!(playlist.status, 200, "{}", playlist.body);
            for index in 0..=1 {
                assert!(
                    playlist.body.contains(&format!("/p/{token}/{index}")),
                    "LL-HLS entry {index}: {}",
                    playlist.body
                );
                assert_eq!(
                    request(addr, "GET", &format!("/p/{token}/{index}"), &[]).await.body,
                    format!("DATA:/part{index}.ts")
                );
            }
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
            let (_up, _proxy, addr, url) = setup("/defq.m3u8?q=720").await;
            let token = path_of(&url).split('/').nth(2).unwrap().to_owned();
            let r = request(addr, "GET", &path_of(&url), &[]).await;
            assert_eq!(r.status, 200, "{}", r.body);
            assert!(r.body.contains(&format!("/p/{token}/0")), "query-defined segment proxied: {}", r.body);
            assert!(
                r.body.contains("#EXT-X-DEFINE:NAME=\"q\",VALUE=\"720\""),
                "queryparam emitted as concrete value: {}",
                r.body
            );
            assert!(!r.body.contains("QUERYPARAM"), "opaque proxy URL need not carry the original query: {}", r.body);
            let seg = request(addr, "GET", &format!("/p/{token}/0"), &[]).await;
            assert_eq!(seg.body, "DATA:/seg720.ts");
        }

        #[tokio::test]
        async fn imports_multivariant_variables_into_media_playlists() {
            let (_up, _proxy, addr, url) = setup("/defimportmaster.m3u8?quality=720").await;
            let token = path_of(&url).split('/').nth(2).unwrap().to_owned();
            let master = request(addr, "GET", &path_of(&url), &[]).await;
            assert_eq!(master.status, 200, "{}", master.body);
            assert!(
                master.body.contains("#EXT-X-DEFINE:NAME=\"quality\",VALUE=\"720\""),
                "multivariant queryparam emitted as concrete value: {}",
                master.body
            );
            let variant = request(addr, "GET", &format!("/p/{token}/0"), &[]).await;
            assert_eq!(variant.status, 200, "{}", variant.body);
            assert!(
                variant.body.contains("#EXT-X-DEFINE:NAME=\"quality\",VALUE=\"720\""),
                "import emitted as concrete value hls.js can parse: {}",
                variant.body
            );
            assert!(
                !variant.body.contains("IMPORT"),
                "import context hidden from the opaque proxy URL: {}",
                variant.body
            );
            assert!(variant.body.contains(&format!("/p/{token}/1")), "imported segment registered: {}", variant.body);
            assert_eq!(request(addr, "GET", &format!("/p/{token}/1"), &[]).await.body, "DATA:/seg720.ts");
        }

        #[tokio::test]
        async fn define_variables_do_not_persist_across_playlist_reloads() {
            let (proxy, _listener) = Proxy::bind(StreamProxyMode::HlsAndMpegTs).await.unwrap();
            let media = MediaDescriptor::video("https://media.example.com/index.m3u8");
            let url = proxy.activate(1, &media);
            let token = url.rsplit('/').next().unwrap().to_owned();
            let snap = proxy.snapshot(&token, None).unwrap();
            let base = reqwest::Url::parse(&media.url).unwrap();
            let first = proxy.rewrite_playlist(
                &token,
                &snap,
                &base,
                "#EXTM3U\n#EXT-X-DEFINE:NAME=\"cdn\",VALUE=\"https://cdn.example.com\"\n{$cdn}/seg.ts\n",
            );
            assert!(first.contains(&format!("/p/{token}/0")), "first load registered: {first}");
            let second = proxy.rewrite_playlist(&token, &snap, &base, "#EXTM3U\n{$cdn}/seg.ts\n");
            assert!(second.contains("{$cdn}/seg.ts"), "reload does not inherit the old definition: {second}");
            assert!(!second.contains(&format!("/p/{token}/")), "undefined reload variable was not proxied: {second}");
        }

        #[tokio::test]
        async fn define_variables_do_not_resolve_forward_references() {
            let (proxy, _listener) = Proxy::bind(StreamProxyMode::HlsAndMpegTs).await.unwrap();
            let media = MediaDescriptor::video("https://media.example.com/index.m3u8");
            let url = proxy.activate(1, &media);
            let token = url.rsplit('/').next().unwrap().to_owned();
            let snap = proxy.snapshot(&token, None).unwrap();
            let base = reqwest::Url::parse(&media.url).unwrap();
            let rewritten = proxy.rewrite_playlist(
                &token,
                &snap,
                &base,
                "#EXTM3U\n{$cdn}/seg.ts\n#EXT-X-DEFINE:NAME=\"cdn\",VALUE=\"https://cdn.example.com\"\n",
            );
            assert!(rewritten.contains("{$cdn}/seg.ts"), "forward reference left unresolved: {rewritten}");
        }

        #[tokio::test]
        async fn registry_evicts_oldest_entries_instead_of_exhausting_live_playlists() {
            let (proxy, _listener) = Proxy::bind(StreamProxyMode::HlsAndMpegTs).await.unwrap();
            let media = MediaDescriptor::video("https://media.example.com/index.m3u8");
            let url = proxy.activate(1, &media);
            let token = url.rsplit('/').next().unwrap().to_owned();
            let base = reqwest::Url::parse(&media.url).unwrap();
            let definitions = VariableDefinitions::new();
            let mut first_path = None;
            let mut last_path = None;
            {
                let mut session = proxy.lock();
                let s = session.as_mut().unwrap();
                let rewrite =
                    PlaylistRewrite { token: &token, base: &base, definitions: &definitions, in_multivariant: false };
                for i in 0..=MAX_ENTRIES {
                    let path = proxy.register(s, &format!("seg{i}.ts"), usize::MAX, &rewrite).unwrap();
                    if i == 0 {
                        first_path = Some(path.clone());
                    }
                    last_path = Some(path);
                }
                assert_eq!(s.entries.len(), MAX_ENTRIES);
                assert!(s.entry_bytes <= MAX_ENTRY_BYTES);
            }
            let first_index = ProxyPath::parse(first_path.as_deref().unwrap()).unwrap().index.unwrap();
            let last_index = ProxyPath::parse(last_path.as_deref().unwrap()).unwrap().index.unwrap();
            assert!(first_index != last_index, "indices are stable and never reused");
            assert!(proxy.snapshot(&token, Some(first_index)).is_none(), "oldest entry evicted");
            assert!(proxy.snapshot(&token, Some(last_index)).is_some(), "new live-window entry remains");
        }

        #[tokio::test]
        async fn forwards_the_webview_user_agent_without_a_sender_override() {
            let (upstream, _proxy, addr, url) = setup("/feed.ts").await;
            let r = request(addr, "GET", &path_of(&url), &[("User-Agent", "WebViewTest/1.0")]).await;
            assert_eq!(r.status, 200);
            let seen = upstream.seen.lock().unwrap().join("\n").to_ascii_lowercase();
            assert!(seen.contains("user-agent: webviewtest/1.0"), "webview ua forwarded: {seen}");
            assert!(!seen.contains("castable/"), "proxy must not replace the playback ua: {seen}");
        }

        #[tokio::test]
        async fn sender_user_agent_overrides_the_webview_user_agent() {
            let (upstream, _proxy, addr, url) = setup_with_headers("/feed.ts", &[("User-Agent", "SenderUA/1.0")]).await;
            let r = request(addr, "GET", &path_of(&url), &[("User-Agent", "WebViewTest/1.0")]).await;
            assert_eq!(r.status, 200);
            let seen = upstream.seen.lock().unwrap().join("\n").to_ascii_lowercase();
            assert!(seen.contains("user-agent: senderua/1.0"), "sender ua wins: {seen}");
            assert!(!seen.contains("webviewtest"), "webview ua not sent alongside sender override: {seen}");
        }

        async fn first_two_pump_outcomes(upstream: reqwest::Response, idle_timeout: Duration) -> (bool, bool) {
            let permits = Arc::new(Semaphore::new(1));
            let permit = permits.try_acquire_owned().unwrap();
            let (tx, mut rx) = mpsc::channel(4);
            spawn_upstream_pump(upstream, permit, tx, idle_timeout);
            let first = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await.unwrap().unwrap();
            let second = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await.unwrap().unwrap();
            (first.is_ok(), second.is_err())
        }

        #[tokio::test]
        async fn upstream_body_errors_do_not_become_clean_eof() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabc")
                    .await
                    .unwrap();
            });
            let upstream = reqwest::Client::new().get(format!("http://{addr}/feed.ts")).send().await.unwrap();
            assert_eq!(first_two_pump_outcomes(upstream, Duration::from_secs(5)).await, (true, true));
        }

        #[tokio::test]
        async fn upstream_idle_timeouts_do_not_become_clean_eof() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n",
                    )
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            let upstream = reqwest::Client::new().get(format!("http://{addr}/feed.ts")).send().await.unwrap();
            assert_eq!(first_two_pump_outcomes(upstream, Duration::from_millis(30)).await, (true, true));
        }

        #[test]
        fn proxy_path_round_trips_and_rejects_extra_segments() {
            let main = proxy_path("token", None);
            let entry = proxy_path("token", Some(42));
            assert_eq!(main, "/p/token");
            assert_eq!(entry, "/p/token/42");
            assert_eq!(ProxyPath::parse(&main).unwrap().index, None);
            assert_eq!(ProxyPath::parse(&entry).unwrap().index, Some(42));
            assert!(ProxyPath::parse("/p/token/1/extra").is_none());
        }

        #[test]
        fn forbidden_destination_ip_canonicalizes_mapped_and_unspecified_addresses() {
            assert!(forbidden_destination_ip("127.0.0.1".parse().unwrap()));
            assert!(forbidden_destination_ip("0.0.0.0".parse().unwrap()));
            assert!(forbidden_destination_ip("::1".parse().unwrap()));
            assert!(forbidden_destination_ip("::".parse().unwrap()));
            assert!(forbidden_destination_ip("::ffff:127.0.0.1".parse().unwrap()));
            assert!(!forbidden_destination_ip("192.0.2.10".parse().unwrap()));
        }

        #[tokio::test]
        async fn refuses_names_resolving_to_loopback() {
            let upstream = start_upstream().await;
            let (proxy, listener) = Proxy::bind(StreamProxyMode::HlsAndMpegTs).await.unwrap();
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

pub(crate) use imp::{serve_listener, Proxy};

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
        pub(crate) async fn bind(_mode: crate::StreamProxyMode) -> std::io::Result<(Arc<Self>, TcpListener)> {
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

        pub(crate) fn eligible(&self, _media: &MediaDescriptor) -> bool {
            false
        }
    }

    pub(crate) async fn serve_listener(_listener: TcpListener, _proxy: Arc<Proxy>, mut stop: watch::Receiver<bool>) {
        let _ = stop.changed().await;
    }
}

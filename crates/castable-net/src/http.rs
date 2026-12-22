//! The HTTP server: device and service descriptions, SOAP control, and GENA
//! subscriptions. Routing is generated from `castable_core::Service`.

use crate::actor::Msg;
use crate::gena::SubscribeRequest;
use bytes::Bytes;
use castable_core::device::DESCRIPTION_PATH;
use castable_core::{soap, Action, DeviceInfo, ErrorCode, Service, UpnpError};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{HeaderValue, CONTENT_TYPE, SERVER};
use hyper::{Method, Request, Response, StatusCode};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

const MAX_BODY: usize = 256 * 1024;
/// How long a control request may take to send its body once its headers are in. hyper's header
/// timeout ends at the headers, so without this a client that announces a body and never sends
/// it (or a phone that drops off Wi-Fi mid-request) would hold one of the few connection slots
/// for good.
const BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub struct Ctx {
    /// The device as it is now: `Handle::rename` changes it.
    pub device: tokio::sync::watch::Receiver<DeviceInfo>,
    pub actor: mpsc::UnboundedSender<Msg>,
    /// The phone-supplied extraction venue the ingestion endpoint fills
    /// (ME-204). Always present; a cast only ever consumes it where the
    /// enhancement machinery exists.
    pub ingest: Arc<crate::ingest::Extractions>,
}

type Resp = Response<Full<Bytes>>;

/// What a request is for, worked out once from method and path.
enum Route {
    Description,
    Scpd(Service),
    Control(Service),
    Subscribe(Service),
    Unsubscribe,
    Ingest,
    NotFound,
}

fn route(method: &Method, path: &str) -> Route {
    if method == Method::GET && path == DESCRIPTION_PATH {
        return Route::Description;
    }
    if method == Method::POST && path == crate::ingest::PATH {
        return Route::Ingest;
    }
    let Some(service) = Service::from_path(path) else { return Route::NotFound };
    match method.as_str() {
        "GET" if path == service.scpd_path() => Route::Scpd(service),
        "POST" if path == service.control_path() => Route::Control(service),
        "SUBSCRIBE" if path == service.event_path() => Route::Subscribe(service),
        "UNSUBSCRIBE" if path == service.event_path() => Route::Unsubscribe,
        _ => Route::NotFound,
    }
}

pub async fn handle(
    req: Request<Incoming>,
    ctx: Arc<Ctx>,
    peer: std::net::SocketAddr,
) -> Result<Resp, std::convert::Infallible> {
    let started = std::time::Instant::now();
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let route = route(&method, &path);
    let changes_state = matches!(route, Route::Control(_) | Route::Subscribe(_) | Route::Unsubscribe | Route::Ingest);
    let resp = if changes_state && from_a_web_page(&req) {
        // A cast app sends no Origin; a browser always does on a POST,
        // cross-site or after DNS rebinding. Without this, any web page a
        // person on the LAN opens could cast to, stop or crash the receiver.
        tracing::info!(peer = %peer.ip(), path = %path, "control refused: request came from a web page");
        empty(StatusCode::FORBIDDEN)
    } else {
        match route {
            Route::Description => xml(StatusCode::OK, ctx.device.borrow().description_xml()),
            Route::Scpd(service) => xml(StatusCode::OK, service.scpd()),
            Route::Control(service) => control(service, req, &ctx, peer).await,
            Route::Subscribe(service) => subscribe(service, &req, &ctx, peer).await,
            Route::Unsubscribe => unsubscribe(&req, &ctx).await,
            Route::Ingest => ingest(req, &ctx, peer).await,
            Route::NotFound => empty(StatusCode::NOT_FOUND),
        }
    };
    tracing::debug!(
        peer = %peer.ip(),
        method = %method,
        path = %path,
        status = resp.status().as_u16(),
        elapsed_us = started.elapsed().as_micros() as u64,
        "http"
    );
    Ok(with_server(resp, &ctx.device.borrow()))
}

async fn control(service: Service, req: Request<Incoming>, ctx: &Ctx, peer: std::net::SocketAddr) -> Resp {
    // Which phone and app sent it: worth a line on every cast.
    let agent = header(&req, "user-agent").unwrap_or("").to_owned();
    let body = match tokio::time::timeout(BODY_TIMEOUT, Limited::new(req.into_body(), MAX_BODY).collect()).await {
        Ok(Ok(b)) => String::from_utf8_lossy(&b.to_bytes()).into_owned(),
        Ok(Err(_)) => return empty(StatusCode::PAYLOAD_TOO_LARGE),
        Err(_) => {
            tracing::info!(peer = %peer.ip(), service = service.id(), "control refused: the request body didn't arrive in time");
            return empty(StatusCode::REQUEST_TIMEOUT);
        }
    };
    let result = async {
        let call = soap::parse_request(&body).inspect_err(|e| {
            let c = ErrorCode::from(e);
            tracing::info!(service = service.id(), code = %c.id(), error = c.name(), category = c.category().name(), summary = c.summary(), upnp = e.code(), bytes = body.len(), "control refused: the request isn't valid SOAP")
        })?;
        let action = Action::parse(service, &call).inspect_err(|e| {
            let c = ErrorCode::from(e);
            tracing::info!(service = service.id(), action = %call.action, code = %c.id(), error = c.name(), category = c.category().name(), summary = c.summary(), upnp = e.code(), "control refused")
        })?;
        if matches!(action, Action::SetUri { .. }) {
            tracing::info!(peer = %peer.ip(), user_agent = %agent, "cast from");
        }
        let (reply, rx) = oneshot::channel();
        ctx.actor.send(Msg::Act { action, reply }).map_err(|_| UpnpError::ActionFailed)?;
        let out = rx.await.map_err(|_| UpnpError::ActionFailed)??;
        Ok::<_, UpnpError>(soap::response(service, &call.action, &out))
    }
    .await;
    match result {
        Ok(xml_body) => with_ext(xml(StatusCode::OK, xml_body)),
        Err(e) => xml(StatusCode::INTERNAL_SERVER_ERROR, soap::fault(&e)),
    }
}

/// `POST /cast` (ME-204): a phone shares a video page link, bare or with the
/// extraction it produced itself. Fire-and-forget: the answer only confirms
/// the cast was admitted and queued, never how playback or enhancement ends.
async fn ingest(req: Request<Incoming>, ctx: &Ctx, peer: std::net::SocketAddr) -> Resp {
    let agent = header(&req, "user-agent").unwrap_or("").to_owned();
    let body = match tokio::time::timeout(
        BODY_TIMEOUT,
        Limited::new(req.into_body(), crate::ingest::MAX_BODY).collect(),
    )
    .await
    {
        Ok(Ok(b)) => String::from_utf8_lossy(&b.to_bytes()).into_owned(),
        Ok(Err(_)) => return empty(StatusCode::PAYLOAD_TOO_LARGE),
        Err(_) => {
            tracing::info!(peer = %peer.ip(), "ingest refused: the request body didn't arrive in time");
            return empty(StatusCode::REQUEST_TIMEOUT);
        }
    };
    let ingestion = match crate::ingest::parse(&body) {
        Ok(ingestion) => ingestion,
        Err(rejection) => {
            tracing::info!(peer = %peer.ip(), user_agent = %agent, reason = rejection.reason(), "ingest refused");
            return text(StatusCode::BAD_REQUEST, rejection.reason());
        }
    };
    let shape = match &ingestion {
        crate::ingest::Ingestion::Link(_) => "link",
        crate::ingest::Ingestion::Bundle { .. } => "bundle",
    };
    match crate::ingest::submit(&ctx.actor, &ctx.ingest, ingestion).await {
        Ok(()) => {
            tracing::info!(peer = %peer.ip(), user_agent = %agent, shape, "ingest cast");
            empty(StatusCode::NO_CONTENT)
        }
        Err(error) => {
            tracing::info!(peer = %peer.ip(), user_agent = %agent, shape, reason = %error, "ingest refused");
            let (status, reason) = match error {
                crate::SenderError::Playback(playback) => (StatusCode::BAD_REQUEST, playback.to_string()),
                crate::SenderError::ReceiverUnavailable => {
                    (StatusCode::SERVICE_UNAVAILABLE, "receiver playback is unavailable".into())
                }
            };
            text(status, &reason)
        }
    }
}

/// Whether a web page sent the request. Browsers add `Origin` to every POST
/// (and to the preflight a SUBSCRIBE would need), and a page can't remove it.
/// A browser extension the person installed (its own `chrome-extension://`,
/// `moz-extension://` or `safari-web-extension://` origin) is a sender like
/// an app and may cast; `null` (a sandboxed frame, a `data:` page) may not.
fn from_a_web_page<B>(req: &Request<B>) -> bool {
    let Some(origin) = req.headers().get(hyper::header::ORIGIN) else { return false };
    let origin = origin.to_str().unwrap_or("null").trim().to_ascii_lowercase();
    !["chrome-extension://", "moz-extension://", "safari-web-extension://"].iter().any(|s| origin.starts_with(s))
}

fn header<'a>(req: &'a Request<Incoming>, name: &str) -> Option<&'a str> {
    req.headers().get(name).and_then(|v| v.to_str().ok())
}

/// SUBSCRIBE: `peer` is where it came from; a new subscription's CALLBACK must point there.
async fn subscribe(service: Service, req: &Request<Incoming>, ctx: &Ctx, peer: std::net::SocketAddr) -> Resp {
    let Some(sub) = SubscribeRequest::from_headers(
        header(req, "callback"),
        header(req, "nt"),
        header(req, "sid"),
        header(req, "timeout"),
    ) else {
        return empty(StatusCode::PRECONDITION_FAILED);
    };
    let (reply, rx) = oneshot::channel();
    if ctx.actor.send(Msg::Subscribe { service, req: sub, peer: peer.ip(), reply }).is_err() {
        return empty(StatusCode::INTERNAL_SERVER_ERROR);
    }
    match rx.await.ok().flatten() {
        Some((sid, timeout)) => {
            let mut r = empty(StatusCode::OK);
            let h = r.headers_mut();
            h.insert("SID", HeaderValue::from_str(&sid).expect("uuid is a valid header"));
            h.insert("TIMEOUT", HeaderValue::from_str(&format!("Second-{}", timeout.as_secs())).expect("valid"));
            r
        }
        None => empty(StatusCode::PRECONDITION_FAILED),
    }
}

async fn unsubscribe(req: &Request<Incoming>, ctx: &Ctx) -> Resp {
    let Some(sid) = header(req, "sid") else { return empty(StatusCode::PRECONDITION_FAILED) };
    let (reply, rx) = oneshot::channel();
    let _ = ctx.actor.send(Msg::Unsubscribe { sid: sid.trim().to_string(), reply });
    if rx.await.unwrap_or(false) {
        empty(StatusCode::OK)
    } else {
        empty(StatusCode::PRECONDITION_FAILED)
    }
}

fn xml(status: StatusCode, body: String) -> Resp {
    let mut r = Response::new(Full::new(Bytes::from(body)));
    *r.status_mut() = status;
    r.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("text/xml; charset=\"utf-8\""));
    r
}

fn text(status: StatusCode, body: &str) -> Resp {
    let mut r = Response::new(Full::new(Bytes::from(body.to_owned())));
    *r.status_mut() = status;
    r.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=\"utf-8\""));
    r
}

fn empty(status: StatusCode) -> Resp {
    let mut r = Response::new(Full::new(Bytes::new()));
    *r.status_mut() = status;
    r
}

fn with_ext(mut r: Resp) -> Resp {
    r.headers_mut().insert("EXT", HeaderValue::from_static(""));
    r
}

fn with_server(mut r: Resp, device: &DeviceInfo) -> Resp {
    if let Ok(v) = HeaderValue::from_str(&device.server) {
        r.headers_mut().insert(SERVER, v);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_from_web_pages_are_recognised() {
        let with_origin = |o: &str| Request::post("/").header("Origin", o).body(()).unwrap();
        assert!(!from_a_web_page(&Request::post("/").body(()).unwrap()), "a cast app sends no Origin");
        for page in ["https://site.example", "http://192.0.2.5:8080", "null", "NULL"] {
            assert!(from_a_web_page(&with_origin(page)), "{page}");
        }
        for extension in ["chrome-extension://abcdef", "moz-extension://1234", "safari-web-extension://x"] {
            assert!(!from_a_web_page(&with_origin(extension)), "{extension}");
        }
    }
}

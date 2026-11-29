//! Optional cross-agent messaging routes (ADR-0012):
//! `GET /v1/messages`, `POST /v1/messages`, `POST /v1/messages/ack`,
//! `GET /v1/messages/stream`, `GET /v1/messages/peers`.

use crate::cache::CachedBody;
use crate::{ApiError, AppState, with_seq};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::Stream;
use serde::Deserialize;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::oneshot;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use uniflo_core::deliver::{DeliveryMode, deliver_message_with_context, deliver_to_watchdog_session, list_peers};
use uniflo_core::message::{InboxQuery, MessageError, WatchdogGuard, dir_matches, resolve_target};
use uniflo_schema::{AckMessagesRequest, SendMessageRequest};

const UNAVAILABLE: &str = "cross-agent message bus is unavailable on this gateway instance";

fn map_err(err: MessageError) -> ApiError {
    match err {
        MessageError::BadRequest(m) => ApiError(StatusCode::BAD_REQUEST, m),
        MessageError::NotFound(m) => ApiError(StatusCode::NOT_FOUND, m),
        MessageError::Ambiguous(m, _) => ApiError(StatusCode::CONFLICT, m),
        MessageError::Internal(m) => ApiError(StatusCode::INTERNAL_SERVER_ERROR, m),
    }
}

#[derive(Deserialize)]
pub(crate) struct InboxParams {
    to: Option<String>,
    peer: Option<String>,
    cwd: Option<String>,
    from: Option<String>,
    unread: Option<bool>,
    undelivered: Option<bool>,
    limit: Option<usize>,
}

pub(crate) async fn list(State(s): State<AppState>, Query(p): Query<InboxParams>) -> Response {
    let Some(bus) = &s.messages else {
        return ApiError(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.into()).into_response();
    };
    let q = InboxQuery {
        to: p.to,
        peer: p.peer,
        cwd: p.cwd,
        from: p.from,
        unread: p.unread.unwrap_or(false),
        undelivered: p.undelivered.unwrap_or(false),
        limit: p.limit.unwrap_or(50),
    };
    let res = if q.cwd.is_some() {
        let engine = s.engine.clone();
        let bus = bus.clone();
        match tokio::task::spawn_blocking(move || bus.inbox(&engine, &q)).await {
            Ok(r) => r,
            Err(e) => Err(MessageError::Internal(e.to_string())),
        }
    } else {
        bus.inbox(&s.engine, &q)
    };
    match res {
        Ok(resp) => with_seq(&s.engine, Json(resp).into_response()),
        Err(e) => map_err(e).into_response(),
    }
}

pub(crate) async fn send(State(s): State<AppState>, Json(req): Json<SendMessageRequest>) -> Response {
    let Some(bus) = &s.messages else {
        return ApiError(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.into()).into_response();
    };
    let mode = DeliveryMode::parse(req.deliver.as_deref());
    let wait_secs = req.wait_secs;
    let hop = req.hop.unwrap_or(0);
    // Subscribe BEFORE broadcasting so fast native watchdogs cannot reply before we listen.
    let pre_subs =
        (mode != DeliveryMode::Inbox && wait_secs.is_some()).then(|| (bus.subscribe(), s.engine.subscribe(None).1));
    let engine = s.engine.clone();
    let bus_send = bus.clone();
    let (mut resp, pre_watchdog) =
        match tokio::task::spawn_blocking(move || bus_send.send_with_watchdog(&engine, req)).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return map_err(e).into_response(),
            Err(e) => return ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };
    if mode != DeliveryMode::Inbox {
        let out = if let Some(target_sess) = s.engine.session_arc(&resp.target.key) {
            Some(
                deliver_message_with_context(
                    s.engine.clone(),
                    bus.clone(),
                    target_sess,
                    resp.message.clone(),
                    mode,
                    wait_secs,
                    hop,
                    pre_watchdog,
                    pre_subs,
                )
                .await,
            )
        } else if let Some(wd_kind) = pre_watchdog {
            Some(
                deliver_to_watchdog_session(
                    s.engine.clone(),
                    bus.clone(),
                    &resp.target.key,
                    resp.message.clone(),
                    mode,
                    wait_secs,
                    hop,
                    &wd_kind,
                    pre_subs,
                )
                .await,
            )
        } else {
            None
        };
        if let Some(out) = out {
            resp.delivery_channel = Some(out.channel);
            resp.delivery_detail = Some(out.detail);
            resp.reply = out.reply;
        }
    }
    with_seq(&s.engine, Json(resp).into_response())
}

pub(crate) async fn ack(State(s): State<AppState>, Json(req): Json<AckMessagesRequest>) -> Response {
    let Some(bus) = &s.messages else {
        return ApiError(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.into()).into_response();
    };
    let engine = s.engine.clone();
    let bus_ack = bus.clone();
    match tokio::task::spawn_blocking(move || bus_ack.ack(&engine, req)).await {
        Ok(Ok(resp)) => with_seq(&s.engine, Json(resp).into_response()),
        Ok(Err(e)) => map_err(e).into_response(),
        Err(e) => ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct PeersParams {
    pid: Option<u32>,
    #[serde(rename = "self")]
    self_key: Option<String>,
    cwd: Option<String>,
    prefer_cwd: Option<String>,
    limit: Option<usize>,
}

pub(crate) async fn peers(State(s): State<AppState>, Query(p): Query<PeersParams>) -> Response {
    let Some(bus) = &s.messages else {
        return ApiError(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.into()).into_response();
    };
    let limit = p.limit.unwrap_or(25);
    let flight_key = format!("peers:{:?}\0{:?}\0{:?}\0{:?}\0{limit}", p.pid, p.self_key, p.cwd, p.prefer_cwd);
    let engine = s.engine.clone();
    let bus = bus.clone();
    let permits = s.cpu_permits.clone();
    let res = s
        .flights
        .run(flight_key, move || async move {
            let _permit = permits.acquire_owned().await.ok();
            match tokio::task::spawn_blocking(move || {
                list_peers(
                    &engine,
                    &bus,
                    p.pid,
                    p.self_key.as_deref(),
                    p.cwd.as_deref(),
                    p.prefer_cwd.as_deref(),
                    limit,
                )
            })
            .await
            {
                Ok(resp) => CachedBody::json(&resp),
                Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
            }
        })
        .await;
    match res {
        Ok(body) => with_seq(&s.engine, body.into_response()),
        Err((code, msg)) => ApiError(code, msg).into_response(),
    }
}

#[derive(Deserialize)]
pub(crate) struct StreamParams {
    to: Option<String>,
    peer: Option<String>,
    cwd: Option<String>,
    watchdog: Option<String>,
}

fn clean_watchdog_kind(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s.len() > 32 {
        return None;
    }
    if s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { Some(s.to_owned()) } else { None }
}

struct WatchdogSseStream<S> {
    ready: Option<SseEvent>,
    guard: Option<WatchdogGuard>,
    cancel: Option<oneshot::Receiver<()>>,
    inner: Pin<Box<S>>,
    done: bool,
}

impl<S> Stream for WatchdogSseStream<S>
where
    S: Stream<Item = Result<SseEvent, Infallible>>,
{
    type Item = Result<SseEvent, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.done {
            return Poll::Ready(None);
        }
        if let Some(ev) = self.ready.take() {
            return Poll::Ready(Some(Ok(ev)));
        }
        if let Some(cancel) = self.cancel.as_mut() {
            match Pin::new(cancel).poll(cx) {
                Poll::Ready(Ok(())) => {
                    self.done = true;
                    self.cancel = None;
                    self.guard = None;
                    return Poll::Ready(Some(Ok(SseEvent::default().event("superseded").data("{}"))));
                }
                Poll::Ready(Err(_)) => {
                    self.cancel = None;
                }
                Poll::Pending => {}
            }
        }
        self.inner.as_mut().poll_next(cx)
    }
}

pub(crate) async fn stream(State(s): State<AppState>, Query(p): Query<StreamParams>) -> Response {
    let Some(bus) = &s.messages else {
        return ApiError(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE.into()).into_response();
    };
    let to_key = match p.to.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        Some(raw) => match resolve_target(&s.engine, raw) {
            Ok(sess) => Some(sess.key.clone()),
            Err(_) if raw.contains(':') && !raw.starts_with("cwd:") => Some(raw.to_owned()),
            Err(e) => return map_err(e).into_response(),
        },
        None => None,
    };
    let peer_key = match p.peer.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        Some(raw) => match resolve_target(&s.engine, raw) {
            Ok(sess) => Some(sess.key.clone()),
            Err(_) if raw.contains(':') && !raw.starts_with("cwd:") => Some(raw.to_owned()),
            Err(e) => return map_err(e).into_response(),
        },
        None => None,
    };
    let cwd_norm = p.cwd.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(|c| {
        let n = c.replace('\\', "/");
        let t = n.trim_end_matches('/');
        if t.is_empty() && n.starts_with('/') { "/".to_owned() } else { t.to_owned() }
    });
    let watchdog_kind = clean_watchdog_kind(p.watchdog.as_deref());
    let rx = bus.subscribe();
    let (ready, guard, cancel) = match (watchdog_kind, to_key.as_ref()) {
        (Some(kind), Some(key)) => {
            let (g, c) = bus.register_watchdog(key.clone(), kind.clone(), cwd_norm.clone());
            let data = serde_json::json!({ "watchdog": kind, "to": key }).to_string();
            (Some(SseEvent::default().event("ready").data(data)), Some(g), Some(c))
        }
        (Some(kind), None) => {
            let data = serde_json::json!({ "watchdog": kind }).to_string();
            (Some(SseEvent::default().event("ready").data(data)), None, None)
        }
        (None, _) => (None, None, None),
    };
    let engine = s.engine.clone();
    // When `to` or `peer` is specified, `cwd` acts as Turn-0 peer metadata for watchdog registration
    // rather than an extra event filter that would drop messages before the transcript exists on disk.
    let filter_cwd = if to_key.is_none() && peer_key.is_none() { cwd_norm } else { None };
    let st = BroadcastStream::new(rx).filter_map(move |item| {
        let msg = item.ok()?;
        if let Some(ref want) = to_key
            && msg.to != *want
        {
            return None;
        }
        if let Some(ref want_peer) = peer_key
            && msg.to != *want_peer
            && msg.from != *want_peer
        {
            return None;
        }
        if let Some(ref want_cwd) = filter_cwd {
            let ok = engine
                .session_arc(&msg.to)
                .and_then(|sess| sess.cwd.clone())
                .is_some_and(|c| dir_matches(&c, want_cwd));
            if !ok {
                return None;
            }
        }
        let data = serde_json::to_string(&*msg).unwrap_or_default();
        Some(Ok::<_, Infallible>(SseEvent::default().id(msg.id.clone()).event("message").data(data)))
    });
    let wrapped = WatchdogSseStream { ready, guard, cancel, inner: Box::pin(st), done: false };
    Sse::new(wrapped).keep_alive(KeepAlive::default()).into_response()
}

//! HTTP gateway over the live index.
//!
//! | route | |
//! |---|---|
//! | `GET /v1/health` | liveness, seq, counts |
//! | `GET /v1/harnesses` | supported harnesses on this machine |
//! | `GET /v1/harnesses/{id}/icon.svg` | monochrome brand icon (`image/svg+xml`) |
//! | `GET /v1/sessions?q=&limit=&format=ndjson` | search (see `uniflo-search` syntax) |
//! | `GET /v1/sessions/{key}` | one session |
//! | `GET /v1/sessions/{key}/events?limit=&before=&oldest=&max_text=&format=ndjson` | transcript, newest page by default or oldest page |
//! | `GET /v1/sessions/{key}/events?around=<event id>&limit=` | transcript window centred on one event |
//! | `GET /v1/search?q=&filter=&kinds=&limit=&offset=` | full-text hits grouped by session (503 without an index) |
//! | `GET /v1/stream` (SSE) · `/v1/stream.ndjson` · `/v1/ws` | live envelopes; `since`, `session`, `harness`, `types`, `kinds`, `max_text` |
//! | `GET /v1/stats` | engine counters, unknown discriminators |
//! | `GET /v1/usage?group_by=&q=&since=&until=&tz=&under=&depth=&limit=&sort=` | token / cost aggregation |
//! | `GET /v1/sessions/{key}/usage` | per-step usage, per-turn totals |
//! | `GET /v1/sessions/{key}/trajectory` | turns → steps → items chain, sub-sessions hung on their calls |
//! | `GET /v1/models?q=` · `GET /v1/pricing` | models seen with prices · catalog sync status |
//! | `POST /v1/cleanup/plan` · `POST /v1/cleanup/plans/{id}/execute` | session cleanup (write) |
//! | `GET /v1/archive` · `DELETE /v1/archive/{key}` (write) | archived sessions |
//! | `GET /v1/sessions/{key}/resume` | command that continues the session in its harness |
//! | `POST /v1/sessions/{key}/open-terminal?terminal=` | macOS: run that command in a new terminal window (write route) |
//! | `GET /v1/memory?cwd=` · `GET /v1/memory/file?path=` | agent memory / instruction files · one of them |
//! | `GET /demo` | bundled single-page demo client (`examples/web/index.html`) |
//!
//! Snapshots carry `x-uniflo-seq`; subscribe with `since=<that>` for a gap-free view.
//! Security: loopback Host only (DNS-rebinding guard), browser Origins limited to
//! loopback + `--cors-origin`, optional bearer token (`Authorization` or `?token=`). Every write
//! request (any method but GET / HEAD / OPTIONS) also passes [`write::check`].

pub mod agent;
mod cache;
pub mod cleanup;
mod guard;
pub mod icons;
mod message;
mod search;
mod stream;
pub mod usage;
pub mod write;

pub use guard::GuardOptions;

use axum::body::Body;
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use bytes::Bytes;
use cache::{
    CacheKey, CachedBody, NS_EVENTS, NS_SESSIONS, NS_SESSIONS_PARENT, ResponseCache, Singleflight,
    query_has_relative_time,
};
use futures_util::StreamExt;
use serde::Deserialize;
use std::convert::Infallible;
use std::sync::Arc;
use uniflo_core::cleanup::Cleanup;
use uniflo_core::message::MessageBus;
use uniflo_core::util::now_ms;
use uniflo_core::{Engine, HistoryQuery};
use uniflo_schema::{Envelope, SCHEMA_VERSION};
use uniflo_search::fts::Fts;
use uniflo_search::{Filter, Query as SearchQuery, search_refs};

pub const DEFAULT_MAX_TEXT: usize = 32 * 1024;
/// Threshold above which `/v1/sessions` offloads list filtering/serialization to `spawn_blocking`.
const INLINE_LIST_LIMIT: usize = 500;
/// Threshold above which parent-indexed fuzzy queries offload to `spawn_blocking`.
const INLINE_PARENT_FUZZY_CAP: usize = 128;

#[derive(Clone)]
struct AppState {
    engine: Arc<Engine>,
    fts: Option<Arc<Fts>>,
    cleanup: Option<Arc<Cleanup>>,
    messages: Option<Arc<MessageBus>>,
    read_only: bool,
    cache: Arc<ResponseCache>,
    flights: Arc<Singleflight>,
    /// Caps concurrent CPU-heavy `spawn_blocking` tasks so bursts of cache-miss fuzzy/usage/FTS
    /// queries never starve Tokio worker threads serving `/v1/health`, cached lists, and streams.
    cpu_permits: Arc<tokio::sync::Semaphore>,
    /// Caps concurrent per-session disk reads (`events`, `around`, `session_usage`, `trajectory`)
    /// so bursts across many distinct keys cannot flood the blocking thread pool.
    io_permits: Arc<tokio::sync::Semaphore>,
}

/// Optional services behind the router; a missing one answers 503.
#[derive(Default)]
pub struct Services {
    pub fts: Option<Arc<Fts>>,
    pub cleanup: Option<Arc<Cleanup>>,
    pub messages: Option<Arc<MessageBus>>,
}

/// Router without a full-text index: `/v1/search` answers 503.
pub fn router(engine: Arc<Engine>, guard: GuardOptions) -> Router {
    router_with_fts(engine, guard, None)
}

pub fn router_with_fts(engine: Arc<Engine>, guard: GuardOptions, fts: Option<Arc<Fts>>) -> Router {
    router_with(engine, guard, Services { fts, ..Default::default() })
}

pub fn router_with(engine: Arc<Engine>, guard: GuardOptions, services: Services) -> Router {
    let cpu_budget = std::thread::available_parallelism().map_or(4, |n| n.get().saturating_sub(2).clamp(4, 8));
    let io_budget = (cpu_budget * 2).clamp(8, 16);
    let state = AppState {
        engine,
        fts: services.fts,
        cleanup: services.cleanup,
        messages: services.messages,
        read_only: guard.read_only,
        cache: Arc::new(ResponseCache::default()),
        flights: Arc::new(Singleflight::default()),
        cpu_permits: Arc::new(tokio::sync::Semaphore::new(cpu_budget)),
        io_permits: Arc::new(tokio::sync::Semaphore::new(io_budget)),
    };
    let guard = Arc::new(guard);
    Router::new()
        .route("/", get(index))
        .route("/demo", get(demo))
        .route("/v1/health", get(health))
        .route("/v1/harnesses", get(harnesses))
        .route("/v1/harnesses/{id}/icon.svg", get(icons::icon))
        .route("/v1/stats", get(stats))
        .route("/v1/sessions", get(sessions))
        .route("/v1/sessions/{key}", get(session))
        .route("/v1/sessions/{key}/events", get(events))
        .route("/v1/sessions/{key}/usage", get(usage::session_usage))
        .route("/v1/sessions/{key}/trajectory", get(usage::session_trajectory))
        .route("/v1/usage", get(usage::usage))
        .route("/v1/models", get(usage::models))
        .route("/v1/pricing", get(usage::pricing))
        .route("/v1/search", get(search::search))
        .route("/v1/sessions/{key}/resume", get(agent::resume))
        .route("/v1/sessions/{key}/open-terminal", axum::routing::post(agent::open_terminal))
        .route("/v1/memory", get(agent::memory))
        .route("/v1/memory/file", get(agent::memory_file))
        .route("/v1/stream", get(sse))
        .route("/v1/stream.ndjson", get(ndjson))
        .route("/v1/ws", get(ws))
        .route("/v1/archive", get(cleanup::archives))
        .route("/v1/cleanup/plan", post(cleanup::plan))
        .route("/v1/cleanup/plans/{id}/execute", post(cleanup::execute))
        .route("/v1/archive/{key}", delete(cleanup::remove))
        .route("/v1/messages", get(message::list).post(message::send))
        .route("/v1/messages/ack", post(message::ack))
        .route("/v1/messages/stream", get(message::stream))
        .route("/v1/messages/peers", get(message::peers))
        .layer(axum::middleware::from_fn_with_state(guard, guard::guard))
        .with_state(state)
}

/// Serve until the future resolves (Ctrl-C in the CLI).
pub async fn serve(
    listener: tokio::net::TcpListener,
    router: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    axum::serve(listener, router).with_graceful_shutdown(shutdown).await?;
    Ok(())
}

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

fn with_seq(engine: &Engine, mut resp: Response) -> Response {
    resp.headers_mut().insert("x-uniflo-seq", HeaderValue::from(engine.seq()));
    resp
}

async fn index() -> impl IntoResponse {
    Json(serde_json::json!({
        "name": "uniflo",
        "version": env!("CARGO_PKG_VERSION"),
        "schema": SCHEMA_VERSION,
        "endpoints": ["/demo", "/v1/health", "/v1/harnesses", "/v1/harnesses/{id}/icon.svg", "/v1/sessions", "/v1/sessions/{key}", "/v1/sessions/{key}/events", "/v1/search", "/v1/stream", "/v1/stream.ndjson", "/v1/ws", "/v1/stats", "/v1/usage", "/v1/sessions/{key}/usage", "/v1/sessions/{key}/trajectory", "/v1/models", "/v1/pricing", "/v1/cleanup/plan", "/v1/cleanup/plans/{id}/execute", "/v1/archive", "/v1/archive/{key}", "/v1/sessions/{key}/resume", "/v1/sessions/{key}/open-terminal", "/v1/memory", "/v1/memory/file", "/v1/messages", "/v1/messages/ack", "/v1/messages/stream", "/v1/messages/peers"],
    }))
}

async fn demo() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-cache, must-revalidate")], Html(include_str!("index.html")))
}

async fn health(State(s): State<AppState>) -> impl IntoResponse {
    let st = s.engine.health_snapshot();
    Json(serde_json::json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "schema": SCHEMA_VERSION,
        "seq": st.seq,
        "sessions": st.sessions,
        "working": st.working,
        "uptime_ms": st.uptime_ms,
        "update_available": st.update.as_ref().is_some_and(|u| u.available),
        "latest_version": st.update.as_ref().and_then(|u| u.latest.clone()),
        "latest_prerelease": st.update.as_ref().and_then(|u| u.latest_prerelease.clone()),
        "read_only": s.read_only,
    }))
}

async fn harnesses(State(s): State<AppState>) -> impl IntoResponse {
    let mut list = s.engine.harnesses_async().await;
    for h in &mut list {
        h.icon = icons::path(&h.id);
    }
    Json(list)
}

async fn stats(State(s): State<AppState>) -> impl IntoResponse {
    let engine = s.engine.clone();
    let fts = s.fts.clone();
    let v = tokio::task::spawn_blocking(move || {
        let mut v = serde_json::to_value(engine.stats()).unwrap_or_default();
        v["fts"] = serde_json::to_value(fts.as_ref().map(|f| f.status())).unwrap_or_default();
        v
    })
    .await
    .unwrap_or_default();
    Json(v)
}

#[derive(Deserialize)]
struct ListParams {
    q: Option<String>,
    /// Direct child lookup used by the ChatUI. Kept separate from `q` so callers
    /// do not need to construct the search-language form `parent:<key>`.
    parent: Option<String>,
    limit: Option<usize>,
    format: Option<String>,
}

async fn sessions(State(s): State<AppState>, Query(p): Query<ListParams>) -> Response {
    use std::borrow::Cow;

    let q_part = p.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let parent_part = p.parent.as_deref().map(str::trim).filter(|parent| !parent.is_empty());
    let q_raw = match (q_part, parent_part) {
        (Some(q), Some(parent)) => Cow::Owned(format!("{q} parent:{parent}")),
        (Some(q), None) => Cow::Borrowed(q),
        (None, Some(parent)) => Cow::Owned(format!("parent:{parent}")),
        (None, None) => Cow::Borrowed(""),
    };
    let limit = p.limit.unwrap_or(100).min(100_000);
    let ndjson = p.format.as_deref() == Some("ndjson");
    let cacheable = !query_has_relative_time(&q_raw);
    let mut cache_key =
        CacheKey { ns: NS_SESSIONS, gen_tag: (s.engine.state_gen(), 0, 0), key: format!("{q_raw}\0{limit}\0{ndjson}") };
    // Only non-parent queries are stored in the global namespace. A hit needs
    // neither a clock read nor a parsed query, even for a fuzzy expression.
    if cacheable
        && parent_part.is_none()
        && let Some(hit) = s.cache.get(&cache_key)
    {
        return with_seq(&s.engine, hit.into_response());
    }
    let q = SearchQuery::parse(&q_raw, now_ms());
    let parent_key = q.filters.iter().find_map(|f| match f {
        Filter::Parent(k) => Some(k.as_str()),
        _ => None,
    });
    if let Some(parent_key) = parent_key {
        cache_key.ns = NS_SESSIONS_PARENT;
        if cacheable {
            cache_key.gen_tag.0 = s.engine.parent_rev(parent_key);
            if let Some(hit) = s.cache.get(&cache_key) {
                return with_seq(&s.engine, hit.into_response());
            }
        }
        let (rev, kids) = s.engine.children_for_parent(parent_key);
        cache_key.gen_tag.0 = rev;
        if cacheable && let Some(hit) = s.cache.get(&cache_key) {
            return with_seq(&s.engine, hit.into_response());
        }
        let has_text = !q.text.is_empty();
        let offload = (has_text && kids.len() > INLINE_PARENT_FUZZY_CAP) || kids.len() > INLINE_LIST_LIMIT;
        let flight_key = format!("psess:{parent_key}:{rev}:{}", cache_key.key);
        let cache = s.cache.clone();
        let permits = s.cpu_permits.clone();
        let res = s
            .flights
            .run(flight_key, move || async move {
                let compute = move || session_list_body(&kids, &q, limit, ndjson);
                let out = if offload {
                    let _permit = permits.acquire_owned().await.ok();
                    match tokio::task::spawn_blocking(compute).await {
                        Ok(r) => r,
                        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
                    }
                } else {
                    compute()
                };
                if cacheable && let Ok(ref body) = out {
                    cache.insert(cache_key, body.clone());
                }
                out
            })
            .await;
        return match res {
            Ok(body) => with_seq(&s.engine, body.into_response()),
            Err((code, msg)) => ApiError(code, msg).into_response(),
        };
    }
    let snap = s.engine.sessions_snapshot_async().await;
    cache_key.gen_tag.0 = snap.generation;
    if cacheable && let Some(hit) = s.cache.get(&cache_key) {
        return with_seq(&s.engine, hit.into_response());
    }
    let has_text = !q.text.is_empty();
    let offload = has_text || limit > INLINE_LIST_LIMIT || snap.sorted.len() > INLINE_LIST_LIMIT;
    let flight_key = format!("sess:{}:{}", snap.generation, cache_key.key);
    let cache = s.cache.clone();
    let permits = s.cpu_permits.clone();
    let res = s
        .flights
        .run(flight_key, move || async move {
            let compute = move || session_list_body(&snap.sorted, &q, limit, ndjson);
            let out = if offload {
                let _permit = permits.acquire_owned().await.ok();
                match tokio::task::spawn_blocking(compute).await {
                    Ok(r) => r,
                    Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
                }
            } else {
                compute()
            };
            if cacheable && let Ok(ref body) = out {
                cache.insert(cache_key, body.clone());
            }
            out
        })
        .await;
    match res {
        Ok(body) => with_seq(&s.engine, body.into_response()),
        Err((code, msg)) => ApiError(code, msg).into_response(),
    }
}

fn session_list_body(
    rows: &[Arc<uniflo_schema::Session>],
    q: &SearchQuery,
    limit: usize,
    ndjson: bool,
) -> cache::FlightResult {
    fn encode<'a>(items: impl Iterator<Item = &'a uniflo_schema::Session>, ndjson: bool) -> cache::FlightResult {
        use serde::Serializer;

        if ndjson {
            return Ok(CachedBody::ndjson(items));
        }
        let mut out = Vec::with_capacity(512);
        serde_json::Serializer::new(&mut out)
            .collect_seq(items)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("serialize response: {e}")))?;
        Ok(CachedBody { content_type: "application/json", body: Bytes::from(out) })
    }

    // Both snapshots and child indexes are already newest-first. Only fuzzy
    // scoring needs to materialize hits before writing the response.
    if q.text.is_empty() {
        let rows = rows.iter().map(Arc::as_ref).filter(|s| q.filters.iter().all(|f| f.matches(s)));
        encode(rows.take(limit), ndjson)
    } else {
        let hits = search_refs(rows, q, limit);
        encode(hits.iter().map(|h| h.session), ndjson)
    }
}

fn session_response(sess: &uniflo_schema::Session) -> Response {
    // Reserve room for the metadata and preview; axum's default JSON buffer
    // starts at 128 bytes, smaller than even a minimal session with a path.
    let mut out = Vec::with_capacity(1024);
    match serde_json::to_writer(&mut out, sess) {
        Ok(()) => ([(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))], out).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn session(State(s): State<AppState>, Path(key): Path<String>) -> Response {
    match s.engine.session_arc(&key) {
        Some(sess) => with_seq(&s.engine, session_response(&sess)),
        None => ApiError(StatusCode::NOT_FOUND, format!("unknown session {key}")).into_response(),
    }
}

#[derive(Deserialize)]
struct EventParams {
    limit: Option<usize>,
    before: Option<u64>,
    /// Return the oldest events instead of the newest page.
    oldest: Option<bool>,
    /// Event id: return a window centred on it instead of a page.
    around: Option<String>,
    max_text: Option<usize>,
    format: Option<String>,
}

/// Serialize directly to the wire; a serde_json::Value tree duplicates all
/// event text and tool payloads on large history and around responses.
#[derive(serde::Serialize)]
struct EventPage<'a> {
    session: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    around: Option<&'a str>,
    events: &'a [uniflo_schema::Event],
    next_before: Option<u64>,
}

impl EventPage<'_> {
    fn write(&self, mut out: impl std::io::Write, ndjson: bool) -> anyhow::Result<()> {
        if ndjson {
            for e in self.events {
                serde_json::to_writer(&mut out, e)?;
                out.write_all(b"\n")?;
            }
        } else {
            serde_json::to_writer(out, self)?;
        }
        Ok(())
    }

    fn bytes(&self, size: usize, ndjson: bool) -> anyhow::Result<Bytes> {
        // An uncacheable snapshot must not leave a multi-MiB heap allocation
        // behind after the last reader. An anonymous map needs no backing file.
        if size > cache::MAX_BYTES / 2
            && let Ok(mut map) = memmap2::MmapMut::map_anon(size + size / 16)
        {
            let capacity = map.len();
            let mut dst = &mut map[..];
            if self.write(&mut dst, ndjson).is_ok() {
                let len = capacity - dst.len();
                return Ok(Bytes::from_owner(map).slice(..len));
            }
        }
        // If the map was unavailable or the estimate too small (e.g. lots
        // of escaped control characters), encode the complete page normally.
        let mut out = Vec::with_capacity(size);
        self.write(&mut out, ndjson)?;
        Ok(Bytes::from(out))
    }
}

fn encode_events(
    session: &str,
    around: Option<&str>,
    events: &mut [uniflo_schema::Event],
    next_before: Option<u64>,
    max_text: usize,
    ndjson: bool,
) -> anyhow::Result<CachedBody> {
    use uniflo_schema::Body as EventBody;

    // The unescaped text already lives in the page. Size the output for it
    // once, rather than repeatedly growing and copying a multi-MiB buffer.
    // Escapes and structured inputs may still require growing the buffer.
    let mut size = 128;
    for e in events.iter_mut() {
        e.truncate_text(max_text);
        size += e.id.len() + e.session.len() + 96;
        size += match &e.body {
            EventBody::UserMessage { text, .. }
            | EventBody::AssistantMessage { text, .. }
            | EventBody::Reasoning { text }
            | EventBody::System { text, .. }
            | EventBody::ToolResult { output: text, .. } => text.len(),
            _ => 0,
        };
    }
    let content_type = if ndjson { "application/x-ndjson" } else { "application/json" };
    let body = EventPage { session, around, events, next_before }.bytes(size, ndjson)?;
    Ok(CachedBody { content_type, body })
}

async fn events(State(s): State<AppState>, Path(key): Path<String>, Query(p): Query<EventParams>) -> Response {
    if !s.engine.session_exists_fast(&key) {
        return ApiError(StatusCode::NOT_FOUND, format!("unknown session {key}")).into_response();
    }
    if let Some(id) = p.around {
        let (limit, max) = (p.limit.unwrap_or(200).clamp(1, 10_000), p.max_text.unwrap_or(DEFAULT_MAX_TEXT));
        return search::around(&s, key, id, limit, max, p.format.as_deref() == Some("ndjson")).await;
    }
    let limit = p.limit.unwrap_or(200).clamp(1, 10_000);
    let oldest = p.oldest.unwrap_or(false);
    let max = p.max_text.unwrap_or(DEFAULT_MAX_TEXT);
    let ndjson = p.format.as_deref() == Some("ndjson");
    let q = HistoryQuery { before: p.before, limit };
    let Some(gen_tag) = s.engine.session_events_tag(&key) else {
        return ApiError(StatusCode::NOT_FOUND, format!("unknown session {key}")).into_response();
    };
    let cache_key =
        CacheKey { ns: NS_EVENTS, gen_tag, key: format!("{key}\0{limit}\0{:?}\0{oldest}\0{max}\0{ndjson}", p.before) };
    // Oldest pages are commonly used immediately after a rewrite and must observe the file even
    // before the watcher has advanced the in-memory revision. Cache only the newest-page path.
    if !oldest && let Some(hit) = s.cache.get(&cache_key) {
        return with_seq(&s.engine, hit.into_response());
    }
    let flight_key =
        format!("ev:{key}:{}:{}:{}:{limit}:{:?}:{oldest}:{max}:{ndjson}", gen_tag.0, gen_tag.1, gen_tag.2, p.before);
    let engine = s.engine.clone();
    let permits = s.io_permits.clone();
    let cache = s.cache.clone();

    let res = s
        .flights
        .run(flight_key, move || async move {
            let _permit = permits.acquire_owned().await.ok();
            let k = key;
            let page = tokio::task::spawn_blocking(move || {
                let (mut evs, next_before) =
                    if oldest { (engine.oldest(&k, limit)?, None) } else { engine.history_page(&k, &q)? };
                encode_events(&k, None, &mut evs, next_before, max, ndjson)
            })
            .await;
            match page {
                Ok(Ok(body)) => {
                    if !oldest {
                        cache.insert(cache_key, body.clone());
                    }
                    Ok(body)
                }
                Ok(Err(err)) => Err((StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}"))),
                Err(err) => Err((StatusCode::INTERNAL_SERVER_ERROR, err.to_string())),
            }
        })
        .await;
    match res {
        Ok(body) => with_seq(&s.engine, body.into_response()),
        Err((code, msg)) => ApiError(code, msg).into_response(),
    }
}

fn last_event_id(h: &HeaderMap) -> Option<u64> {
    h.get("last-event-id")?.to_str().ok()?.parse().ok()
}

async fn sse(
    State(s): State<AppState>,
    headers: HeaderMap,
    Query(p): Query<stream::StreamParams>,
) -> impl IntoResponse {
    // On reconnect EventSource resends the original URL (with its stale `since`) plus
    // `Last-Event-ID`, which is the newer position.
    let since = last_event_id(&headers).or(p.since);
    let st = stream::envelopes(&s.engine, since, stream::Filter::from(&p)).map(|env| {
        let data = serde_json::to_string(&*env).unwrap_or_default();
        Ok::<_, Infallible>(SseEvent::default().id(env.seq().to_string()).event(env.type_name()).data(data))
    });
    Sse::new(st).keep_alive(KeepAlive::default())
}

async fn ndjson(State(s): State<AppState>, Query(p): Query<stream::StreamParams>) -> Response {
    let st = stream::envelopes(&s.engine, p.since, stream::Filter::from(&p)).map(|env| {
        let mut line = serde_json::to_vec(&*env).unwrap_or_default();
        line.push(b'\n');
        Ok::<_, Infallible>(Bytes::from(line))
    });
    let mut resp = Response::new(Body::from_stream(st));
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-ndjson"));
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

async fn ws(State(s): State<AppState>, Query(p): Query<stream::StreamParams>, up: WebSocketUpgrade) -> Response {
    let engine = s.engine.clone();
    up.on_upgrade(move |mut socket| async move {
        use axum::extract::ws::Message;
        let mut st = Box::pin(stream::envelopes(&engine, p.since, stream::Filter::from(&p)));
        loop {
            tokio::select! {
                env = st.next() => {
                    let Some(env) = env else { break };
                    let text = serde_json::to_string(&*env).unwrap_or_default();
                    if socket.send(Message::Text(text.into())).await.is_err() { break; }
                }
                msg = socket.recv() => match msg {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                    _ => {}
                },
            }
        }
    })
}

/// Hello envelope helper for clients that render a snapshot first.
pub fn hello(engine: &Engine) -> Envelope {
    engine.hello()
}

#[cfg(test)]
mod session_response_tests {
    use super::*;

    fn rows() -> Vec<Arc<uniflo_schema::Session>> {
        ["alpha", "beta", "alphabet"]
            .into_iter()
            .map(|id| {
                Arc::new(
                    serde_json::from_value(serde_json::json!({
                        "key": format!("test:{id}"), "id": id, "harness": "test", "source": "synthetic",
                        "title": id, "preview": "换行\n与引号\"", "parent": "test:root",
                        "status": "idle", "status_since": 10, "updated_at": 20
                    }))
                    .unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn oversized_pages_share_exact_bytes_and_escape_overflow_retries_from_zero() {
        use uniflo_schema::{Body, Event};

        let mut event = Event {
            id: "a".into(),
            session: "test:row".into(),
            ts: 42,
            pos: Some(1),
            partial: false,
            truncated: false,
            body: Body::Reasoning { text: "line\n中文".into() },
        };
        // The second text expands beyond the reserved space when JSON escaped.
        let estimate = cache::MAX_BYTES / 2 + 1;
        for text in ["正文".repeat(32), "\n".repeat(estimate * 3 / 5)] {
            event.body = Body::Reasoning { text };
            let page = EventPage {
                session: &event.session,
                around: Some(&event.id),
                events: std::slice::from_ref(&event),
                next_before: Some(1),
            };
            for ndjson in [false, true] {
                let mut expected = if ndjson { serde_json::to_vec(&event) } else { serde_json::to_vec(&page) }.unwrap();
                if ndjson {
                    expected.push(b'\n');
                }
                let data = page.bytes(estimate, ndjson).unwrap();
                let peer = data.clone();
                drop(data);
                assert_eq!(peer.len(), expected.len());
                assert!(peer == expected);
            }
        }
    }

    #[test]
    fn session_lists_match_ranked_results_byte_for_byte() {
        let rows = rows();
        for query in ["", "parent:test:root !id:b", "s:work", "alpha", "parent:test:root beta"] {
            let q = SearchQuery::parse(query, 100);
            for limit in [0, 1, 10] {
                let hits = search_refs(&rows, &q, limit);
                let list: Vec<_> = hits.iter().map(|h| h.session).collect();
                for ndjson in [false, true] {
                    let expected = if ndjson { CachedBody::ndjson(&list) } else { CachedBody::json(&list).unwrap() };
                    let actual = session_list_body(&rows, &q, limit, ndjson).unwrap();
                    assert_eq!(actual.content_type, expected.content_type);
                    assert_eq!(actual.body, expected.body);
                }
            }
        }
    }

    #[tokio::test]
    async fn session_detail_matches_axum_json() {
        let mut rows = rows();
        Arc::make_mut(&mut rows[0]).preview = Some("测试\n".repeat(2048));
        for row in rows {
            let actual = session_response(&row);
            let expected = Json(&*row).into_response();
            assert_eq!(actual.status(), expected.status());
            assert_eq!(actual.headers(), expected.headers());
            assert_eq!(
                axum::body::to_bytes(actual.into_body(), usize::MAX).await.unwrap(),
                axum::body::to_bytes(expected.into_body(), usize::MAX).await.unwrap()
            );
        }
    }
}

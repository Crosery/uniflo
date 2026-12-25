//! Usage and pricing routes: `/v1/usage`, `/v1/sessions/{key}/usage`,
//! `/v1/sessions/{key}/trajectory`, `/v1/models`, `/v1/pricing`. [`UsageParams::report`] is also what `uniflo usage --local` runs, so the
//! CLI and REST answer from the same code.

use super::cache::{
    CacheKey, CachedBody, NS_MODELS, NS_MODELS_ALL, NS_SESSION_USAGE, NS_TRAJECTORY, NS_USAGE, NS_USAGE_ALL,
    is_relative_time, query_has_relative_time,
};
use super::{ApiError, AppState, with_seq};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uniflo_core::Engine;
use uniflo_core::usage::report::{self, GroupBy, Sort, expand_home, parse_time};
use uniflo_core::usage::tz::Tz;
use uniflo_core::util::{home, now_ms};
use uniflo_schema::{Session, UsageReport};
use uniflo_search::{Query as SearchQuery, search_refs};

/// `GET /v1/usage` query parameters (all optional).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageParams {
    /// Dimension, default `harness`.
    pub group_by: Option<String>,
    /// Session search syntax; its `since:` / `before:` become the event-time window.
    pub q: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub tz: Option<String>,
    pub under: Option<String>,
    pub depth: Option<usize>,
    pub limit: Option<usize>,
    pub sort: Option<String>,
    /// Only steps of this `group_by=model` key (catalog id or base name).
    #[serde(default)]
    pub model: Option<String>,
}

impl UsageParams {
    /// Run the aggregation; `Err` carries a message for a 400.
    pub fn report(&self, engine: &Engine) -> Result<UsageReport, String> {
        let now = now_ms();
        let tz = Tz::parse(self.tz.as_deref().unwrap_or(""))?;
        let home = home().to_string_lossy().into_owned();
        let mut sq = SearchQuery::parse(&expand_home(self.q.as_deref().unwrap_or(""), &home), now);
        let (q_since, q_until) = sq.take_window();
        let since = self.since.as_deref().map(|v| parse_time(v, now, &tz)).transpose()?;
        let until = self.until.as_deref().map(|v| parse_time(v, now, &tz)).transpose()?;
        let q = report::Query {
            group_by: GroupBy::parse(self.group_by.as_deref().unwrap_or("harness"))?,
            since: [since, q_since].into_iter().flatten().max(),
            until: [until, q_until].into_iter().flatten().min(),
            tz,
            under: self.under.as_deref().filter(|u| !u.is_empty()).map(|u| tilde(u, &home)),
            depth: self.depth,
            limit: self.limit,
            sort: Sort::parse(self.sort.as_deref().unwrap_or(""))?,
            model: self.model.clone().filter(|m| !m.is_empty()),
        };
        let snap = engine.sessions_snapshot();
        let picked: Vec<&Session> = search_refs(&snap.sorted, &sq, usize::MAX).into_iter().map(|h| h.session).collect();
        Ok(engine.usage_report(&picked, &q))
    }
}

fn tilde(p: &str, home: &str) -> String {
    match p.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{home}{rest}"),
        _ => p.to_owned(),
    }
}

fn usage_cacheable(p: &UsageParams) -> bool {
    !p.since.as_deref().is_some_and(is_relative_time)
        && !p.until.as_deref().is_some_and(is_relative_time)
        && !p.q.as_deref().is_some_and(query_has_relative_time)
}

fn usage_membership_only(p: &UsageParams) -> bool {
    p.q.as_deref().unwrap_or("").trim().is_empty()
        && p.under.as_deref().unwrap_or("").trim().is_empty()
        && matches!(
            GroupBy::parse(p.group_by.as_deref().unwrap_or("harness")),
            Ok(GroupBy::Harness
                | GroupBy::Model
                | GroupBy::Day
                | GroupBy::Hour
                | GroupBy::Weekday
                | GroupBy::WeekdayHour)
        )
}

pub(super) async fn usage(State(s): State<AppState>, Query(p): Query<UsageParams>) -> Response {
    let (ns, scope_gen) = if usage_membership_only(&p) {
        (NS_USAGE_ALL, s.engine.membership_gen())
    } else {
        (NS_USAGE, s.engine.state_gen())
    };
    let gen_tag = (scope_gen, s.engine.usage_gen(), s.engine.pricing().generation());
    let key_str = format!(
        "{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}",
        p.group_by, p.q, p.since, p.until, p.tz, p.under, p.depth, p.limit, p.sort, p.model
    );
    let cacheable = usage_cacheable(&p);
    let cache_key = CacheKey { ns, gen_tag, key: key_str.clone() };
    if cacheable && let Some(hit) = s.cache.get(&cache_key) {
        return with_seq(&s.engine, hit.into_response());
    }
    let flight_key = format!("usage:{ns}:{}:{}:{}:{key_str}", gen_tag.0, gen_tag.1, gen_tag.2);
    let engine = s.engine.clone();
    let cache = s.cache.clone();
    let permits = s.cpu_permits.clone();
    let res = s
        .flights
        .run(flight_key, move || async move {
            let _permit = permits.acquire_owned().await.ok();
            let out = match tokio::task::spawn_blocking(move || p.report(&engine)).await {
                Ok(Ok(r)) => CachedBody::json(&r),
                Ok(Err(msg)) => Err((StatusCode::BAD_REQUEST, msg)),
                Err(err) => Err((StatusCode::INTERNAL_SERVER_ERROR, err.to_string())),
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

pub(super) async fn session_usage(State(s): State<AppState>, Path(key): Path<String>) -> Response {
    let Some(gen_tag) = s.engine.session_usage_tag(&key) else {
        return ApiError(StatusCode::NOT_FOUND, format!("unknown session {key}")).into_response();
    };
    let cache_key = CacheKey { ns: NS_SESSION_USAGE, gen_tag, key: key.clone() };
    if let Some(hit) = s.cache.get(&cache_key) {
        return with_seq(&s.engine, hit.into_response());
    }
    let flight_key = format!("susage:{}:{}:{}:{key}", gen_tag.0, gen_tag.1, gen_tag.2);
    let engine = s.engine.clone();
    let cache = s.cache.clone();
    let permits = s.io_permits.clone();
    let res = s
        .flights
        .run(flight_key, move || async move {
            let _permit = permits.acquire_owned().await.ok();
            let out = match tokio::task::spawn_blocking(move || engine.session_usage(&key)).await {
                Ok(Ok(d)) => CachedBody::json(&d),
                Ok(Err(err)) => Err((StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}"))),
                Err(err) => Err((StatusCode::INTERNAL_SERVER_ERROR, err.to_string())),
            };
            if let Ok(ref body) = out {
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

pub(super) async fn session_trajectory(State(s): State<AppState>, Path(key): Path<String>) -> Response {
    let Some(gen_tag) = s.engine.trajectory_cache_tag(&key) else {
        return ApiError(StatusCode::NOT_FOUND, format!("unknown session {key}")).into_response();
    };
    let cache_key = CacheKey { ns: NS_TRAJECTORY, gen_tag, key: key.clone() };
    if let Some(hit) = s.cache.get(&cache_key) {
        return with_seq(&s.engine, hit.into_response());
    }
    let flight_key = format!("traj:{}:{}:{}:{key}", gen_tag.0, gen_tag.1, gen_tag.2);
    let engine = s.engine.clone();
    let cache = s.cache.clone();
    let permits = s.io_permits.clone();
    let res = s
        .flights
        .run(flight_key, move || async move {
            let _permit = permits.acquire_owned().await.ok();
            let out = match tokio::task::spawn_blocking(move || engine.session_trajectory(&key)).await {
                Ok(Ok(t)) => CachedBody::json(&t),
                Ok(Err(err)) => Err((StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}"))),
                Err(err) => Err((StatusCode::INTERNAL_SERVER_ERROR, err.to_string())),
            };
            if let Ok(ref body) = out {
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

#[derive(Deserialize)]
pub(super) struct ModelParams {
    q: Option<String>,
}

pub(super) async fn models(State(s): State<AppState>, Query(p): Query<ModelParams>) -> Response {
    let q_raw = p.q.as_deref().unwrap_or("");
    // Unfiltered `/v1/models` depends only on session membership + usage + pricing, so active
    // streaming ticks on `state_gen` do not unnecessarily bust the response cache. Separate
    // namespaces guarantee monotonic generations within each namespace.
    let unfiltered = q_raw.trim().is_empty();
    let (ns, scope_gen) =
        if unfiltered { (NS_MODELS_ALL, s.engine.membership_gen()) } else { (NS_MODELS, s.engine.state_gen()) };
    let gen_tag = (scope_gen, s.engine.usage_gen(), s.engine.pricing().generation());
    let cacheable = !query_has_relative_time(q_raw);
    let cache_key = CacheKey { ns, gen_tag, key: q_raw.to_owned() };
    if cacheable && let Some(hit) = s.cache.get(&cache_key) {
        return hit.into_response();
    }
    let flight_key = format!("models:{ns}:{}:{}:{}:{q_raw}", gen_tag.0, gen_tag.1, gen_tag.2);
    let engine = s.engine.clone();
    let cache = s.cache.clone();
    let permits = s.cpu_permits.clone();
    let res = s
        .flights
        .run(flight_key, move || async move {
            let _permit = permits.acquire_owned().await.ok();
            let out = match tokio::task::spawn_blocking(move || {
                let home = home().to_string_lossy().into_owned();
                let sq = SearchQuery::parse(&expand_home(p.q.as_deref().unwrap_or(""), &home), now_ms());
                let snap = engine.sessions_snapshot();
                let picked: Vec<&Session> =
                    search_refs(&snap.sorted, &sq, usize::MAX).into_iter().map(|h| h.session).collect();
                engine.models(&picked)
            })
            .await
            {
                Ok(m) => CachedBody::json(&m),
                Err(err) => Err((StatusCode::INTERNAL_SERVER_ERROR, err.to_string())),
            };
            if cacheable && let Ok(ref body) = out {
                cache.insert(cache_key, body.clone());
            }
            out
        })
        .await;
    match res {
        Ok(body) => body.into_response(),
        Err((code, msg)) => ApiError(code, msg).into_response(),
    }
}

pub(super) async fn pricing(State(s): State<AppState>) -> Response {
    let engine = s.engine.clone();
    match tokio::task::spawn_blocking(move || engine.pricing_status()).await {
        Ok(st) => Json(st).into_response(),
        Err(err) => ApiError(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
    }
}

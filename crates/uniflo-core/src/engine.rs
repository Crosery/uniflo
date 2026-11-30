//! The live index: owns every session snapshot, applies adapter output, derives
//! status and fans changes out as [`Envelope`]s.
//!
//! Concurrency model: one async loop is the only writer of source cursors (reads are
//! serialized per change batch); readers (gateway) take short read locks and never
//! touch disk except for `history`, which delegates to the adapter.

use crate::adapter::{Adapter, Cursor, HistoryQuery, LiveSession, MetaPatch, ReadOutput, Record};
use crate::archive::ArchiveStore;
use crate::cache::{self, CacheFile, CachedSession, CachedSource};
use crate::family;
use crate::pricing::Pricing;
use crate::status::{StatusTracker, Windows, effective};
use crate::usage::UsageIndex;
use crate::util::{now_ms, preview};
use crate::watch;
use anyhow::{Result, anyhow};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};
use uniflo_schema::{
    Body, Envelope, Event, Harness, SCHEMA_VERSION, Session, SessionFamily, Status, UsageProgress, session_key,
};

#[path = "engine_usage.rs"]
mod usage_glue;
pub use usage_glue::PriceSync;
#[path = "engine_archive.rs"]
mod archive_glue;
pub(crate) use archive_glue::CleanupView;

#[derive(Debug, Clone)]
pub struct EngineOptions {
    /// `work` with no activity for this long and no live process → `idle`.
    pub stale_after: Duration,
    /// Shorter window when the last activity was assistant text (no explicit turn end).
    pub settle_after: Duration,
    pub cache_path: Option<PathBuf>,
    /// Envelopes kept for `since=` replay.
    pub replay: usize,
    pub hot_poll: Duration,
    pub live_poll: Duration,
    pub rescan: Duration,
    pub threads: usize,
    /// Periodic crates.io update check (daemon opt-in); `None` disables it.
    pub update_check: Option<Duration>,
    /// Build per-step usage ledgers in the background after indexing.
    pub usage: bool,
    /// Uniflo's own data directory (`pricing/` lives here); `None` = embedded prices only.
    pub data_dir: Option<PathBuf>,
    /// Periodic price catalog sync (daemon opt-in); `None` never touches the network.
    pub price_sync: Option<PriceSync>,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            stale_after: Duration::from_secs(10 * 60),
            settle_after: Duration::from_secs(90),
            cache_path: Some(cache::default_path()),
            replay: 8192,
            hot_poll: Duration::from_millis(200),
            live_poll: Duration::from_secs(1),
            rescan: Duration::from_secs(30),
            threads: std::thread::available_parallelism().map_or(4, |n| n.get()),
            update_check: None,
            usage: true,
            data_dir: Some(crate::paths::data_dir()),
            price_sync: None,
        }
    }
}

const UNKNOWN_CAP: usize = 512;
/// Freed heap goes back to the OS at most this often while sources keep changing.
const TRIM_EVERY: Duration = Duration::from_secs(5 * 60);
/// Adapter root directory listings (`is_dir` probes) are cached for this long across `/v1/harnesses`.
const ROOTS_TTL: Duration = Duration::from_secs(5);
const PREVIEW_CHARS: usize = 160;
const TITLE_CHARS: usize = 200;

/// Immutable, pre-sorted session snapshot shared lock-free across concurrent gateway readers.
#[derive(Debug, Default)]
pub struct SessionSnapshot {
    pub generation: u64,
    /// All sessions sorted newest-first (`updated_at DESC, key ASC`).
    pub sorted: Vec<Arc<Session>>,
    /// O(1) lookup by session key.
    pub by_key: HashMap<Arc<str>, Arc<Session>>,
    pub working: usize,
    pub sources: usize,
    /// Per-adapter `(sessions, working)` indexed by `Engine::adapters` index.
    pub by_adapter: Vec<(usize, usize)>,
}

/// Lightweight fields needed by `/v1/health` without iterating sessions or touching usage locks.
#[derive(Debug, Clone)]
pub struct HealthSnapshot {
    pub seq: u64,
    pub sessions: usize,
    pub working: usize,
    pub uptime_ms: i64,
    pub update: Option<crate::update::UpdateInfo>,
}

struct Entry {
    key_arc: Arc<str>,
    session: Arc<Session>,
    /// Per-session monotonic revision bumped on every transcript/meta/usage/family change,
    /// allowing per-session gateway caches to stay hot across unrelated `state_gen` churn.
    rev: u64,
    /// Monotonic revision bumped only when `session.model` is written by a transcript/meta read
    /// or full-transcript reconciliation — immune to unrelated `rev` bumps from `family`/`live`.
    model_rev: u64,
    tracker: StatusTracker,
    tracker_since: i64,
    turn_ended: bool,
    title_rank: u8,
    adapter: usize,
    src: PathBuf,
    live_pid: Option<u32>,
    live_status: Option<Status>,
    /// Archive file of a cleaned-up session (then `src` is that file too).
    archive: Option<PathBuf>,
}

impl Entry {
    fn new(key: String, harness: &str, id: &str, adapter: usize, src: &Path, rev: u64) -> Self {
        let key_arc: Arc<str> = Arc::from(key.as_str());
        Entry {
            key_arc,
            rev,
            model_rev: 0,
            session: Arc::new(Session {
                key,
                harness: harness.to_owned(),
                id: id.to_owned(),
                parent: None,
                parent_call: None,
                title: None,
                cwd: None,
                model: None,
                preview: None,
                source: src.display().to_string(),
                started_at: None,
                updated_at: 0,
                status: Status::Idle,
                status_since: 0,
                status_reason: None,
                pid: None,
                usage: None,
                family: None,
                archived: false,
            }),
            tracker_since: 0,
            turn_ended: false,
            tracker: StatusTracker::default(),
            title_rank: 0,
            adapter,
            src: src.to_path_buf(),
            live_pid: None,
            live_status: None,
            archive: None,
        }
    }

    fn apply_meta(&mut self, p: MetaPatch, harness: &str) {
        let s = Arc::make_mut(&mut self.session);
        if let Some(par) = p.parent {
            s.parent = Some(session_key(harness, &par));
        }
        if p.parent_call.is_some() {
            s.parent_call = p.parent_call;
        }
        if let Some((rank, t)) = p.title {
            let t = preview(&t, TITLE_CHARS);
            if rank >= self.title_rank && !t.is_empty() {
                self.title_rank = rank;
                s.title = Some(t);
            }
        }
        if p.cwd.is_some() {
            s.cwd = p.cwd;
        }
        if let Some(m) = p.model.filter(|m| !m.trim().is_empty() && m != "<synthetic>")
            && s.model.as_deref() != Some(m.as_str())
        {
            s.model = Some(m);
            self.model_rev = self.model_rev.wrapping_add(1);
        }
        if let Some(t) = p.started_at.filter(|t| *t > 0) {
            s.started_at = Some(s.started_at.map_or(t, |x| x.min(t)));
        }
        if let Some(t) = p.updated_at {
            s.updated_at = s.updated_at.max(t);
        }
    }

    fn observe(&mut self, e: &Event) {
        self.tracker.observe(e);
        self.turn_ended |= !e.partial && matches!(&e.body, Body::TurnEnd { .. });
        let need_ts = e.ts > 0 && (e.ts > self.session.updated_at || self.session.started_at.is_none());
        let new_preview = if self.session.preview.is_none()
            && let Body::UserMessage { text, synthetic: false } = &e.body
        {
            let p = preview(text, PREVIEW_CHARS);
            (!p.is_empty()).then_some(p)
        } else {
            None
        };
        let new_model = match &e.body {
            Body::AssistantMessage { model: Some(m), .. }
                if !m.trim().is_empty() && m != "<synthetic>" && (e.pos.is_some() || self.session.model.is_none()) =>
            {
                (self.session.model.as_deref() != Some(m.as_str())).then(|| m.clone())
            }
            Body::Usage(u) if self.session.model.is_none() => {
                u.model.as_deref().filter(|m| !m.trim().is_empty() && *m != "<synthetic>").map(str::to_owned)
            }
            _ => None,
        };
        if need_ts || new_preview.is_some() || new_model.is_some() {
            let s = Arc::make_mut(&mut self.session);
            if e.ts > 0 {
                s.updated_at = s.updated_at.max(e.ts);
                if s.started_at.is_none() {
                    s.started_at = Some(e.ts);
                }
            }
            if let Some(p) = new_preview {
                s.preview = Some(p);
            }
            if let Some(m) = new_model {
                s.model = Some(m);
                self.model_rev = self.model_rev.wrapping_add(1);
            }
        }
    }

    /// Compute the next published status fields without mutating `self`.
    fn next_published(&self, now: i64, w: Windows) -> (Status, i64, Option<String>, Option<u32>) {
        let eff = effective(&self.tracker, self.live_pid.is_some(), self.live_status, now, w);
        // A read can end one turn and start the next without publishing the intermediate Idle.
        // Ignore replayed boundaries and boundaries overridden by a continuous live Work state.
        let restarted = self.turn_ended
            && self.live_status.is_none()
            && eff.status == Status::Work
            && self.tracker.since > self.tracker_since;
        let since = if self.session.status == eff.status && self.session.status_since > 0 && !restarted {
            self.session.status_since
        } else if self.session.status_since > 0 && eff.since <= self.session.status_since {
            // Staleness does not mutate the tracker: new activity must not reuse its old Work time.
            if self.tracker.last > self.session.status_since { self.tracker.last } else { now }
        } else if eff.since > 0 {
            eff.since
        } else {
            now
        };
        let reason = (!eff.reason.is_empty()).then_some(eff.reason);
        (eff.status, since, reason, self.live_pid)
    }

    fn would_change(&self, now: i64, w: Windows) -> bool {
        let (status, since, reason, pid) = self.next_published(now, w);
        self.session.status != status
            || self.session.status_since != since
            || self.session.status_reason != reason
            || self.session.pid != pid
    }

    /// Recompute the published status fields. Returns whether the significant view changed.
    fn refresh(&mut self, now: i64, w: Windows) -> bool {
        let (status, since, reason, pid) = self.next_published(now, w);
        self.tracker_since = self.tracker.since;
        self.turn_ended = false;
        let significant =
            self.session.status != status || self.session.status_since != since || self.session.pid != pid;
        if significant || self.session.status_reason != reason {
            let s = Arc::make_mut(&mut self.session);
            s.status = status;
            s.status_since = since;
            s.status_reason = reason;
            s.pid = pid;
        }
        significant
    }
}

/// Fields whose change is worth a `session` envelope (status_reason / updated_at are too chatty).
fn sig(s: &Session) -> impl PartialEq + use<> {
    (
        s.parent.clone(),
        s.title.clone(),
        s.cwd.clone(),
        s.model.clone(),
        s.preview.clone(),
        s.started_at,
        s.status,
        s.status_since,
        s.pid,
    )
}

struct SourceState {
    adapter: usize,
    cursor: Cursor,
    keys: Vec<String>,
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, Entry>,
    sources: HashMap<PathBuf, SourceState>,
}

impl State {
    /// Keys of the sessions above `keys` (nearest first, each once): the ones whose family an
    /// update to `keys` can change.
    fn ancestors_of<'a>(&self, keys: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        let parent_of = |k: &str| self.sessions.get(k).and_then(|e| e.session.parent.as_deref());
        let mut out: Vec<String> = Vec::new();
        for k in keys {
            for a in family::ancestors(k, parent_of) {
                if self.sessions.contains_key(a) && !out.iter().any(|x| x == a) {
                    out.push(a.to_owned());
                }
            }
        }
        out
    }

    /// The sessions whose family a change to `keys` can touch: the ones above them, and the
    /// ones among them that have descendants (a family includes its own session).
    fn family_roots<'a>(&self, keys: impl IntoIterator<Item = &'a str> + Clone) -> Vec<String> {
        let mut roots: Vec<String> = keys
            .clone()
            .into_iter()
            .filter(|k| self.sessions.get(*k).is_some_and(|e| e.session.family.is_some()))
            .map(str::to_owned)
            .collect();
        let have: HashSet<String> = roots.iter().cloned().collect();
        roots.extend(self.ancestors_of(keys).into_iter().filter(|a| !have.contains(a)));
        roots
    }

    /// Recompute `Session.family` of `roots`, one pass over the sessions for the parent index.
    /// Returns the keys whose family changed.
    fn recompute_families(&mut self, roots: &[String]) -> Vec<String> {
        if roots.is_empty() {
            return Vec::new();
        }
        let fresh: Vec<Option<Box<SessionFamily>>> = {
            let forest = family::Forest::new(
                self.sessions.iter().filter_map(|(k, e)| Some((k.as_str(), e.session.parent.as_deref()?))),
            );
            let usage = |k: &str| self.sessions.get(k).and_then(|e| e.session.usage.as_deref());
            roots.iter().map(|r| forest.family(r, usage).map(Box::new)).collect()
        };
        let mut changed = Vec::new();
        for (k, f) in roots.iter().zip(fresh) {
            if let Some(e) = self.sessions.get_mut(k)
                && e.session.family != f
            {
                Arc::make_mut(&mut e.session).family = f;
                e.rev = e.rev.wrapping_add(1);
                changed.push(k.clone());
            }
        }
        changed
    }

    fn recompute_all_families(&mut self) -> Vec<String> {
        let all: Vec<String> = self.sessions.keys().cloned().collect();
        self.recompute_families(&all)
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Stats {
    pub uptime_ms: i64,
    pub seq: u64,
    pub sources: usize,
    pub sessions: usize,
    pub working: usize,
    pub subscribers: usize,
    pub index_ms: u64,
    pub indexed_files: usize,
    pub restored_from_cache: usize,
    pub reads: u64,
    pub bytes: u64,
    pub bad_lines: u64,
    pub read_errors: u64,
    pub last_error: Option<String>,
    /// `harness:discriminator` → count of records no decoder rule covered.
    pub unknown: BTreeMap<String, u64>,
    /// Last crates.io update check (daemon background task); `None` until it lands.
    pub update: Option<crate::update::UpdateInfo>,
    /// Background usage ledger progress; totals are partial until `ready`.
    pub usage: Option<UsageProgress>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexReport {
    pub ms: u64,
    pub files: usize,
    pub read: usize,
    pub restored: usize,
    pub sessions: usize,
    pub errors: usize,
}

enum Pending {
    Session(Session),
    Event(Event),
    Removed(String),
}

enum Msg {
    Changed(PathBuf),
    Live(usize),
    /// Result of a live probe, applied on the loop so writes stay single-threaded.
    Probed(usize, Vec<LiveSession>),
    Rescan,
    UpdateTick,
    /// Result of the crates.io fetch (blocking curl), applied on the loop.
    UpdateApplied(crate::update::UpdateInfo),
}

pub struct Engine {
    adapters: Vec<Arc<dyn Adapter>>,
    opts: EngineOptions,
    tag: String,
    state: RwLock<State>,
    /// Monotonic generation bumped inside every `state.write()` that mutates sessions/sources.
    state_gen: AtomicU64,
    /// Monotonic generation bumped only when session membership changes (added, removed, archived),
    /// so key-set-only queries such as unfiltered `/v1/models` survive active streaming churn.
    membership_gen: AtomicU64,
    /// Lock-free mirrors of total and working session counts for `/v1/health`.
    session_count: AtomicUsize,
    working_count: AtomicUsize,
    /// Immutable published session snapshot for lock-free concurrent gateway reads.
    snapshot: RwLock<Arc<SessionSnapshot>>,
    /// Coalesces concurrent readers rebuilding `snapshot` after a state bump.
    snapshot_build: Mutex<()>,
    /// Cached adapter root paths (`is_dir()` results) so `/v1/harnesses` avoids per-request FS stats.
    roots_cache: RwLock<(Option<Instant>, Vec<Vec<String>>)>,
    /// Coalesces concurrent callers refreshing `roots_cache` when `ROOTS_TTL` expires.
    roots_refresh: Mutex<()>,
    /// Latest crates.io update check (duplicated from `stats` for lock-free `/v1/health`).
    update_info: RwLock<Option<crate::update::UpdateInfo>>,
    seq: AtomicU64,
    tx: broadcast::Sender<Arc<Envelope>>,
    replay: Mutex<VecDeque<Arc<Envelope>>>,
    stats: Mutex<Stats>,
    dirty: AtomicBool,
    /// One in-flight live probe per adapter (probes may shell out to `ps`/`lsof`).
    probing: Vec<AtomicBool>,
    /// One in-flight crates.io fetch.
    updating: AtomicBool,
    started: i64,
    pricing: Pricing,
    usage: RwLock<UsageIndex>,
    /// Monotonic generation bumped whenever `usage` mutates (for versioned response caches).
    usage_gen: AtomicU64,
    /// Lock-free mirror of `UsageIndex::progress()` so `/v1/health` and `/v1/stats` never block on `usage`.
    usage_started: AtomicBool,
    usage_done: AtomicU64,
    usage_total: AtomicU64,
    /// The first complete build finished: sources queued later (new sessions) publish their
    /// totals, though they make `usage_progress().ready` false while they build.
    usage_settled: AtomicBool,
    usage_tx: Mutex<Option<mpsc::UnboundedSender<usage_glue::UsageMsg>>>,
    archive: Option<Arc<ArchiveStore>>,
    /// Sources the hot poll checks, chosen once a second by [`Engine::tick`].
    hot: Mutex<Vec<PathBuf>>,
}

impl Engine {
    pub fn new(adapters: Vec<Arc<dyn Adapter>>, opts: EngineOptions) -> Arc<Self> {
        let ids: Vec<&str> = adapters.iter().map(|a| a.info().id).collect();
        let tag = format!("uniflo-core/{}/schema{}-r3/{}", env!("CARGO_PKG_VERSION"), SCHEMA_VERSION, ids.join(","));
        let (tx, _) = broadcast::channel(opts.replay.max(1024));
        let probing = adapters.iter().map(|_| AtomicBool::new(false)).collect();
        let pricing = Pricing::new(opts.data_dir.as_ref().map(|d| d.join("pricing")));
        pricing.set_sync_enabled(opts.price_sync.is_some());
        let archive = opts.data_dir.as_ref().map(|d| Arc::new(ArchiveStore::open(d.join("archive"))));
        let empty_snap = Arc::new(SessionSnapshot { by_adapter: vec![(0, 0); adapters.len()], ..Default::default() });
        Arc::new(Engine {
            probing,
            adapters,
            opts,
            tag,
            state: RwLock::new(State::default()),
            state_gen: AtomicU64::new(1),
            membership_gen: AtomicU64::new(1),
            session_count: AtomicUsize::new(0),
            working_count: AtomicUsize::new(0),
            snapshot: RwLock::new(empty_snap),
            snapshot_build: Mutex::new(()),
            roots_cache: RwLock::new((None, Vec::new())),
            roots_refresh: Mutex::new(()),
            update_info: RwLock::new(None),
            seq: AtomicU64::new(0),
            tx,
            replay: Mutex::new(VecDeque::new()),
            stats: Mutex::new(Stats::default()),
            dirty: AtomicBool::new(false),
            updating: AtomicBool::new(false),
            started: now_ms(),
            pricing,
            usage: RwLock::new(UsageIndex::default()),
            usage_gen: AtomicU64::new(1),
            usage_started: AtomicBool::new(false),
            usage_done: AtomicU64::new(0),
            usage_total: AtomicU64::new(0),
            usage_settled: AtomicBool::new(false),
            usage_tx: Mutex::new(None),
            archive,
            hot: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn bump_state(&self) {
        self.state_gen.fetch_add(1, Ordering::Release);
    }

    pub(super) fn bump_membership(&self) {
        self.membership_gen.fetch_add(1, Ordering::Release);
    }

    fn sync_counts(&self, st: &State) {
        let total = st.sessions.len();
        let working = st.sessions.values().filter(|e| e.session.status == Status::Work).count();
        self.session_count.store(total, Ordering::Release);
        self.working_count.store(working, Ordering::Release);
    }

    /// Monotonic version of the session/source table (bumped on every state mutation).
    pub fn state_gen(&self) -> u64 {
        self.state_gen.load(Ordering::Acquire)
    }

    /// Monotonic version of the set of session keys (bumped on add/remove/archive swaps).
    pub fn membership_gen(&self) -> u64 {
        self.membership_gen.load(Ordering::Acquire)
    }

    /// Monotonic version of the usage ledgers (bumped on every usage mutation).
    pub fn usage_gen(&self) -> u64 {
        self.usage_gen.load(Ordering::Acquire)
    }

    pub(super) fn note_usage_change(&self, u: &UsageIndex) {
        let p = u.progress();
        self.usage_started.store(u.started, Ordering::Release);
        self.usage_done.store(p.done, Ordering::Release);
        self.usage_total.store(p.total, Ordering::Release);
        self.usage_gen.fetch_add(1, Ordering::Release);
    }

    fn windows(&self) -> Windows {
        Windows {
            stale_ms: self.opts.stale_after.as_millis() as i64,
            settle_ms: self.opts.settle_after.as_millis() as i64,
        }
    }

    // ---------------------------------------------------------------- queries

    /// Immutable, pre-sorted session snapshot shared across all concurrent readers.
    /// Fast path takes ~20 ns with zero cloning; rebuilds coalesce behind `snapshot_build`.
    pub fn sessions_snapshot(&self) -> Arc<SessionSnapshot> {
        let want = self.state_gen.load(Ordering::Acquire);
        {
            let cur = self.snapshot.read().unwrap();
            if cur.generation >= want {
                return cur.clone();
            }
        }
        let _guard = self.snapshot_build.lock().unwrap();
        let want = self.state_gen.load(Ordering::Acquire);
        {
            let cur = self.snapshot.read().unwrap();
            if cur.generation >= want {
                return cur.clone();
            }
        }
        let snap = self.build_snapshot();
        *self.snapshot.write().unwrap() = snap.clone();
        snap
    }

    fn build_snapshot(&self) -> Arc<SessionSnapshot> {
        let (generation, mut sorted, by_key, working, sources, by_adapter) = {
            let st = self.state.read().unwrap();
            let generation = self.state_gen.load(Ordering::Acquire);
            let n = st.sessions.len();
            let mut sorted = Vec::with_capacity(n);
            let mut by_key = HashMap::with_capacity(n);
            let mut working = 0usize;
            let mut by_adapter = vec![(0usize, 0usize); self.adapters.len()];
            for e in st.sessions.values() {
                let is_work = usize::from(e.session.status == Status::Work);
                working += is_work;
                if let Some(slot) = by_adapter.get_mut(e.adapter) {
                    slot.0 += 1;
                    slot.1 += is_work;
                }
                sorted.push(e.session.clone());
                by_key.insert(e.key_arc.clone(), e.session.clone());
            }
            (generation, sorted, by_key, working, st.sources.len(), by_adapter)
        };
        // Sort after releasing `state.read()` so writers never wait on sorting.
        sorted.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.key.cmp(&b.key)));
        Arc::new(SessionSnapshot { generation, sorted, by_key, working, sources, by_adapter })
    }

    pub fn sessions(&self) -> Vec<Session> {
        self.sessions_snapshot().sorted.iter().map(|s| (**s).clone()).collect()
    }

    /// Every session's `updated_at` by key, without cloning whole sessions.
    pub fn updated_ats(&self) -> HashMap<String, i64> {
        self.sessions_snapshot().sorted.iter().map(|s| (s.key.clone(), s.updated_at)).collect()
    }

    pub fn session_arc(&self, key: &str) -> Option<Arc<Session>> {
        let want = self.state_gen.load(Ordering::Acquire);
        {
            let cur = self.snapshot.read().unwrap();
            if cur.generation >= want {
                return cur.by_key.get(key).cloned();
            }
        }
        // Snapshot is stale: look up one key in O(1) instead of rebuilding & sorting all sessions.
        self.state.read().unwrap().sessions.get(key).map(|e| e.session.clone())
    }

    pub fn session(&self, key: &str) -> Option<Session> {
        self.session_arc(key).map(|s| (*s).clone())
    }

    /// Per-session cache version `(entry_rev, usage_ready, pricing_gen)` for `/v1/sessions/{key}/usage`.
    /// Stays stable for idle sessions even while unrelated sessions advance global `state_gen`.
    pub fn session_usage_tag(&self, key: &str) -> Option<(u64, u64, u64)> {
        let (rev, src) = {
            let st = self.state.read().unwrap();
            let e = st.sessions.get(key)?;
            (e.rev, e.src.clone())
        };
        let ready = {
            let u = self.usage.read().unwrap();
            u.source(&src).is_some_and(|s| s.phase == crate::usage::Phase::Ready)
        };
        Some((rev, u64::from(ready), self.pricing.generation()))
    }

    /// Per-session cache version `(entry_rev, kids_rev_sum, pricing_gen)` for `/v1/sessions/{key}/trajectory`.
    /// Strictly monotonic across parent updates, direct child updates, child add/remove (which
    /// bump parent `entry_rev` via `recompute_families`), and pricing reloads.
    pub fn trajectory_cache_tag(&self, key: &str) -> Option<(u64, u64, u64)> {
        let (rev, kids_rev_sum) = {
            let st = self.state.read().unwrap();
            let e = st.sessions.get(key)?;
            let mut sum = 0u64;
            if e.session.family.is_some() {
                for c in st.sessions.values() {
                    if c.session.parent.as_deref() == Some(key) {
                        sum = sum.wrapping_add(c.rev);
                    }
                }
            }
            (e.rev, sum)
        };
        Some((rev, kids_rev_sum, self.pricing.generation()))
    }

    /// Fast health view: reads lock-free atomic counters without rebuilding the full session snapshot
    /// or locking `state`, `stats`, or `usage`.
    pub fn health_snapshot(&self) -> HealthSnapshot {
        HealthSnapshot {
            seq: self.seq.load(Ordering::SeqCst),
            sessions: self.session_count.load(Ordering::Acquire),
            working: self.working_count.load(Ordering::Acquire),
            uptime_ms: now_ms() - self.started,
            update: self.update_info.read().unwrap().clone(),
        }
    }

    /// Blocking: reads the transcript through the owning adapter.
    pub fn history(&self, key: &str, q: &HistoryQuery) -> Result<Vec<Event>> {
        let (adapter, src, id, archived) = {
            let st = self.state.read().unwrap();
            let e = st.sessions.get(key).ok_or_else(|| anyhow!("unknown session {key}"))?;
            (self.adapters[e.adapter].clone(), e.src.clone(), e.session.id.clone(), e.archive.is_some())
        };
        if archived {
            return Self::archived_history(&src, q);
        }
        adapter.history(&src, &id, q)
    }

    /// Blocking: reads one history page and whether older events exist (`next_before`),
    /// avoiding a second archive decode or a redundant probe when already at offset 0.
    pub fn history_page(&self, key: &str, q: &HistoryQuery) -> Result<(Vec<Event>, Option<u64>)> {
        let (adapter, src, id, archived) = {
            let st = self.state.read().unwrap();
            let e = st.sessions.get(key).ok_or_else(|| anyhow!("unknown session {key}"))?;
            (self.adapters[e.adapter].clone(), e.src.clone(), e.session.id.clone(), e.archive.is_some())
        };
        if archived {
            return Self::archived_history_page(&src, q);
        }
        let evs = adapter.history(&src, &id, q)?;
        let first = evs.first().and_then(|e| e.pos);
        let more = match first {
            Some(0) | None => false,
            Some(pos) => !adapter.history(&src, &id, &HistoryQuery { before: Some(pos), limit: 1 })?.is_empty(),
        };
        Ok((evs, first.filter(|_| more)))
    }

    /// Blocking: first events of a session in source order, keeping later updates to those ids.
    pub fn oldest(&self, key: &str, limit: usize) -> Result<Vec<Event>> {
        let (adapter, src, id, archived) = {
            let st = self.state.read().unwrap();
            let e = st.sessions.get(key).ok_or_else(|| anyhow!("unknown session {key}"))?;
            (self.adapters[e.adapter].clone(), e.src.clone(), e.session.id.clone(), e.archive.is_some())
        };
        let limit = limit.max(1);
        if archived {
            let mut events = Self::archived_history(&src, &HistoryQuery { before: None, limit: usize::MAX / 2 })?;
            if events.len() > limit {
                let last = events[limit - 1].pos;
                let keep = limit + events[limit..].iter().take_while(|event| event.pos == last).count();
                events.truncate(keep);
            }
            return Ok(events);
        }
        let mut groups: BTreeMap<Option<u64>, Vec<Event>> = BTreeMap::new();
        let mut indices: HashMap<String, (Option<u64>, usize)> = HashMap::new();
        let mut count = 0;
        adapter.read_all(&src, std::slice::from_ref(&id), &mut |session, record| {
            if session != id {
                return;
            }
            if let Record::Event(mut event) = record {
                if let Some(&(pos, index)) = indices.get(&event.id) {
                    event.pos = pos;
                    groups.get_mut(&pos).unwrap()[index] = event;
                } else if count < limit || groups.last_key_value().is_some_and(|(pos, _)| event.pos <= *pos) {
                    let pos = event.pos;
                    let group = groups.entry(pos).or_default();
                    indices.insert(event.id.clone(), (pos, group.len()));
                    group.push(event);
                    count += 1;
                    while count > limit {
                        let n = groups.last_key_value().unwrap().1.len();
                        if count - n < limit {
                            break;
                        }
                        let (_, removed) = groups.pop_last().unwrap();
                        count -= removed.len();
                        for event in removed {
                            indices.remove(&event.id);
                        }
                    }
                }
            }
        })?;
        Ok(groups.into_values().flatten().collect())
    }

    fn refresh_roots_cache(&self) -> Vec<Vec<String>> {
        let roots: Vec<Vec<String>> =
            self.adapters.iter().map(|a| a.roots().iter().map(|p| p.display().to_string()).collect()).collect();
        *self.roots_cache.write().unwrap() = (Some(Instant::now()), roots.clone());
        roots
    }

    fn cached_roots(&self) -> Vec<Vec<String>> {
        {
            let g = self.roots_cache.read().unwrap();
            if g.0.is_some_and(|t| t.elapsed() < ROOTS_TTL) && g.1.len() == self.adapters.len() {
                return g.1.clone();
            }
        }
        let _guard = self.roots_refresh.lock().unwrap();
        {
            let g = self.roots_cache.read().unwrap();
            if g.0.is_some_and(|t| t.elapsed() < ROOTS_TTL) && g.1.len() == self.adapters.len() {
                return g.1.clone();
            }
        }
        self.refresh_roots_cache()
    }

    pub fn harnesses(&self) -> Vec<Harness> {
        let snap = self.sessions_snapshot();
        let roots = self.cached_roots();
        self.adapters
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let info = a.info();
                let (sessions, working) = snap.by_adapter.get(i).copied().unwrap_or_default();
                Harness {
                    id: info.id.into(),
                    name: info.name.into(),
                    roots: roots.get(i).cloned().unwrap_or_default(),
                    sessions,
                    working,
                    icon: None,
                }
            })
            .collect()
    }

    pub fn stats(&self) -> Stats {
        let mut s = self.stats.lock().unwrap().clone();
        let snap = self.sessions_snapshot();
        s.uptime_ms = now_ms() - self.started;
        s.seq = self.seq.load(Ordering::SeqCst);
        s.sources = snap.sources;
        s.sessions = snap.sorted.len();
        s.working = snap.working;
        s.subscribers = self.tx.receiver_count();
        s.usage = self.opts.usage.then(|| self.usage_progress());
        s
    }

    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::SeqCst)
    }

    /// Envelopes after `since` still in the replay ring, plus a live receiver.
    /// The bool is false when `since` is older than the ring (the client must re-sync).
    pub fn subscribe(&self, since: Option<u64>) -> (Vec<Arc<Envelope>>, broadcast::Receiver<Arc<Envelope>>, bool) {
        let ring = self.replay.lock().unwrap();
        let rx = self.tx.subscribe();
        let Some(since) = since else { return (Vec::new(), rx, true) };
        let complete = ring.front().is_none_or(|f| f.seq() <= since + 1) || since >= self.seq();
        let backlog = ring.iter().filter(|e| e.seq() > since).cloned().collect();
        (backlog, rx, complete)
    }

    pub fn hello(&self) -> Envelope {
        Envelope::Hello {
            seq: self.seq(),
            version: SCHEMA_VERSION,
            server: format!("uniflo/{}", env!("CARGO_PKG_VERSION")),
        }
    }

    fn publish(&self, items: Vec<Pending>) {
        if items.is_empty() {
            return;
        }
        let mut ring = self.replay.lock().unwrap();
        for it in items {
            let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
            let env = Arc::new(match it {
                Pending::Session(session) => Envelope::Session { seq, session },
                Pending::Event(event) => Envelope::Event { seq, event },
                Pending::Removed(key) => Envelope::Removed { seq, key },
            });
            if ring.len() >= self.opts.replay {
                ring.pop_front();
            }
            ring.push_back(env.clone());
            let _ = self.tx.send(env);
        }
    }

    // ---------------------------------------------------------------- apply

    fn apply(&self, st: &mut State, adapter: usize, src: &Path, out: ReadOutput, live: bool, now: i64) -> Vec<Pending> {
        // A read that raced a cleanup: the file is in the trash, its session in the archive.
        if self.tombstoned(src) {
            return Vec::new();
        }
        let harness = self.adapters[adapter].info().id;
        let mut pending = Vec::new();
        {
            let mut stats = self.stats.lock().unwrap();
            stats.reads += 1;
            stats.bytes += out.batch.bytes;
            stats.bad_lines += out.batch.bad_lines;
            for u in &out.batch.unknown {
                let k = format!("{harness}:{u}");
                if stats.unknown.len() < UNKNOWN_CAP || stats.unknown.contains_key(&k) {
                    *stats.unknown.entry(k).or_default() += 1;
                }
            }
        }
        let source = st.sources.entry(src.to_path_buf()).or_insert_with(|| SourceState {
            adapter,
            cursor: Cursor::default(),
            keys: Vec::new(),
        });
        if out.reset {
            for k in &source.keys {
                if let Some(e) = st.sessions.get_mut(k) {
                    e.tracker = StatusTracker::default();
                    Arc::make_mut(&mut e.session).preview = None;
                }
            }
        }
        source.cursor = out.cursor.clone();
        let mut before: HashMap<String, Option<Arc<Session>>> = HashMap::new();
        let mut membership_changed = false;
        let base_rev = self.state_gen.load(Ordering::Relaxed);
        for (id, rec) in out.batch.items {
            let key = session_key(harness, &id);
            let source = st.sources.get_mut(src).unwrap();
            if !source.keys.contains(&key) {
                source.keys.push(key.clone());
            }
            if let Some(old) = st.sessions.get(&key).filter(|e| e.archive.is_some()) {
                self.unarchive(old);
                st.sessions.remove(&key);
                membership_changed = true;
            }
            let entry = st.sessions.entry(key.clone()).or_insert_with(|| {
                membership_changed = true;
                Entry::new(key.clone(), harness, &id, adapter, src, base_rev)
            });
            before.entry(key).or_insert_with(|| {
                (entry.session.updated_at > 0 || entry.tracker.since > 0).then(|| entry.session.clone())
            });
            match rec {
                Record::Meta(p) => entry.apply_meta(p, harness),
                Record::Event(e) => {
                    entry.observe(&e);
                    if live && !out.summary {
                        pending.push(Pending::Event(e));
                    }
                }
            }
        }
        let stale = self.windows();
        let mut linked: Vec<String> = Vec::new();
        let mut sent: HashSet<String> = HashSet::new();
        for (key, prev) in before {
            let Some(entry) = st.sessions.get_mut(&key) else { continue };
            entry.rev = entry.rev.wrapping_add(1);
            if entry.session.updated_at == 0 {
                Arc::make_mut(&mut entry.session).updated_at = out.cursor.mtime_ms;
            }
            let changed = entry.refresh(now, stale);
            let is_new = prev.is_none();
            if live && (is_new || prev.as_ref().is_some_and(|p| p.parent != entry.session.parent)) {
                linked.push(key.clone());
            }
            if live && (is_new || changed || prev.is_some_and(|p| sig(&p) != sig(&entry.session))) {
                pending.push(Pending::Session((*entry.session).clone()));
                sent.insert(key);
            }
        }
        // A session appeared or changed parent: the families above it grow or shrink, and it may
        // itself be the parent of sub-sessions indexed before it. (While indexing, `index()`
        // computes every family once at the end instead.)
        let mut roots = st.ancestors_of(linked.iter().map(String::as_str));
        roots.extend(linked);
        for k in st.recompute_families(&roots) {
            if live && sent.insert(k.clone()) {
                pending.extend(st.sessions.get(&k).map(|e| Pending::Session((*e.session).clone())));
            }
        }
        self.dirty.store(true, Ordering::Relaxed);
        self.sync_counts(st);
        if membership_changed {
            self.bump_membership();
        }
        self.bump_state();
        // Session snapshots first so clients learn a session before its events.
        pending.sort_by_key(|p| !matches!(p, Pending::Session(_)));
        pending
    }

    fn remove_source(&self, st: &mut State, src: &Path) -> Vec<Pending> {
        let Some(s) = st.sources.remove(src) else { return Vec::new() };
        self.dirty.store(true, Ordering::Relaxed);
        self.usage_gone(src);
        let mut out = Vec::new();
        let gone: Vec<String> =
            s.keys.into_iter().filter(|k| st.sessions.get(k).is_some_and(|e| e.src == src)).collect();
        let above = st.ancestors_of(gone.iter().map(String::as_str));
        let removed_any = !gone.is_empty();
        for k in gone {
            st.sessions.remove(&k);
            out.push(Pending::Removed(k));
        }
        // The families above the removed sessions shrink.
        for k in st.recompute_families(&above) {
            out.extend(st.sessions.get(&k).map(|e| Pending::Session((*e.session).clone())));
        }
        self.sync_counts(st);
        if removed_any {
            self.bump_membership();
        }
        self.bump_state();
        out
    }

    fn apply_live(&self, adapter: usize, list: Vec<LiveSession>, now: i64) -> Vec<Pending> {
        let harness = self.adapters[adapter].info().id;
        let by_key: HashMap<String, LiveSession> = list.into_iter().map(|l| (session_key(harness, &l.id), l)).collect();
        let stale = self.windows();
        // Fast read-only pass: skip taking `state.write()` when no session's live state changed.
        {
            let st = self.state.read().unwrap();
            let any_change = st.sessions.values().filter(|e| e.adapter == adapter && e.archive.is_none()).any(|e| {
                let next = by_key.get(&e.session.key);
                let (pid, status) = (next.map(|l| l.pid), next.and_then(|l| l.status));
                pid != e.live_pid || status != e.live_status
            });
            if !any_change {
                return Vec::new();
            }
        }
        let mut st = self.state.write().unwrap();
        let mut pending = Vec::new();
        let mut mutated = false;
        for e in st.sessions.values_mut().filter(|e| e.adapter == adapter && e.archive.is_none()) {
            let next = by_key.get(&e.session.key);
            let (pid, status) = (next.map(|l| l.pid), next.and_then(|l| l.status));
            if pid == e.live_pid && status == e.live_status {
                continue;
            }
            mutated = true;
            if e.live_pid.is_some() && pid.is_none() && e.tracker.status == Status::Work {
                e.tracker.force(Status::Idle, "exited", now);
            }
            e.live_pid = pid;
            e.live_status = status;
            if e.refresh(now, stale) {
                e.rev = e.rev.wrapping_add(1);
                pending.push(Pending::Session((*e.session).clone()));
            }
        }
        if mutated {
            self.sync_counts(&st);
            self.bump_state();
        }
        pending
    }

    fn tick(&self, now: i64) -> Vec<Pending> {
        let stale = self.windows();
        // Read-only pass collects hot sources and checks whether any working session actually transitions.
        let (hot, need_write) = {
            let st = self.state.read().unwrap();
            let mut need_write = false;
            // Sources likely to change soon: working sessions and anything touched in the last
            // minute. An idle session whose process merely stays open is left to the watcher: agents
            // keep dozens of those, and polling each five times a second cost more than the rest.
            let mut hot: Vec<PathBuf> = Vec::new();
            for e in st.sessions.values() {
                if (e.session.status == Status::Work || e.tracker.status == Status::Work) && e.would_change(now, stale)
                {
                    need_write = true;
                }
                if e.session.status == Status::Work || now - e.session.updated_at < 60_000 {
                    hot.push(e.src.clone());
                }
            }
            hot.sort();
            hot.dedup();
            (hot, need_write)
        };
        if !need_write {
            *self.hot.lock().unwrap() = hot;
            return Vec::new();
        }
        let mut st = self.state.write().unwrap();
        let mut pending = Vec::new();
        let mut mutated = false;
        for e in
            st.sessions.values_mut().filter(|e| e.session.status == Status::Work || e.tracker.status == Status::Work)
        {
            if e.would_change(now, stale) {
                mutated = true;
                if e.refresh(now, stale) {
                    e.rev = e.rev.wrapping_add(1);
                    pending.push(Pending::Session((*e.session).clone()));
                }
            }
        }
        if mutated {
            self.sync_counts(&st);
            self.bump_state();
        }
        let mut hot: Vec<PathBuf> = st
            .sessions
            .values()
            .filter(|e| e.session.status == Status::Work || now - e.session.updated_at < 60_000)
            .map(|e| e.src.clone())
            .collect();
        hot.sort();
        hot.dedup();
        *self.hot.lock().unwrap() = hot;
        pending
    }

    // ---------------------------------------------------------------- index

    /// Blocking initial index: restore cache, read new/changed sources in parallel.
    pub fn index(&self) -> IndexReport {
        let t0 = Instant::now();
        let now = now_ms();
        let mut cached = self.opts.cache_path.as_deref().map(|p| cache::load(p, &self.tag)).unwrap_or_default();

        let discovered: Vec<(usize, PathBuf)> = std::thread::scope(|s| {
            let hs: Vec<_> = self
                .adapters
                .iter()
                .enumerate()
                .map(|(i, a)| s.spawn(move || a.discover().into_iter().map(|p| (i, p)).collect::<Vec<_>>()))
                .collect();
            hs.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
        });
        let discovered: Vec<(usize, PathBuf)> = discovered.into_iter().filter(|(_, p)| self.admit(p)).collect();

        let mut jobs: Vec<(usize, PathBuf, Option<Cursor>)> = Vec::new();
        let mut restored = 0;
        {
            let mut st = self.state.write().unwrap();
            for (i, path) in &discovered {
                let harness = self.adapters[*i].info().id;
                match cached.remove(path).filter(|c| c.harness == harness) {
                    Some(c) => {
                        let changed = self.adapters[*i].changed(path, &c.cursor);
                        self.restore(&mut st, *i, c.clone());
                        if changed {
                            jobs.push((*i, path.clone(), Some(c.cursor)));
                        } else {
                            restored += 1;
                        }
                    }
                    None => jobs.push((*i, path.clone(), None)),
                }
            }
        }

        let errors = AtomicUsize::new(0);
        let next = AtomicUsize::new(0);
        let threads = self.opts.threads.clamp(1, 64);
        // Bounded: the readers outpace the one thread applying their output, and an unbounded
        // queue would hold every parsed file at once (a peak the heap never gives back whole).
        let (rtx, rrx) = std::sync::mpsc::sync_channel::<(usize, PathBuf, ReadOutput)>(threads);
        std::thread::scope(|s| {
            for _ in 0..threads {
                let rtx = rtx.clone();
                let (jobs, next, errors) = (&jobs, &next, &errors);
                s.spawn(move || {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some((a, p, c)) = jobs.get(i) else { break };
                        match self.adapters[*a].read(p, c.as_ref()) {
                            Ok(out) => {
                                let _ = rtx.send((*a, p.clone(), out));
                            }
                            Err(err) => {
                                errors.fetch_add(1, Ordering::Relaxed);
                                self.note_error(&format!("{}: {err:#}", p.display()));
                            }
                        }
                    }
                });
            }
            drop(rtx);
            for (a, p, out) in rrx {
                let mut st = self.state.write().unwrap();
                self.apply(&mut st, a, &p, out, false, now);
            }
        });

        {
            let mut st = self.state.write().unwrap();
            self.load_archived(&mut st);
            st.recompute_all_families();
            self.sync_counts(&st);
            self.bump_membership();
            self.bump_state();
        }
        for i in 0..self.adapters.len() {
            if let Some(list) = self.adapters[i].live() {
                self.apply_live(i, list, now_ms());
            }
        }
        self.tick(now_ms());
        self.refresh_roots_cache();
        // Pre-warm the published snapshot so the very first HTTP request hits the fast path.
        let snap = self.sessions_snapshot();
        let report = IndexReport {
            ms: t0.elapsed().as_millis() as u64,
            files: discovered.len(),
            read: jobs.len(),
            restored,
            sessions: snap.sorted.len(),
            errors: errors.load(Ordering::Relaxed),
        };
        {
            let mut s = self.stats.lock().unwrap();
            s.index_ms = report.ms;
            s.indexed_files = report.files;
            s.restored_from_cache = report.restored;
        }
        self.dirty.store(true, Ordering::Relaxed);
        report
    }

    fn restore(&self, st: &mut State, adapter: usize, c: CachedSource) {
        let mut keys = Vec::new();
        let base_rev = self.state_gen.load(Ordering::Relaxed);
        for cs in c.sessions {
            let key = cs.session.key.clone();
            let key_arc: Arc<str> = Arc::from(key.as_str());
            keys.push(key.clone());
            st.sessions.insert(
                key,
                Entry {
                    key_arc,
                    rev: base_rev,
                    model_rev: 0,
                    session: Arc::new(cs.session),
                    tracker_since: cs.tracker.since,
                    turn_ended: false,
                    tracker: cs.tracker,
                    title_rank: cs.title_rank,
                    adapter,
                    src: c.path.clone(),
                    live_pid: None,
                    live_status: None,
                    archive: None,
                },
            );
        }
        st.sources.insert(c.path, SourceState { adapter, cursor: c.cursor, keys });
    }

    fn note_error(&self, msg: &str) {
        tracing::debug!("read error: {msg}");
        let mut s = self.stats.lock().unwrap();
        s.read_errors += 1;
        s.last_error = Some(msg.to_owned());
    }

    pub fn save_cache(&self) -> Result<()> {
        let Some(path) = &self.opts.cache_path else { return Ok(()) };
        // Hold `state.read()` only long enough to copy lightweight Arc pointers & cursors;
        // deep cloning and JSON serialization run completely lock-free afterwards.
        let raw = {
            let st = self.state.read().unwrap();
            st.sources
                .iter()
                .map(|(p, s)| {
                    let sessions: Vec<_> = s
                        .keys
                        .iter()
                        .filter_map(|k| st.sessions.get(k))
                        .map(|e| (e.session.clone(), e.tracker.clone(), e.title_rank))
                        .collect();
                    (s.adapter, p.clone(), s.cursor.clone(), sessions)
                })
                .collect::<Vec<_>>()
        };
        let sources = raw
            .into_iter()
            .map(|(adapter, path, cursor, sessions)| CachedSource {
                harness: self.adapters[adapter].info().id.to_owned(),
                path,
                cursor,
                sessions: sessions
                    .into_iter()
                    .map(|(session, tracker, title_rank)| CachedSession {
                        session: Session { pid: None, ..(*session).clone() },
                        tracker,
                        title_rank,
                    })
                    .collect(),
            })
            .collect();
        let file = CacheFile { tag: self.tag.clone(), sources };
        cache::save(path, &file)?;
        self.dirty.store(false, Ordering::Relaxed);
        Ok(())
    }

    // ---------------------------------------------------------------- live loop

    /// Run forever: filesystem watch + hot polling + live probes + staleness ticks.
    /// Call [`Engine::index`] first.
    pub async fn run(self: Arc<Self>) -> Result<()> {
        // What the initial index read and parsed is garbage now.
        let _ = tokio::task::spawn_blocking(crate::util::trim_heap).await;
        let mut trimmed = Instant::now();
        let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
        let _watcher = self.start_watcher(tx.clone());
        // Close the window between `index()` and the watcher becoming active.
        let _ = tx.send(Msg::Rescan);

        spawn_ticker(tx.clone(), self.opts.rescan, || Msg::Rescan);
        tokio::spawn(self.clone().usage_loop());
        if let Some(every) = self.opts.update_check {
            // Check once at start, then periodically; the fetch itself runs blocking.
            let _ = tx.send(Msg::UpdateTick);
            spawn_ticker(tx.clone(), every, || Msg::UpdateTick);
        }
        let me = self.clone();
        let probed = tokio::task::spawn_blocking(move || {
            (0..me.adapters.len())
                .filter(|&i| !me.adapters[i].live_roots().is_empty() || me.adapters[i].live().is_some())
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for i in probed {
            spawn_ticker(tx.clone(), self.opts.live_poll, move || Msg::Live(i));
        }
        let mut hot = tokio::time::interval(self.opts.hot_poll);
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut save = tokio::time::interval(Duration::from_secs(30));
        hot.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                Some(msg) = rx.recv() => {
                    let mut changed: Vec<PathBuf> = Vec::new();
                    let mut seen = HashSet::new();
                    let mut live: HashSet<usize> = HashSet::new();
                    let mut probed: Vec<(usize, Vec<LiveSession>)> = Vec::new();
                    let mut rescan = false;
                    let mut update = false;
                    let mut push = |m: Msg| match m {
                        Msg::Changed(p) => { if seen.insert(p.clone()) { changed.push(p) } }
                        Msg::Live(i) => { live.insert(i); }
                        Msg::Probed(i, list) => probed.push((i, list)),
                        Msg::Rescan => rescan = true,
                        Msg::UpdateTick => update = true,
                        Msg::UpdateApplied(info) => self.set_update(info),
                    };
                    push(msg);
                    while let Ok(m) = rx.try_recv() { push(m) }
                    if rescan {
                        for p in self.clone().rescan().await {
                            if seen.insert(p.clone()) { changed.push(p) }
                        }
                    }
                    for p in changed { self.clone().process(p).await; }
                    for (i, list) in probed {
                        let p = self.apply_live(i, list, now_ms());
                        self.publish(p);
                    }
                    for i in live { self.spawn_probe(i, tx.clone()); }
                    if update { self.spawn_update_check(tx.clone()); }
                }
                _ = hot.tick() => {
                    for p in self.clone().hot_sources().await { self.clone().process(p).await; }
                }
                _ = tick.tick() => {
                    let p = self.tick(now_ms());
                    self.publish(p);
                }
                _ = save.tick() => {
                    if self.dirty.load(Ordering::Relaxed) {
                        let me = self.clone();
                        let trim = trimmed.elapsed() >= TRIM_EVERY;
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = me.save_cache();
                            if trim {
                                crate::util::trim_heap();
                            }
                        })
                        .await;
                        if trim {
                            trimmed = Instant::now();
                        }
                    }
                }
            }
        }
    }

    fn start_watcher(self: &Arc<Self>, tx: mpsc::UnboundedSender<Msg>) -> Option<watch::Watcher> {
        let mut roots: Vec<PathBuf> = Vec::new();
        let mut live_roots: Vec<(usize, PathBuf)> = Vec::new();
        for (i, a) in self.adapters.iter().enumerate() {
            roots.extend(a.roots());
            for r in a.live_roots() {
                roots.push(r.clone());
                live_roots.push((i, r));
            }
        }
        let me = Arc::downgrade(self);
        let res = watch::watch(&roots, move |ev| {
            let Some(me) = me.upgrade() else { return };
            match ev {
                watch::Change::Path(p) => {
                    for (i, r) in &live_roots {
                        if p.starts_with(r) {
                            let _ = tx.send(Msg::Live(*i));
                        }
                    }
                    for a in &me.adapters {
                        if let Some(src) = a.source_for(&p) {
                            let _ = tx.send(Msg::Changed(src));
                            break;
                        }
                    }
                    // A cleaned-up directory moved back from the trash: find its transcripts now.
                    if me.tombstoned(&p) {
                        let _ = tx.send(Msg::Rescan);
                    }
                }
                watch::Change::Rescan => {
                    let _ = tx.send(Msg::Rescan);
                }
            }
        });
        match res {
            Ok(w) => Some(w),
            Err(err) => {
                tracing::warn!("filesystem watch unavailable, relying on polling: {err:#}");
                None
            }
        }
    }

    /// The hot sources (see [`Engine::tick`]) that moved past their cursor.
    /// Copies cursors under a brief read lock, then runs `changed()` stat checks off the async loop.
    async fn hot_sources(self: Arc<Self>) -> Vec<PathBuf> {
        let hot = self.hot.lock().unwrap().clone();
        if hot.is_empty() {
            return Vec::new();
        }
        let check: Vec<(PathBuf, usize, Cursor)> = {
            let st = self.state.read().unwrap();
            hot.into_iter().filter_map(|p| st.sources.get(&p).map(|s| (p, s.adapter, s.cursor.clone()))).collect()
        };
        if check.is_empty() {
            return Vec::new();
        }
        tokio::task::spawn_blocking(move || {
            check.into_iter().filter(|(p, a, c)| self.adapters[*a].changed(p, c)).map(|(p, _, _)| p).collect()
        })
        .await
        .unwrap_or_default()
    }

    async fn rescan(self: Arc<Self>) -> Vec<PathBuf> {
        let me = self.clone();
        let found = tokio::task::spawn_blocking(move || {
            me.refresh_roots_cache();
            me.adapters.iter().flat_map(|a| a.discover()).collect::<HashSet<PathBuf>>()
        })
        .await
        .unwrap_or_default();
        // Snapshot source metadata under a brief read lock, then run all filesystem stat checks
        // in `spawn_blocking` so `state.read()` is never held across disk I/O.
        let (unseen, known, missing) = {
            let st = self.state.read().unwrap();
            let mut unseen = Vec::new();
            let mut known = Vec::new();
            for p in &found {
                match st.sources.get(p) {
                    Some(s) => known.push((p.clone(), s.adapter, s.cursor.clone())),
                    None => unseen.push(p.clone()),
                }
            }
            let missing: Vec<PathBuf> = st.sources.keys().filter(|p| !found.contains(*p)).cloned().collect();
            (unseen, known, missing)
        };
        let me = self.clone();
        let (mut new, gone) = tokio::task::spawn_blocking(move || {
            let changed: Vec<PathBuf> =
                known.into_iter().filter(|(p, a, c)| me.adapters[*a].changed(p, c)).map(|(p, _, _)| p).collect();
            let gone: Vec<PathBuf> = missing.into_iter().filter(|p| !p.exists()).collect();
            (changed, gone)
        })
        .await
        .unwrap_or_default();
        new.extend(unseen);
        if !gone.is_empty() {
            let mut st = self.state.write().unwrap();
            let pending: Vec<Pending> = gone.iter().flat_map(|p| self.remove_source(&mut st, p)).collect();
            drop(st);
            self.publish(pending);
        }
        new
    }

    async fn process(self: Arc<Self>, src: PathBuf) {
        let p = src.clone();
        let exists = tokio::task::spawn_blocking(move || p.exists()).await.unwrap_or(true);
        if !exists {
            let pending = {
                let mut st = self.state.write().unwrap();
                self.remove_source(&mut st, &src)
            };
            self.publish(pending);
            return;
        }
        if self.tombstoned(&src) {
            let (me, p) = (self.clone(), src.clone());
            if !tokio::task::spawn_blocking(move || me.admit(&p)).await.unwrap_or(false) {
                return;
            }
        }
        let known = {
            let st = self.state.read().unwrap();
            st.sources.get(&src).map(|s| (s.adapter, s.cursor.clone()))
        };
        let (adapter, cursor) = match known {
            Some((a, c)) => (a, Some(c)),
            // A source born while running is new content: follow it from the start so its
            // first records are broadcast (adapters fall back to a summary when it is huge).
            None => match self.adapters.iter().position(|a| a.source_for(&src).as_deref() == Some(src.as_path())) {
                Some(a) => (a, Some(Cursor::default())),
                None => return,
            },
        };
        let a = self.adapters[adapter].clone();
        let path = src.clone();
        let res = tokio::task::spawn_blocking(move || {
            let out = a.read(&path, cursor.as_ref());
            let still_there = out.is_ok() || path.exists();
            (out, still_there)
        })
        .await;
        match res {
            Ok((Ok(out), _)) => {
                let pending = {
                    let mut st = self.state.write().unwrap();
                    self.apply(&mut st, adapter, &src, out, true, now_ms())
                };
                self.publish(pending);
                self.usage_touch(&src);
            }
            Ok((Err(err), still_there)) => {
                if !self.tombstoned(&src) && still_there {
                    self.note_error(&format!("{}: {err:#}", src.display()));
                }
            }
            Err(err) => self.note_error(&format!("{}: {err}", src.display())),
        }
    }

    /// Probe liveness off the loop; the result comes back as [`Msg::Probed`].
    fn spawn_probe(self: &Arc<Self>, adapter: usize, tx: mpsc::UnboundedSender<Msg>) {
        // A probe only marks this adapter's sessions (see `apply_live`): with none, it would run
        // `ps` / `lsof` for nothing, every second, for each harness the user has never used.
        let has_sessions = {
            let st = self.state.read().unwrap();
            st.sessions.values().any(|e| e.adapter == adapter && e.archive.is_none())
        };
        if !has_sessions || self.probing[adapter].swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let a = me.adapters[adapter].clone();
            let res = tokio::task::spawn_blocking(move || a.live()).await;
            me.probing[adapter].store(false, Ordering::Release);
            if let Ok(Some(list)) = res {
                let _ = tx.send(Msg::Probed(adapter, list));
            }
        });
    }
    /// Fetch the crates.io index off the loop; the result comes back as [`Msg::UpdateApplied`].
    fn spawn_update_check(self: &Arc<Self>, tx: mpsc::UnboundedSender<Msg>) {
        if self.updating.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let res = tokio::task::spawn_blocking(crate::update::check).await;
            me.updating.store(false, Ordering::Release);
            if let Ok(info) = res {
                let _ = tx.send(Msg::UpdateApplied(info));
            }
        });
    }

    fn set_update(&self, info: crate::update::UpdateInfo) {
        if info.available {
            tracing::info!(
                "uniflo {} 可用（当前 {}），运行 `uniflo update` 升级",
                info.latest.as_deref().unwrap_or("?"),
                info.current
            );
        } else if let Some(err) = &info.error {
            tracing::debug!("update check failed: {err}");
        }
        if let Some(pre) = &info.latest_prerelease {
            tracing::info!("检测到预发布 {pre}（不保证稳定），如需试用：`uniflo update --pre`");
        }
        *self.update_info.write().unwrap() = Some(info.clone());
        self.stats.lock().unwrap().update = Some(info);
    }

    /// Feed a source change directly (tests, external triggers).
    pub async fn notify_path(self: &Arc<Self>, path: PathBuf) {
        let src = self.adapters.iter().find_map(|a| a.source_for(&path)).unwrap_or(path);
        self.clone().process(src).await;
    }
}

fn spawn_ticker(tx: mpsc::UnboundedSender<Msg>, every: Duration, make: impl Fn() -> Msg + Send + 'static) {
    tokio::spawn(async move {
        let mut iv = tokio::time::interval(every);
        iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        iv.tick().await;
        loop {
            iv.tick().await;
            if tx.send(make()).is_err() {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use uniflo_schema::Event;

    #[test]
    fn refresh_preserves_status_since_during_same_effective_status() {
        let mut entry = Entry::new("toy:s1".into(), "toy", "s1", 0, Path::new("/tmp/s1.jsonl"), 1);
        let w = Windows { stale_ms: 600_000, settle_ms: 90_000 };

        // Tracker is Idle, but live process/status override indicates Work at t=1000.
        entry.live_status = Some(Status::Work);
        entry.refresh(1000, w);
        assert_eq!(entry.session.status, Status::Work);
        assert_eq!(entry.session.status_since, 1000);

        // Activity updates arrive while live_status is still Work, advancing tracker.last to 1500.
        entry.observe(&Event {
            id: "e1".into(),
            session: "toy:s1".into(),
            ts: 1500,
            pos: None,
            partial: false,
            truncated: false,
            body: Body::ToolCall { call_id: "c1".into(), name: "bash".into(), input: serde_json::Value::Null },
        });
        // Subsequent refresh must NOT advance status_since to 1500 while continuously working.
        entry.refresh(1600, w);
        assert_eq!(entry.session.status, Status::Work);
        assert_eq!(entry.session.status_since, 1000);

        // Turn completes: status transitions to Idle at t=2000.
        entry.live_status = None;
        entry.observe(&Event {
            id: "e2".into(),
            session: "toy:s1".into(),
            ts: 2000,
            pos: None,
            partial: false,
            truncated: false,
            body: Body::TurnEnd { reason: None },
        });
        entry.refresh(2000, w);
        assert_eq!(entry.session.status, Status::Idle);
        assert_eq!(entry.session.status_since, 2000);

        // Subsequent idle refresh retains idle status_since.
        entry.refresh(2500, w);
        assert_eq!(entry.session.status, Status::Idle);
        assert_eq!(entry.session.status_since, 2000);

        // New turn begins at t=3000: transitions to Work.
        entry.observe(&Event {
            id: "e3".into(),
            session: "toy:s1".into(),
            ts: 3000,
            pos: None,
            partial: false,
            truncated: false,
            body: Body::UserMessage { text: "next turn".into(), synthetic: false },
        });
        entry.refresh(3000, w);
        assert_eq!(entry.session.status, Status::Work);
        assert_eq!(entry.session.status_since, 3000);
    }

    fn event(ts: i64, body: Body) -> Event {
        Event { id: format!("e{ts}"), session: "toy:s1".into(), ts, pos: None, partial: false, truncated: false, body }
    }

    #[test]
    fn refresh_restarts_work_after_batched_turn_boundary() {
        let w = Windows { stale_ms: 600_000, settle_ms: 90_000 };
        for (live_status, partial, expected_since) in
            [(None, false, 3000), (Some(Status::Work), false, 1000), (None, true, 1000)]
        {
            let mut entry = Entry::new("toy:s1".into(), "toy", "s1", 0, Path::new("/tmp/s1.jsonl"), 1);
            entry.observe(&event(1000, Body::UserMessage { text: "first".into(), synthetic: false }));
            entry.refresh(1000, w);
            entry.live_status = live_status;

            let mut end = event(2000, Body::TurnEnd { reason: None });
            end.partial = partial;
            entry.observe(&end);
            entry.observe(&event(3000, Body::UserMessage { text: "next".into(), synthetic: false }));
            let changed = entry.refresh(3000, w);

            assert_eq!(entry.session.status, Status::Work);
            assert_eq!(entry.session.status_since, expected_since, "live={live_status:?}, partial={partial}");
            assert_eq!(changed, expected_since == 3000, "a new work stint must emit a session snapshot");
            assert!(!entry.refresh(3500, w));
        }
    }

    #[test]
    fn refresh_restarts_work_after_published_staleness() {
        let mut entry = Entry::new("toy:s1".into(), "toy", "s1", 0, Path::new("/tmp/s1.jsonl"), 1);
        let w = Windows { stale_ms: 1000, settle_ms: 1000 };
        entry.observe(&event(1000, Body::TurnStart {}));
        entry.refresh(1000, w);
        entry.refresh(2001, w);
        assert_eq!((entry.session.status, entry.session.status_since), (Status::Idle, 2000));

        entry.observe(&event(
            3000,
            Body::ToolResult { call_id: "c1".into(), name: None, output: "done".into(), is_error: false },
        ));
        assert!(entry.refresh(3000, w));
        assert_eq!((entry.session.status, entry.session.status_since), (Status::Work, 3000));
        assert!(!entry.refresh(3500, w));
    }

    #[test]
    fn refresh_preserves_live_work_slot_after_transcript_replay() {
        let mut entry = Entry::new("toy:s1".into(), "toy", "s1", 0, Path::new("/tmp/s1.jsonl"), 1);
        let w = Windows { stale_ms: 600_000, settle_ms: 90_000 };
        entry.live_status = Some(Status::Work);
        entry.refresh(1000, w);
        let events = [
            event(1500, Body::TurnStart {}),
            event(2000, Body::TurnEnd { reason: None }),
            event(3000, Body::TurnStart {}),
        ];
        for e in &events {
            entry.observe(e);
        }
        assert!(!entry.refresh(3000, w));
        assert_eq!(entry.session.status_since, 1000);

        entry.live_status = None;
        entry.tracker = StatusTracker::default();
        for e in &events {
            entry.observe(e);
        }
        assert!(!entry.refresh(3500, w));
        assert_eq!((entry.session.status, entry.session.status_since), (Status::Work, 1000));
    }

    #[test]
    fn health_snapshot_and_session_arc_work_without_rebuilding_snapshot() {
        let eng = Engine::new(
            Vec::new(),
            EngineOptions { cache_path: None, usage: false, data_dir: None, ..Default::default() },
        );
        assert_eq!(eng.health_snapshot().sessions, 0);
        assert_eq!(eng.health_snapshot().working, 0);

        // Mutate `state` + `sync_counts` + `bump_state` without calling `sessions_snapshot()`.
        {
            let mut st = eng.state.write().unwrap();
            let mut parent = Entry::new("toy:p".into(), "toy", "p", 0, Path::new("/tmp/p.jsonl"), 1);
            parent.observe(&event(1000, Body::TurnStart {}));
            parent.refresh(1000, eng.windows());
            st.sessions.insert("toy:p".into(), parent);

            let mut child = Entry::new("toy:c".into(), "toy", "c", 0, Path::new("/tmp/c.jsonl"), 1);
            child.apply_meta(MetaPatch { parent: Some("p".into()), ..Default::default() }, "toy");
            child.refresh(1000, eng.windows());
            st.sessions.insert("toy:c".into(), child);
            st.recompute_all_families();
            eng.sync_counts(&st);
            eng.bump_membership();
            eng.bump_state();
        }

        // Snapshot is still at generation 0 (< state_gen 2), yet health and session_arc reflect state.
        let health = eng.health_snapshot();
        assert_eq!(health.sessions, 2);
        assert_eq!(health.working, 1);
        assert_eq!(eng.session_arc("toy:p").unwrap().status, Status::Work);
        assert_eq!(
            eng.snapshot.read().unwrap().generation,
            0,
            "neither health nor session_arc forced a snapshot build"
        );

        // Trajectory cache tag strictly increases when the child's revision bumps.
        let t1 = eng.trajectory_cache_tag("toy:p").unwrap();
        {
            let mut st = eng.state.write().unwrap();
            let c = st.sessions.get_mut("toy:c").unwrap();
            c.rev += 1;
        }
        let t2 = eng.trajectory_cache_tag("toy:p").unwrap();
        assert!(t2 > t1, "child revision change must advance parent trajectory tag ({t1:?} -> {t2:?})");
    }
}

//! Engine side of usage and cost: the background ledger builder, follow-ups, persistence,
//! price refresh / sync, and the queries the gateway and CLI serve.
//!
//! Startup never waits for it: `index()` stays head+tail, then `run()` restores cached
//! ledgers, follows what changed since, and reads every remaining source completely on a
//! few background threads (progress in [`UsageProgress`]). Afterwards each source change the
//! engine applies is followed from the ledger's own cursor, and the touched sessions'
//! `usage` totals go out as `session` envelopes.

use super::{Engine, Pending};
use crate::adapter::{HistoryQuery, MetaPatch, Record};
use crate::pricing::{Pricing, sync};
use crate::trajectory;
use crate::usage::{Ledger, Names, Phase, SourceLedger, report, store};
use crate::util::now_ms;
use anyhow::{Result, anyhow};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uniflo_schema::{
    ModelUsage, PricingStatus, Session, SessionTrajectory, SessionUsageDetail, UsageProgress, UsageReport, session_key,
};

/// Periodic catalog sync of a daemon: first run `delay` after start, then every `every`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PriceSync {
    pub delay: Duration,
    pub every: Duration,
}

impl Default for PriceSync {
    fn default() -> Self {
        PriceSync { delay: Duration::from_secs(60), every: Duration::from_secs(6 * 3600) }
    }
}

pub(super) enum UsageMsg {
    Changed(PathBuf),
    Removed(PathBuf),
}

const SAVE_EVERY: Duration = Duration::from_secs(300);

enum Follow {
    Done,
    Rebuild,
}

impl Engine {
    pub fn pricing(&self) -> &Pricing {
        &self.pricing
    }

    pub(super) fn usage_touch(&self, src: &Path) {
        if let Some(tx) = &*self.usage_tx.lock().unwrap() {
            let _ = tx.send(UsageMsg::Changed(src.to_path_buf()));
        }
    }

    pub(super) fn usage_gone(&self, src: &Path) {
        if let Some(tx) = &*self.usage_tx.lock().unwrap() {
            let _ = tx.send(UsageMsg::Removed(src.to_path_buf()));
        }
    }

    // ---------------------------------------------------------------- queries

    pub fn usage_progress(&self) -> UsageProgress {
        let total = self.usage_total.load(Ordering::Acquire);
        let done = self.usage_done.load(Ordering::Acquire);
        let started = self.usage_started.load(Ordering::Acquire);
        UsageProgress { ready: started && done == total, done, total }
    }

    /// Aggregate `sessions` (filtered by the caller) per `q`.
    pub fn usage_report(&self, sessions: &[&Session], q: &report::Query) -> UsageReport {
        self.pricing.refresh();
        let p = self.pricing.current();
        report::report(&self.usage.read().unwrap(), sessions, q, &p, now_ms())
    }

    /// Model names seen in `sessions` with their catalog match and totals.
    pub fn models(&self, sessions: &[&Session]) -> Vec<ModelUsage> {
        self.pricing.refresh();
        let p = self.pricing.current();
        self.usage.read().unwrap().models(sessions.iter().map(|s| s.key.as_str()), &p)
    }

    pub fn pricing_status(&self) -> PricingStatus {
        self.pricing.refresh();
        self.pricing.status(now_ms())
    }

    /// Per-step usage of one session. Blocking: before its ledger is built the session's full
    /// history is read once through the adapter.
    pub fn session_usage(&self, key: &str) -> Result<SessionUsageDetail> {
        self.pricing.refresh();
        let p = self.pricing.current();
        let (adapter, src, id, archived, model) = {
            let route =
                self.routes.read().unwrap().get(key).cloned().ok_or_else(|| anyhow!("unknown session {key}"))?;
            (self.adapters[route.adapter].clone(), route.src, route.id, route.archived, route.model)
        };
        {
            let u = self.usage.read().unwrap();
            let ready = u.source(&src).is_some_and(|s| s.phase == Phase::Ready);
            if let Some(l) = u.view(key).filter(|_| ready) {
                return Ok(l.detail(key, &p));
            }
        }
        let mut l = Ledger::default();
        let mut names = Names::default();
        if archived {
            l.apply(&Record::Meta(MetaPatch { model, ..Default::default() }), &mut names, &p);
            for e in Self::archived_history(&src, &HistoryQuery { before: None, limit: usize::MAX / 2 })? {
                l.apply(&Record::Event(e), &mut names, &p);
            }
        } else {
            adapter.read_all(&src, std::slice::from_ref(&id), &mut |sid, rec| {
                if sid == id {
                    l.apply(&rec, &mut names, &p);
                }
            })?;
        }
        Ok(l.detail(key, &p))
    }

    /// The call chain of one session: its full transcript read once in source order (an
    /// archived session from its archive), and its direct sub-sessions hung on the calls that
    /// started them. Blocking.
    pub fn session_trajectory(&self, key: &str) -> Result<SessionTrajectory> {
        self.pricing.refresh();
        let p = self.pricing.current();
        let (adapter, src, id, archived, model) = {
            let route =
                self.routes.read().unwrap().get(key).cloned().ok_or_else(|| anyhow!("unknown session {key}"))?;
            (self.adapters[route.adapter].clone(), route.src, route.id, route.archived, route.model)
        };
        let (_, kids_arcs) = self.children_for_parent(key);
        let kids: Vec<Session> = kids_arcs.into_iter().map(|s| (*s).clone()).collect();
        let mut b = trajectory::Builder::new(key, &p);
        if archived {
            // Archives keep one event per id, so a message's usage sits ahead of its later lines.
            b.push(&Record::Meta(MetaPatch { model, ..Default::default() }));
            for e in Self::archived_history(&src, &HistoryQuery { before: None, limit: usize::MAX / 2 })? {
                b.push(&Record::Event(e));
            }
        } else {
            adapter.read_all(&src, std::slice::from_ref(&id), &mut |sid, rec| {
                if sid == id {
                    b.push(&rec);
                }
            })?;
        }
        let mut t = b.finish();
        trajectory::link_children(&mut t, &kids);
        Ok(t)
    }

    // ---------------------------------------------------------------- building

    fn usage_tag(&self) -> String {
        format!("{}/usage{}", self.tag, crate::usage::LEDGER_VERSION)
    }

    fn usage_cache_path(&self) -> Option<PathBuf> {
        self.opts.cache_path.as_deref().map(store::path_for)
    }

    /// Load cached ledgers for known sources; everything else is queued for a full read
    /// (most recently active first). Returns the queue.
    fn usage_restore(&self) -> Vec<PathBuf> {
        // When `index_usage()` already populated the in-memory ledger before `run()`, avoid
        // redundantly reloading `usage-v1.json`, repricing all ledgers, and bumping `usage_gen`.
        let already_loaded: HashSet<PathBuf> = {
            let u = self.usage.read().unwrap();
            if u.started { u.sources().map(|(p, _)| p.clone()).collect() } else { HashSet::new() }
        };
        let p = self.pricing.current();
        let generation = self.pricing.generation();
        let mut queue: Vec<(i64, PathBuf)> = Vec::new();
        let mut restored: Vec<String> = Vec::new();
        // Copy only source metadata under a brief read lock, then reprice every restored ledger
        // completely lock-free so startup/restore never holds `state.read()` or `usage.write()`
        // across thousands of ledgers.
        let sources: Vec<(PathBuf, usize, String, i64)> = {
            let st = self.state.read().unwrap();
            st.sources
                .iter()
                .filter(|(path, _)| !already_loaded.contains(*path))
                .map(|(path, s)| {
                    let harness = self.adapters[s.adapter].info().id.to_owned();
                    let recent = s
                        .keys
                        .iter()
                        .filter_map(|k| st.sessions.get(k))
                        .map(|e| e.session.updated_at)
                        .max()
                        .unwrap_or(0);
                    (path.clone(), s.adapter, harness, recent)
                })
                .collect()
        };
        let archived: Vec<_> = if already_loaded.is_empty() {
            self.archived_ledgers()
        } else {
            self.archived_ledgers().into_iter().filter(|(path, _, _)| !already_loaded.contains(path)).collect()
        };
        if !already_loaded.is_empty() && sources.is_empty() && archived.is_empty() {
            return Vec::new();
        }
        let mut cached = match self.usage_cache_path() {
            Some(p) => store::load(&p, &self.usage_tag()),
            None => Default::default(),
        };
        let mut ready_installs = Vec::new();
        let mut queued_installs = Vec::new();
        for (path, adapter, harness, recent) in sources {
            match cached.remove(&path).filter(|c| c.0 == harness) {
                Some((h, cursor, mut ledgers)) => {
                    for l in ledgers.values_mut() {
                        l.reprice(&p, generation);
                    }
                    restored.extend(ledgers.keys().cloned());
                    ready_installs.push((path, adapter, h, cursor, ledgers));
                }
                None => {
                    queue.push((recent, path.clone()));
                    queued_installs.push((path, SourceLedger::queued(adapter, harness)));
                }
            }
        }
        {
            let mut u = self.usage.write().unwrap();
            for (path, adapter, h, cursor, ledgers) in ready_installs {
                store::install(&mut u, path, adapter, h, cursor, ledgers);
            }
            for (path, queued) in queued_installs {
                if u.source(&path).is_some_and(|s| s.phase == Phase::Ready) {
                    continue;
                }
                u.put_source(path, queued);
            }
            for (path, ledger, key) in archived {
                u.put_source(path, ledger);
                restored.push(key);
            }
            u.started = true;
            self.note_usage_change(&u);
        }
        self.refresh_sessions(&restored, false);
        queue.sort_by_key(|a| std::cmp::Reverse(a.0));
        queue.into_iter().map(|(_, p)| p).collect()
    }

    /// Full read of one source into fresh ledgers, swapped in at the end.
    fn build_source(&self, path: &Path, publish: bool) {
        let known = {
            let st = self.state.read().unwrap();
            st.sources.get(path).map(|s| {
                let harness = self.adapters[s.adapter].info().id;
                let ids: Vec<String> =
                    s.keys.iter().filter_map(|k| st.sessions.get(k)).map(|e| e.session.id.clone()).collect();
                let model_revs: HashMap<String, u64> =
                    s.keys.iter().filter_map(|k| st.sessions.get(k).map(|e| (k.clone(), e.model_rev))).collect();
                (s.adapter, harness, ids, model_revs)
            })
        };
        let Some((adapter, harness, ids, model_revs)) = known else {
            let mut u = self.usage.write().unwrap();
            if u.remove_source(path).is_some() {
                self.note_usage_change(&u);
            }
            return;
        };
        let generation = self.pricing.generation();
        let p = self.pricing.current();
        let mut ledgers: HashMap<String, Ledger> = HashMap::new();
        let mut names = Names::default();
        let res = self.adapters[adapter].read_all(path, &ids, &mut |id, rec| {
            ledgers.entry(session_key(harness, id)).or_default().apply(&rec, &mut names, &p);
        });
        let cursor = match res {
            Ok(c) => Some(c),
            Err(err) => {
                self.note_error(&format!("usage {}: {err:#}", path.display()));
                None
            }
        };
        let mut keys: Vec<String> = ledgers.keys().cloned().collect();
        keys.sort();
        for l in ledgers.values_mut() {
            l.priced_at = generation;
            l.shrink();
        }
        {
            let st = self.state.read().unwrap();
            if !st.sources.contains_key(path) {
                // Cleaned up while this read ran: the archive's ledger holds the session now.
                return;
            }
            let mut u = self.usage.write().unwrap();
            // Keys this source no longer has must drop their totals too.
            if let Some(old) = u.source(path) {
                keys.extend(old.ledgers.keys().filter(|k| !ledgers.contains_key(*k)).cloned().collect::<Vec<_>>());
            }
            let s = SourceLedger { adapter, harness: harness.to_owned(), cursor, phase: Phase::Ready, ledgers };
            u.put_source(path.to_path_buf(), s);
            u.dirty = true;
            self.note_usage_change(&u);
        }
        if self.pricing.generation() != generation {
            self.reprice(Some(&keys));
        }
        if self.usage_progress().ready {
            self.usage_settled.store(true, Ordering::Relaxed);
        }
        self.refresh_sessions_inner(&keys, Some(&model_revs), publish);
    }

    /// Full reads on a few background threads; each finished path is reported on `done`.
    fn spawn_builds(self: &Arc<Self>, queue: Vec<PathBuf>, done: mpsc::UnboundedSender<PathBuf>) {
        if queue.is_empty() {
            return;
        }
        let me = self.clone();
        std::thread::spawn(move || me.run_builds(queue, Some(done)));
    }

    fn run_builds(&self, queue: Vec<PathBuf>, done: Option<mpsc::UnboundedSender<PathBuf>>) {
        let threads = (self.opts.threads / 2).clamp(1, 8);
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..threads.min(queue.len()) {
                let (queue, next, done) = (&queue, &next, done.clone());
                s.spawn(move || {
                    while let Some(p) = queue.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let publish = self.usage_settled.load(Ordering::Relaxed) || self.usage_progress().ready;
                        self.build_source(p, publish);
                        if let Some(tx) = &done {
                            let _ = tx.send(p.clone());
                        }
                    }
                });
            }
        });
    }

    /// Read what was appended since the ledger cursor (blocking).
    fn follow_source(&self, path: &Path) -> Follow {
        let known = {
            let u = self.usage.read().unwrap();
            match u.source(path) {
                Some(s) if s.phase == Phase::Queued => return Follow::Done,
                Some(s) => Some((s.adapter, s.harness.clone(), s.cursor.clone())),
                None => None,
            }
        };
        let Some((adapter, harness, Some(cursor))) = known else {
            return if self.state.read().unwrap().sources.contains_key(path) { Follow::Rebuild } else { Follow::Done };
        };
        let a = &self.adapters[adapter];
        if !path.exists() || !a.changed(path, &cursor) {
            return Follow::Done;
        }
        let out = match a.read(path, Some(&cursor)) {
            Ok(o) => o,
            Err(err) => {
                self.note_error(&format!("usage {}: {err:#}", path.display()));
                return Follow::Done;
            }
        };
        if out.summary || out.reset {
            return Follow::Rebuild;
        }
        let p = self.pricing.current();
        let generation = self.pricing.generation();
        let mut names = Names::default();
        let mut touched: HashSet<String> = HashSet::new();
        {
            let mut u = self.usage.write().unwrap();
            for (id, rec) in &out.batch.items {
                let key = session_key(&harness, id);
                let Some(l) = u.ledger_mut(path, &key, generation) else { break };
                if l.apply(rec, &mut names, &p) {
                    touched.insert(key);
                }
            }
            let check_cwd = a.cwd_reconciler(&out.cursor).is_some();
            u.set_cursor(path, out.cursor);
            u.dirty |= check_cwd || !touched.is_empty();
            if !touched.is_empty() {
                self.note_usage_change(&u);
            }
            // A restored ledger can catch the index without billable events. Recheck
            // metadata without bumping the usage generation for a cwd-only append.
            if check_cwd && let Some(source) = u.source(path) {
                touched.extend(source.ledgers.keys().cloned());
            }
        }
        let keys: Vec<String> = touched.into_iter().collect();
        self.refresh_sessions(&keys, true);
        Follow::Done
    }

    fn requeue(&self, path: &Path) -> bool {
        let st = self.state.read().unwrap();
        let Some(s) = st.sources.get(path) else { return false };
        let mut u = self.usage.write().unwrap();
        if !u.set_phase(path, Phase::Queued) {
            let harness = self.adapters[s.adapter].info().id.to_owned();
            u.put_source(path.to_path_buf(), SourceLedger::queued(s.adapter, harness));
        }
        self.note_usage_change(&u);
        true
    }

    fn usage_drop(&self, path: &Path) {
        let mut u = self.usage.write().unwrap();
        if u.remove_source(path).is_some() {
            u.dirty = true;
            self.note_usage_change(&u);
        }
    }

    /// Recompute step costs priced with an older catalog (all ledgers, or `keys`).
    fn reprice(&self, keys: Option<&[String]>) -> Vec<String> {
        let p = self.pricing.current();
        let generation = self.pricing.generation();
        let mut changed = Vec::new();
        let mut u = self.usage.write().unwrap();
        for (k, l) in u.ledgers_mut() {
            if l.priced_at != generation && keys.is_none_or(|ks| ks.contains(k)) {
                l.reprice(&p, generation);
                changed.push(k.clone());
            }
        }
        if !changed.is_empty() {
            self.note_usage_change(&u);
        }
        changed.sort();
        changed.dedup();
        changed
    }

    /// Write ledger totals into the session snapshots, and the family totals above them;
    /// `publish` sends `session` envelopes for every session that changed.
    pub(super) fn refresh_sessions(&self, keys: &[String], publish: bool) {
        self.refresh_sessions_inner(keys, None, publish);
    }

    /// Like [`refresh_sessions`], and when `model_revs` holds the per-session `model_rev` captured
    /// before a full `read_all`, also reconciles `Session.model` from the authoritative
    /// full-transcript ledger (healing mid-file switches or models missed by head+tail summary scans
    /// without clobbering a newer live model update, and unaffected by concurrent `family` / `live`
    /// `rev` bumps). A restored or caught-up full cursor can also repair a missed cwd.
    fn refresh_sessions_inner(&self, keys: &[String], model_revs: Option<&HashMap<String, u64>>, publish: bool) {
        if keys.is_empty() {
            return;
        }
        let p = self.pricing.current();
        let mut cwd_candidates = HashMap::new();
        let sums: Vec<(&String, _, Option<String>)> = {
            let u = self.usage.read().unwrap();
            keys.iter()
                .map(|k| {
                    if let Some((path, source)) = u.sole_source(k)
                        && source.phase == Phase::Ready
                        && let Some(cursor) = &source.cursor
                        && let Some(merge) = self.adapters[source.adapter].cwd_reconciler(cursor)
                    {
                        cwd_candidates.insert(k, (path.clone(), source.clone(), merge));
                    }
                    let view = u.view(k);
                    let sum = view.as_ref().and_then(|l| l.summary(&p)).map(Box::new);
                    let model = view
                        .as_ref()
                        .and_then(|l| l.model.as_deref())
                        .filter(|m| !m.trim().is_empty() && *m != "<synthetic>")
                        .map(str::to_owned);
                    (k, sum, model)
                })
                .collect()
        };
        let mut out = Vec::new();
        let mut any_changed = false;
        {
            let mut st = self.state.write().unwrap();
            let mut moved: Vec<String> = Vec::new();
            let mut cwd_changed = HashSet::new();
            let super::State { sessions, sources } = &mut *st;
            for (k, sum, model) in sums {
                if let Some(e) = sessions.get_mut(k) {
                    let mut changed = false;
                    // A full read can race a follow, rewrite, or cleanup. Repair only an
                    // identical source snapshot; never replace the rest of its cursor.
                    if let Some((path, ledger, merge)) = cwd_candidates.remove(k)
                        && e.src == path
                        && e.archive.is_none()
                        && let Some(src) = sources.get_mut(&path)
                        && src.adapter == ledger.adapter
                        && src.keys.len() == 1
                        && let Some(full) = &ledger.cursor
                        && (src.cursor.offset, src.cursor.size, src.cursor.mtime_ms)
                            == (full.offset, full.size, full.mtime_ms)
                        && let Some(cwd) = merge(&e.session.id, &mut src.cursor, full)
                    {
                        any_changed = true; // persist the cursor even when the cwd did not move
                        if e.session.cwd.as_deref() != Some(&cwd) {
                            Arc::make_mut(&mut e.session).cwd = Some(cwd);
                            cwd_changed.insert(k.as_str());
                            changed = true;
                        }
                    }
                    if e.session.usage != sum {
                        Arc::make_mut(&mut e.session).usage = sum;
                        changed = true;
                    }
                    if let Some(m) = model
                        && e.session.model.as_deref() != Some(m.as_str())
                        && (e.session.model.is_none() || model_revs.is_some_and(|r| r.get(k) == Some(&e.model_rev)))
                    {
                        Arc::make_mut(&mut e.session).model = Some(m);
                        e.model_rev = e.model_rev.wrapping_add(1);
                        changed = true;
                    }
                    if changed {
                        e.rev = e.rev.wrapping_add(1);
                        moved.push(k.clone());
                    }
                }
            }
            // A session's totals are part of its own family and of every family above it.
            let roots = st.family_roots(moved.iter().map(String::as_str));
            let seen: HashSet<String> = moved.iter().cloned().collect();
            moved.extend(st.recompute_families(&roots).into_iter().filter(|k| !seen.contains(k)));
            if !moved.is_empty() {
                any_changed = true;
                self.sync_index_for_keys(&st, &moved);
                self.bump_state();
            }
            // Clients may already be watching while the first (otherwise quiet) build runs.
            if publish || !cwd_changed.is_empty() {
                out.extend(
                    moved
                        .iter()
                        .filter(|k| publish || cwd_changed.contains(k.as_str()))
                        .filter_map(|k| st.sessions.get(k))
                        .map(|e| Pending::Session((*e.session).clone())),
                );
            }
        }
        if any_changed {
            self.mark_dirty();
        }
        self.publish(out);
    }

    /// Persist ledgers next to the index cache (no-op without a cache path).
    /// Holds `usage.read()` only long enough to clone `Arc<SourceLedger>` pointers, so
    /// 50+ MB JSON serialization and disk writes never block concurrent queries or writers.
    pub fn save_usage_cache(&self) -> Result<()> {
        let Some(path) = self.usage_cache_path() else { return Ok(()) };
        let snapshot = self.usage.read().unwrap().source_snapshot();
        store::save_snapshot(&path, &self.usage_tag(), &snapshot)?;
        self.usage.write().unwrap().dirty = false;
        Ok(())
    }

    /// Blocking complete pass for one-shot callers (CLI without a daemon): restore, read
    /// every remaining source, follow the rest, persist.
    pub fn index_usage(&self) -> UsageProgress {
        if !self.opts.usage {
            return self.usage_progress();
        }
        let queue = self.usage_restore();
        self.run_builds(queue, None);
        let ready: Vec<PathBuf> = self.usage.read().unwrap().sources().map(|(p, _)| p.clone()).collect();
        let mut again = Vec::new();
        for p in ready {
            if let Follow::Rebuild = self.follow_source(&p)
                && self.requeue(&p)
            {
                again.push(p);
            }
        }
        self.run_builds(again, None);
        let _ = self.save_usage_cache();
        self.usage_progress()
    }

    // ---------------------------------------------------------------- loop

    /// Runs inside [`Engine::run`]: ledger builds and follow-ups, price refresh and sync.
    pub(super) async fn usage_loop(self: Arc<Self>) {
        // Initialize interval before any `.await` so cancelling/shutting down during `usage_restore`
        // never tries to create a new timer against a shutting-down Tokio runtime.
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let (tx, mut rx) = mpsc::unbounded_channel::<UsageMsg>();
        let (built_tx, mut built_rx) = mpsc::unbounded_channel::<PathBuf>();
        let mut pending: Vec<PathBuf> = Vec::new();
        if self.opts.usage {
            *self.usage_tx.lock().unwrap() = Some(tx);
            let me = self.clone();
            let queue = tokio::task::spawn_blocking(move || me.usage_restore()).await.unwrap_or_default();
            pending.extend(
                self.usage.read().unwrap().sources().filter(|(_, s)| s.phase == Phase::Ready).map(|(p, _)| p.clone()),
            );
            self.spawn_builds(queue, built_tx.clone());
        } else {
            drop(tx);
        }
        let mut generation = self.pricing.generation();
        let mut next_sync = self.opts.price_sync.map(|s| Instant::now() + s.delay);
        let syncing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut saved = Instant::now();
        let mut was_ready = self.usage_progress().ready;
        // Progress only moves through this loop's own messages; counting it costs a pass over
        // every source, so it is not recounted on quiet ticks.
        let mut moved = false;
        loop {
            if !pending.is_empty() {
                moved = true;
                let mut seen = HashSet::new();
                let batch: Vec<PathBuf> = pending.drain(..).filter(|p| seen.insert(p.clone())).collect();
                let me = self.clone();
                let rebuild = tokio::task::spawn_blocking(move || {
                    batch
                        .into_iter()
                        .filter(|p| matches!(me.follow_source(p), Follow::Rebuild) && me.requeue(p))
                        .collect()
                })
                .await
                .unwrap_or_default();
                self.spawn_builds(rebuild, built_tx.clone());
            }
            tokio::select! {
                m = rx.recv(), if self.opts.usage => match m {
                    Some(UsageMsg::Changed(p)) => pending.push(p),
                    Some(UsageMsg::Removed(p)) => {
                        self.usage_drop(&p);
                        moved = true;
                    }
                    None => {}
                },
                Some(p) = built_rx.recv() => pending.push(p),
                _ = tick.tick() => {
                    let me = self.clone();
                    let _ = tokio::task::spawn_blocking(move || me.pricing.refresh()).await;
                    let g = self.pricing.generation();
                    if g != generation {
                        generation = g;
                        let me = self.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            let keys = me.reprice(None);
                            me.refresh_sessions(&keys, false);
                        })
                        .await;
                    }
                    if let (Some(at), Some(every)) = (next_sync, self.opts.price_sync.map(|s| s.every))
                        && Instant::now() >= at
                        && !syncing.swap(true, Ordering::AcqRel)
                    {
                        next_sync = Some(Instant::now() + every);
                        let (me, flag) = (self.clone(), syncing.clone());
                        tokio::task::spawn_blocking(move || {
                            let r = me.pricing.sync_now(&sync::Sources::from_env());
                            if let Some(err) = r.error {
                                tracing::warn!("price sync: {err}");
                            }
                            flag.store(false, Ordering::Release);
                        });
                    }
                    let ready = if std::mem::take(&mut moved) { self.usage_progress().ready } else { was_ready };
                    let dirty = self.usage.read().unwrap().dirty;
                    if dirty && ((ready && !was_ready) || saved.elapsed() >= SAVE_EVERY) {
                        saved = Instant::now();
                        let me = self.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = me.save_usage_cache();
                            crate::util::trim_heap();
                        })
                        .await;
                    }
                    was_ready = ready;
                }
            }
        }
    }
}

//! Generic driver for "one file = one session" transcript formats.
//!
//! A harness only implements [`LineDecoder`] (record → normalized records); this module
//! provides discovery, head+tail summary scans, byte-offset following, partial-line
//! safety, rewrite detection and backward paging for history.

use crate::adapter::{
    Adapter, Batch, Cursor, HarnessInfo, HistoryQuery, LiveSession, MetaPatch, ReadOutput, Record, walk,
};
use crate::util::file_mtime_ms;
use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use uniflo_schema::{Body, Event, session_key};

/// Summary scan reads this much from the start (grown until one full line fits).
pub const HEAD_BYTES: u64 = 256 * 1024;
/// …and this much from the end (grown until one full line fits).
pub const TAIL_BYTES: u64 = 256 * 1024;
/// Appends larger than this since the cursor are summarized instead of replayed.
pub const CATCHUP_MAX: u64 = 16 * 1024 * 1024;
const MAX_WINDOW: u64 = 64 * 1024 * 1024;
const REV_CHUNK: u64 = 128 * 1024;
/// Window of one [`Adapter::read_all`] step.
const SCAN_CHUNK: u64 = 4 * 1024 * 1024;
/// Maximum distinct active sources retained in [`JsonlAdapter`]'s first-seen `pos` cache.
const MAX_POS_SOURCES: usize = 256;
/// Maximum distinct event IDs retained per source for rewrite `pos` preservation.
const MAX_POS_IDS_PER_SOURCE: usize = 4096;
/// Number of parsed JSONL lines grouped before calling [`LineDecoder::prepare_batch`] in
/// [`JsonlAdapter::read`] and [`JsonlAdapter::read_all`]. Keeps heap usage flat on multi-GB
/// transcripts while amortizing sidecar DB lookups to one connection per batch.
const DECODE_PREFETCH_BATCH_LINES: usize = 256;

/// Native identity of the session a file holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceId {
    pub id: String,
    pub parent: Option<String>,
}

pub trait LineDecoder: Send + Sync + 'static {
    /// Per-source decoding state carried across lines (e.g. pending tool calls).
    type State: Default + Serialize + DeserializeOwned + Send;

    fn info(&self) -> HarnessInfo;
    fn roots(&self) -> Vec<PathBuf>;
    fn is_source(&self, path: &Path) -> bool;
    fn identify(&self, path: &Path) -> Option<SourceId>;

    /// The tool call of the parent session that started the session in `path`, when the
    /// harness records it beside the transcript (read-only).
    fn parent_call(&self, _path: &Path) -> Option<String> {
        None
    }

    fn decode(&self, record: &Value, cx: &mut Cx<'_, Self::State>);

    /// Optional exact earliest page: include all events at the final position,
    /// keeping first positions and the last content for each ID through EOF.
    /// None uses the general full-scan implementation.
    fn read_oldest(&self, _src: &Path, _session_id: &str, _limit: usize) -> Result<Option<Vec<Event>>> {
        Ok(None)
    }

    /// Opt in only when every line decodes independently in file order,
    /// without prepare_batch, finish, custom positions, or page boundaries.
    /// History can then consume the reverse scan directly, without a second decode.
    fn independent_lines(&self) -> bool {
        false
    }

    /// Optional zero-I/O event-count estimate for backward history paging.
    /// Return `Some(n)` to skip per-line probe decodes during backward scans; return `Some(0)`
    /// only for records that emit zero events even after [`LineDecoder::finish`]. Decoders that
    /// buffer fragments across records leave the default `None`.
    fn estimate_events(&self, _record: &Value) -> Option<usize> {
        None
    }

    /// Optional batch pre-fetch hook invoked before decoding a contiguous slice of parsed records
    /// (`read`, `read_all`, `history`, `history_page`). Harnesses backed by sidecar databases can
    /// bulk-fetch needed rows in a single connection.
    fn prepare_batch(&self, _src: &Path, _records: &[&Value]) {}

    /// Deprecated temporary compatibility hook; ignored by `JsonlAdapter` and scheduled for
    /// removal once downstream adapters drop their overrides.
    fn history_text_budget(&self) -> Option<usize> {
        None
    }

    /// End of a contiguous run of records (one read window): emit what is still open, e.g. a
    /// message streamed as fragments. `more`: the window is a history page ending where a
    /// newer page begins, so nothing open continues past it and it is complete; otherwise
    /// emit it as `partial`, and its completed version reuses the id.
    fn finish(&self, _cx: &mut Cx<'_, Self::State>, _more: bool) {}

    /// Whether a history page may begin at `record`, `prev` being the record before it:
    /// decoding from there with fresh state must give the events a whole-file decode gives.
    /// Decoders whose events span records (merged fragments, turn numbering) say `false`
    /// inside such a span; pages then reach back to the previous boundary.
    fn page_start(&self, _prev: &Value, _record: &Value) -> bool {
        true
    }

    /// State carried from the head window into the tail window when a summary scan skips the
    /// middle of a large file. Keep only session-wide context such as the current model; never
    /// carry open message fragments or tool-call queues across a skipped gap.
    fn carry_across_gap(_head: &Self::State) -> Self::State {
        Self::State::default()
    }

    /// The file is one JSON document rewritten in place instead of appended lines.
    fn whole_file(&self, _path: &Path) -> bool {
        false
    }
    fn max_depth(&self) -> usize {
        8
    }
    /// Optional targeted source discovery overriding the generic recursive directory walk.
    /// Harnesses with deterministic source paths (e.g. `brain/<id>/.system_generated/logs/transcript.jsonl`)
    /// can return `Some(paths)` to avoid recursively descending into massive unrelated sibling trees.
    fn discover(&self) -> Option<Vec<PathBuf>> {
        None
    }
    fn live(&self) -> Option<Vec<LiveSession>> {
        None
    }
    fn live_roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    /// See [`Adapter::cleanup_targets`]; `None` (default) = cleanup unsupported.
    fn cleanup_targets(&self, _src: &Path) -> Option<Vec<PathBuf>> {
        None
    }
}

/// Decode context handed to [`LineDecoder::decode`] for one record.
pub struct Cx<'a, S> {
    /// Session key (`harness:id`).
    pub key: &'a str,
    /// Source file being decoded.
    pub src: &'a Path,
    /// Byte offset of the record (or ordinal for whole-file sources).
    pub pos: u64,
    pub state: &'a mut S,
    sink: &'a mut Sink,
    n: u32,
}

impl<S> Cx<'_, S> {
    /// Emit an event with a decoder-chosen stable id.
    pub fn emit(&mut self, id: impl Into<String>, ts: i64, body: Body) -> &mut Event {
        self.sink.records.push(Record::Event(Event {
            id: id.into(),
            session: self.key.to_owned(),
            ts,
            pos: Some(self.pos),
            partial: false,
            truncated: false,
            body,
        }));
        match self.sink.records.last_mut() {
            Some(Record::Event(e)) => e,
            _ => unreachable!(),
        }
    }

    /// Emit an event whose id is derived from its byte position (stable for append-only files).
    pub fn emit_at(&mut self, ts: i64, body: Body) -> &mut Event {
        let id = format!("o{}.{}", self.pos, self.n);
        self.n += 1;
        self.emit(id, ts, body)
    }

    pub fn meta(&mut self) -> &mut MetaPatch {
        &mut self.sink.meta
    }

    /// Emit a metadata patch at the current point in the record stream (useful for whole-file
    /// decoders where multiple model switches occur inside one [`LineDecoder::decode`] call).
    pub fn emit_meta(&mut self, patch: MetaPatch) {
        if !patch.is_empty() {
            self.sink.records.push(Record::Meta(patch));
        }
    }

    pub fn unknown(&mut self, what: impl Into<String>) {
        self.sink.unknown.push(what.into());
    }
}

#[derive(Default)]
struct Sink {
    records: Vec<Record>,
    unknown: Vec<String>,
    meta: MetaPatch,
    bad: u64,
}

impl Sink {
    fn flush_meta(&mut self) {
        if !self.meta.is_empty() {
            self.records.push(Record::Meta(std::mem::take(&mut self.meta)));
        }
    }

    fn into_batch(mut self, id: &str, bytes: u64) -> Batch {
        self.flush_meta();
        Batch {
            items: self.records.into_iter().map(|r| (id.to_owned(), r)).collect(),
            unknown: self.unknown,
            bad_lines: self.bad,
            bytes,
        }
    }
}

/// Where decoded records come from.
#[derive(Clone, Copy)]
struct At<'a> {
    src: &'a Path,
    key: &'a str,
}

/// Bounded per-source first-occurrence byte-offset table matching [`dedupe_events`].
#[derive(Default)]
struct SourcePosMap {
    order: VecDeque<String>,
    pos: HashMap<String, u64>,
    last_use: u64,
}

impl SourcePosMap {
    fn apply_and_record(&mut self, id: &str, pos: u64) -> u64 {
        if let Some(first) = self.pos.get_mut(id) {
            if pos < *first {
                *first = pos;
            }
            return *first;
        }
        if self.order.len() >= MAX_POS_IDS_PER_SOURCE
            && let Some(oldest) = self.order.pop_front()
        {
            self.pos.remove(&oldest);
        }
        let owned = id.to_owned();
        self.order.push_back(owned.clone());
        self.pos.insert(owned, pos);
        pos
    }

    fn seed_pair(&mut self, id: String, pos: u64) {
        if let Some(first) = self.pos.get_mut(&id) {
            if pos < *first {
                *first = pos;
            }
            return;
        }
        if self.order.len() >= MAX_POS_IDS_PER_SOURCE
            && let Some(oldest) = self.order.pop_front()
        {
            self.pos.remove(&oldest);
        }
        self.order.push_back(id.clone());
        self.pos.insert(id, pos);
    }
}

/// Bounded LRU cache of per-source first-occurrence positions so live incremental
/// JSONL rewrites emit the exact same `pos` as [`dedupe_events`] without bloating `Cursor`.
#[derive(Default)]
struct PosCache {
    clock: u64,
    sources: HashMap<PathBuf, SourcePosMap>,
}

impl PosCache {
    fn contains(&self, src: &Path) -> bool {
        self.sources.contains_key(src)
    }

    fn evict_if_full(&mut self) {
        while self.sources.len() >= MAX_POS_SOURCES {
            let Some(oldest_key) = self.sources.iter().min_by_key(|(_, v)| v.last_use).map(|(k, _)| k.clone()) else {
                break;
            };
            self.sources.remove(&oldest_key);
        }
    }

    fn entry_mut(&mut self, src: &Path, reset: bool) -> &mut SourcePosMap {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if reset || !self.sources.contains_key(src) {
            if !self.sources.contains_key(src) {
                self.evict_if_full();
            }
            let map = SourcePosMap { last_use: tick, ..Default::default() };
            self.sources.insert(src.to_path_buf(), map);
        }
        let entry = self.sources.get_mut(src).unwrap();
        entry.last_use = tick;
        entry
    }
}

pub struct JsonlAdapter<D: LineDecoder> {
    pub decoder: D,
    first_pos: Mutex<PosCache>,
}

impl<D: LineDecoder> JsonlAdapter<D> {
    pub fn new(decoder: D) -> Self {
        Self { decoder, first_pos: Mutex::new(PosCache::default()) }
    }

    /// Populate first-seen event offsets from the recent tail ending at `end_offset`
    /// when a warm-restarted or LRU-evicted source is followed incrementally.
    fn seed_prefix_positions(&self, src: &Path, end_offset: u64, key: &str) -> Vec<(String, u64)> {
        let Ok(mut f) = File::open(src) else { return Vec::new() };
        let Ok((tail_base, tail)) = read_window_back(&mut f, 0, end_offset, TAIL_BYTES) else {
            return Vec::new();
        };
        let mut scratch = Sink::default();
        let mut state = D::State::default();
        self.decode_lines(&tail, tail_base, At { src, key }, &mut state, &mut scratch, true);
        let mut out = Vec::new();
        for r in scratch.records {
            if let Record::Event(e) = r
                && let Some(pos) = e.pos
            {
                out.push((e.id, pos));
            }
        }
        out
    }

    /// What opens the batch of a sub-session: its parent and the call that started it.
    fn parent_meta(&self, src: &Path, sid: &SourceId) -> Option<MetaPatch> {
        let parent = sid.parent.clone()?;
        Some(MetaPatch { parent: Some(parent), parent_call: self.decoder.parent_call(src), ..Default::default() })
    }

    fn prepend_parent(&self, batch: &mut Batch, src: &Path, sid: &SourceId) {
        if let Some(meta) = self.parent_meta(src, sid) {
            batch.items.insert(0, (sid.id.clone(), Record::Meta(meta)));
        }
    }

    fn decode_value(&self, v: &Value, at: At<'_>, pos: u64, state: &mut D::State, sink: &mut Sink) {
        let mut cx = Cx { key: at.key, src: at.src, pos, state, sink, n: 0 };
        self.decoder.decode(v, &mut cx);
        sink.flush_meta();
    }

    fn flush_decoded_batch(&self, batch: &mut Vec<(u64, Value)>, at: At<'_>, state: &mut D::State, sink: &mut Sink) {
        if batch.is_empty() {
            return;
        }
        let refs: Vec<&Value> = batch.iter().map(|(_, v)| v).collect();
        self.decoder.prepare_batch(at.src, &refs);
        for (pos, v) in batch.drain(..) {
            self.decode_value(&v, at, pos, state, sink);
        }
    }

    /// Decode every complete line in `buf` (which starts at file offset `base`).
    /// Returns bytes consumed; an unterminated tail is consumed only if it is a full JSON value.
    fn decode_lines(&self, buf: &[u8], base: u64, at: At<'_>, state: &mut D::State, sink: &mut Sink, eof: bool) -> u64 {
        self.decode_stream(buf, base, at, state, sink, eof, |_| {})
    }

    // Deliver complete batches without changing decoder finish/fragment boundaries.
    #[allow(clippy::too_many_arguments)]
    fn decode_stream(
        &self,
        buf: &[u8],
        base: u64,
        at: At<'_>,
        state: &mut D::State,
        sink: &mut Sink,
        eof: bool,
        mut drain: impl FnMut(&mut Sink),
    ) -> u64 {
        let mut start = 0usize;
        let mut batch: Vec<(u64, Value)> = Vec::new();
        for nl in memchr::memchr_iter(b'\n', buf) {
            let line = trim_line(&buf[start..nl]);
            if !line.is_empty() {
                match serde_json::from_slice::<Value>(line) {
                    Ok(v) => {
                        batch.push((base + start as u64, v));
                        if batch.len() >= DECODE_PREFETCH_BATCH_LINES {
                            self.flush_decoded_batch(&mut batch, at, state, sink);
                            drain(sink);
                        }
                    }
                    Err(_) => sink.bad += 1,
                }
            }
            start = nl + 1;
        }
        if eof && start < buf.len() {
            let rest = trim_line(&buf[start..]);
            if rest.first() == Some(&b'{')
                && let Ok(v) = serde_json::from_slice::<Value>(rest)
            {
                batch.push((base + start as u64, v));
                start = buf.len();
            }
        }
        self.flush_decoded_batch(&mut batch, at, state, sink);
        if start > 0 {
            self.finish(at, base + start as u64, state, sink, false);
        }
        drain(sink);
        start as u64
    }

    fn finish(&self, at: At<'_>, pos: u64, state: &mut D::State, sink: &mut Sink, more: bool) {
        let mut cx = Cx { key: at.key, src: at.src, pos, state, sink, n: 0 };
        self.decoder.finish(&mut cx, more);
        sink.flush_meta();
    }

    /// Returns (bytes consumed up to, decoder state, bytes actually read).
    fn summary(&self, src: &Path, size: u64, key: &str, sink: &mut Sink) -> Result<(u64, D::State, u64)> {
        let mut f = File::open(src)?;
        let head = read_window_fwd(&mut f, 0, size, HEAD_BYTES)?;
        let mut state = D::State::default();
        let head_end = self.decode_lines(&head, 0, At { src, key }, &mut state, sink, head.len() as u64 == size);
        if head.len() as u64 >= size {
            return Ok((head_end, state, head.len() as u64));
        }
        let (tail_base, tail) = read_window_back(&mut f, head_end, size, TAIL_BYTES)?;
        let mut tstate = D::carry_across_gap(&state);
        let used = self.decode_lines(&tail, tail_base, At { src, key }, &mut tstate, sink, true);
        Ok((tail_base + used, tstate, (head.len() + tail.len()) as u64))
    }

    fn read_whole(
        &self,
        src: &Path,
        cursor: Option<&Cursor>,
        key: &str,
        id: &str,
        size: u64,
        mtime: i64,
    ) -> Result<ReadOutput> {
        let bytes = std::fs::read(src)?;
        let mut sink = Sink::default();
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) => {
                self.decoder.prepare_batch(src, &[&v]);
                let mut state = D::State::default();
                self.decode_value(&v, At { src, key }, 0, &mut state, &mut sink);
            }
            Err(_) => sink.bad += 1,
        }
        number_positions(&mut sink.records);
        let mut seen: HashMap<String, u64> = cursor
            .and_then(|c| serde_json::from_value(c.state.get("h").cloned().unwrap_or_default()).ok())
            .unwrap_or_default();
        let follow = cursor.is_some();
        if follow {
            // Only changed or new events are news; metadata is cheap to re-apply.
            sink.records.retain(|r| match r {
                Record::Event(e) => {
                    let h = hash_event(e);
                    seen.insert(e.id.clone(), h) != Some(h)
                }
                Record::Meta(_) => true,
            });
        } else {
            for r in &sink.records {
                if let Record::Event(e) = r {
                    seen.insert(e.id.clone(), hash_event(e));
                }
            }
        }
        Ok(ReadOutput {
            cursor: Cursor { offset: size, size, mtime_ms: mtime, state: serde_json::json!({ "h": seen }) },
            batch: sink.into_batch(id, bytes.len() as u64),
            summary: !follow,
            reset: false,
        })
    }
    fn read_history(
        &self,
        src: &Path,
        session_id: &str,
        q: &HistoryQuery,
        need_more: bool,
    ) -> Result<(Vec<Event>, Option<u64>)> {
        let key = session_key(self.info().id, session_id);
        let limit = q.limit.max(1);
        if self.decoder.whole_file(src) {
            let out = self.read_whole(src, None, &key, session_id, 0, 0)?;
            let mut evs: Vec<Event> = out
                .batch
                .items
                .into_iter()
                .filter_map(|(_, r)| match r {
                    Record::Event(e) => Some(e),
                    _ => None,
                })
                .filter(|e| q.before.is_none_or(|b| e.pos.unwrap_or(0) < b))
                .collect();
            let skip = evs.len().saturating_sub(limit);
            let page = evs.split_off(skip);
            let next_before = if need_more {
                let first = page.first().and_then(|e| e.pos);
                let more = first.is_some_and(|pos| pos > 0 && evs.iter().any(|e| e.pos.unwrap_or(0) < pos));
                first.filter(|_| more)
            } else {
                None
            };
            return Ok((page, next_before));
        }

        let mut f = File::open(src)?;
        let size = f.metadata()?.len();
        let end = q.before.map_or(size, |b| b.min(size));
        let mut rev = RevLines::new(&mut f, end);
        if self.decoder.independent_lines() {
            let mut sink = Sink::default();
            let mut records = Vec::new();
            let mut more = false;
            while let Some((pos, raw)) = rev.next_slice()? {
                let Ok(value) = serde_json::from_slice(raw) else { continue };
                self.decode_value(&value, At { src, key: &key }, pos, &mut D::State::default(), &mut sink);
                sink.unknown.clear();
                let mut events = sink.records.drain(..).rev().filter(|r| matches!(r, Record::Event(_)));
                if records.len() >= limit {
                    if events.next().is_some() {
                        more = true;
                        break;
                    }
                } else {
                    records.extend(events);
                    if !need_more && records.len() >= limit {
                        break;
                    }
                }
            }
            // Reverse both the scan and each line, preserving same-position order.
            records.reverse();
            let events = dedupe_events(records);
            let cursor = events.first().and_then(|e| e.pos).filter(|_| more);
            return Ok((events, cursor));
        }
        // Newest first. Past `limit`, keep going back until the oldest line can start a page.
        // Parse each JSON line once and reuse the parsed Value for the forward decode pass.
        let mut lines: Vec<(u64, Option<Value>)> = Vec::new();
        let mut estimate = 0usize;
        let mut boundary_line: Option<(u64, Option<Value>)> = None;
        while let Some((pos, raw)) = rev.next_slice()? {
            let trimmed = trim_line(raw);
            let parsed = if trimmed.is_empty() { None } else { serde_json::from_slice::<Value>(trimmed).ok() };
            if estimate >= limit {
                let boundary = match (&parsed, lines.last().and_then(|(_, newer)| newer.as_ref())) {
                    (Some(prev), Some(newer)) => self.decoder.page_start(prev, newer),
                    _ => true,
                };
                if boundary {
                    boundary_line = Some((pos, parsed));
                    break;
                }
            }
            if let Some(v) = &parsed {
                estimate += match self.decoder.estimate_events(v) {
                    Some(n) => n,
                    None => {
                        // Per line with fresh state; fragments still open at its end are not counted.
                        let mut probe = Sink::default();
                        let mut st = D::State::default();
                        self.decode_value(v, At { src, key: &key }, pos, &mut st, &mut probe);
                        probe.records.iter().filter(|r| matches!(r, Record::Event(_))).count()
                    }
                };
            }
            lines.push((pos, parsed));
        }
        lines.reverse();
        let refs: Vec<&Value> = lines.iter().filter_map(|(_, parsed)| parsed.as_ref()).collect();
        if !refs.is_empty() {
            self.decoder.prepare_batch(src, &refs);
        }
        let mut sink = Sink::default();
        let mut state = D::State::default();
        for (pos, parsed) in &lines {
            if let Some(v) = parsed {
                self.decode_value(v, At { src, key: &key }, *pos, &mut state, &mut sink);
            }
        }
        self.finish(At { src, key: &key }, end, &mut state, &mut sink, end < size);
        // A merged message sits at its first fragment though it is emitted when it closes;
        // ordered by position, the first event's `pos` is where the next older page ends.
        let mut evs = dedupe_events(sink.records);
        evs.sort_by_key(|e| e.pos);

        let next_before = if need_more {
            let first = evs.first().and_then(|e| e.pos);
            match (first, boundary_line) {
                (Some(first_pos), Some((b_pos, b_parsed))) if first_pos > 0 => {
                    let line_has_older_event = |p: u64, parsed: Option<&Value>| -> bool {
                        let Some(v) = parsed else { return false };
                        if p >= first_pos {
                            return false;
                        }
                        if let Some(n) = self.decoder.estimate_events(v) {
                            return n > 0;
                        }
                        let mut probe = Sink::default();
                        let mut st = D::State::default();
                        self.decode_value(v, At { src, key: &key }, p, &mut st, &mut probe);
                        // Flush any fragment-buffered record (e.g. Grok/Frag) with `more = true`
                        // to match a standalone older page ending at `first_pos`.
                        self.finish(At { src, key: &key }, first_pos, &mut st, &mut probe, true);
                        probe
                            .records
                            .iter()
                            .any(|r| matches!(r, Record::Event(e) if e.pos.is_none_or(|ep| ep < first_pos)))
                    };
                    let mut more = line_has_older_event(b_pos, b_parsed.as_ref());
                    while !more && let Some((p, raw)) = rev.next_slice()? {
                        let trimmed = trim_line(raw);
                        if trimmed.is_empty() {
                            continue;
                        }
                        let parsed = serde_json::from_slice::<Value>(trimmed).ok();
                        more = line_has_older_event(p, parsed.as_ref());
                    }
                    more.then_some(first_pos)
                }
                _ => None,
            }
        } else {
            None
        };
        Ok((evs, next_before))
    }
}

impl<D: LineDecoder> Adapter for JsonlAdapter<D> {
    fn info(&self) -> HarnessInfo {
        self.decoder.info()
    }

    fn roots(&self) -> Vec<PathBuf> {
        self.decoder.roots().into_iter().filter(|p| p.is_dir()).collect()
    }

    fn source_for(&self, path: &Path) -> Option<PathBuf> {
        self.decoder.is_source(path).then(|| path.to_path_buf())
    }

    fn discover(&self) -> Vec<PathBuf> {
        if let Some(paths) = self.decoder.discover() {
            return paths;
        }
        let mut out = Vec::new();
        for r in self.roots() {
            walk(&r, self.decoder.max_depth(), &|p| self.decoder.is_source(p), &mut out);
        }
        out
    }

    fn read(&self, src: &Path, cursor: Option<&Cursor>) -> Result<ReadOutput> {
        let md = std::fs::metadata(src).with_context(|| format!("stat {}", src.display()))?;
        let (size, mtime) = (md.len(), file_mtime_ms(&md));
        let sid =
            self.decoder.identify(src).ok_or_else(|| anyhow!("not a {} source: {}", self.info().id, src.display()))?;
        let key = session_key(self.info().id, &sid.id);
        if self.decoder.whole_file(src) {
            let mut out = self.read_whole(src, cursor, &key, &sid.id, size, mtime)?;
            self.prepend_parent(&mut out.batch, src, &sid);
            return Ok(out);
        }

        let mut sink = Sink::default();
        let mut out = ReadOutput::default();
        let bytes;
        match cursor {
            Some(c) if size >= c.offset && size - c.offset <= CATCHUP_MAX => {
                let mut state: D::State = serde_json::from_value(c.state.clone()).unwrap_or_default();
                let mut f = File::open(src)?;
                let buf = read_range(&mut f, c.offset, size)?;
                bytes = buf.len() as u64;
                let used = self.decode_lines(&buf, c.offset, At { src, key: &key }, &mut state, &mut sink, true);
                out.cursor = Cursor { offset: c.offset + used, size, mtime_ms: mtime, state: to_state(&state) };
            }
            other => {
                out.reset = matches!(other, Some(c) if size < c.offset);
                out.summary = true;
                let (end, state, read) = self.summary(src, size, &key, &mut sink)?;
                bytes = read;
                out.cursor = Cursor { offset: end, size, mtime_ms: mtime, state: to_state(&state) };
            }
        }
        let reset_pos = out.summary || out.reset || cursor.is_none_or(|c| c.offset == 0);
        let has_events = sink.records.iter().any(|r| matches!(r, Record::Event(_)));
        let seed_pairs = if !reset_pos
            && has_events
            && let Some(c) = cursor
            && !self.first_pos.lock().unwrap_or_else(|e| e.into_inner()).contains(src)
        {
            Some(self.seed_prefix_positions(src, c.offset, &key))
        } else {
            None
        };
        if reset_pos || has_events {
            let mut cache = self.first_pos.lock().unwrap_or_else(|e| e.into_inner());
            let existed = cache.contains(src);
            let map = cache.entry_mut(src, reset_pos);
            if !reset_pos
                && !existed
                && let Some(pairs) = seed_pairs
            {
                for (eid, pos) in pairs {
                    map.seed_pair(eid, pos);
                }
            }
            for r in &mut sink.records {
                if let Record::Event(e) = r
                    && let Some(pos) = e.pos
                {
                    e.pos = Some(map.apply_and_record(&e.id, pos));
                }
            }
        }
        out.batch = sink.into_batch(&sid.id, bytes);
        self.prepend_parent(&mut out.batch, src, &sid);
        Ok(out)
    }

    fn history(&self, src: &Path, session_id: &str, q: &HistoryQuery) -> Result<Vec<Event>> {
        self.read_history(src, session_id, q, false).map(|(evs, _)| evs)
    }

    fn history_page(&self, src: &Path, session_id: &str, q: &HistoryQuery) -> Result<(Vec<Event>, Option<u64>)> {
        self.read_history(src, session_id, q, true)
    }

    fn read_oldest(&self, src: &Path, session_id: &str, limit: usize) -> Result<Option<Vec<Event>>> {
        self.decoder.read_oldest(src, session_id, limit)
    }

    fn read_all(&self, src: &Path, _sessions: &[String], sink: &mut dyn FnMut(&str, Record)) -> Result<Cursor> {
        let md = std::fs::metadata(src).with_context(|| format!("stat {}", src.display()))?;
        let (size, mtime) = (md.len(), file_mtime_ms(&md));
        let sid =
            self.decoder.identify(src).ok_or_else(|| anyhow!("not a {} source: {}", self.info().id, src.display()))?;
        let key = session_key(self.info().id, &sid.id);
        if self.decoder.whole_file(src) {
            let mut out = self.read_whole(src, None, &key, &sid.id, size, mtime)?;
            self.prepend_parent(&mut out.batch, src, &sid);
            for (id, r) in out.batch.items {
                sink(&id, r);
            }
            return Ok(out.cursor);
        }
        if let Some(meta) = self.parent_meta(src, &sid) {
            sink(&sid.id, Record::Meta(meta));
        }
        // Bounded windows keep memory flat on multi-GB transcripts; a window grows only when a
        // single line does not fit.
        let mut f = File::open(src)?;
        let mut state = D::State::default();
        let (mut offset, mut want) = (0u64, SCAN_CHUNK);
        while offset < size {
            let end = (offset + want).min(size);
            let buf = read_range(&mut f, offset, end)?;
            let eof = end >= size;
            let mut part = Sink::default();
            let used = self.decode_stream(&buf, offset, At { src, key: &key }, &mut state, &mut part, eof, |batch| {
                for r in batch.records.drain(..) {
                    sink(&sid.id, r);
                }
                // read_all returns only records and a cursor, never diagnostics.
                batch.unknown.clear();
            });
            if used == 0 {
                if eof {
                    break;
                }
                want = want.saturating_mul(2);
                continue;
            }
            offset += used;
            want = SCAN_CHUNK;
            if eof {
                break;
            }
        }
        Ok(Cursor { offset, size, mtime_ms: mtime, state: to_state(&state) })
    }

    fn live(&self) -> Option<Vec<LiveSession>> {
        self.decoder.live()
    }

    fn live_roots(&self) -> Vec<PathBuf> {
        self.decoder.live_roots().into_iter().filter(|p| p.is_dir()).collect()
    }

    fn cleanup_targets(&self, src: &Path, _id: &str) -> Option<Vec<PathBuf>> {
        self.decoder.cleanup_targets(src)
    }
}

fn to_state<S: Serialize>(s: &S) -> Value {
    serde_json::to_value(s).unwrap_or(Value::Null)
}

#[cfg(test)]
fn truncate_history_fields(v: &mut Value, budget: usize) {
    match v {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if matches!(key.as_str(), "content" | "thinking" | "error") {
                    if let Value::String(text) = value
                        && text.len() > budget
                    {
                        let mut end = budget;
                        while end > 0 && !text.is_char_boundary(end) {
                            end -= 1;
                        }
                        text.truncate(end);
                    }
                } else {
                    truncate_history_fields(value, budget);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| truncate_history_fields(item, budget)),
        _ => {}
    }
}

fn number_positions(records: &mut [Record]) {
    let mut i = 0;
    for r in records {
        if let Record::Event(e) = r {
            i += 1;
            e.pos = Some(i);
        }
    }
}

fn hash_event(e: &Event) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(e).unwrap_or_default().hash(&mut h);
    h.finish()
}

/// Records and unknown discriminators produced by [`decode_record`].
#[derive(Debug, Default)]
pub struct Decoded {
    pub records: Vec<Record>,
    pub unknown: Vec<String>,
}

/// Feed one record that does not come from a JSONL file (e.g. a database row holding the
/// same entry format) through `decoder`; `pos` is the caller's ordinal for it.
pub fn decode_record<D: LineDecoder>(
    decoder: &D,
    key: &str,
    src: &Path,
    pos: u64,
    v: &Value,
    state: &mut D::State,
) -> Decoded {
    let mut sink = Sink::default();
    let mut cx = Cx { key, src, pos, state, sink: &mut sink, n: 0 };
    decoder.decode(v, &mut cx);
    sink.flush_meta();
    Decoded { records: sink.records, unknown: sink.unknown }
}

/// Keep one event per id: first position, latest content (in-place streaming updates).
pub fn dedupe_events(records: Vec<Record>) -> Vec<Event> {
    let mut out: Vec<Event> = Vec::new();
    let mut idx: HashMap<String, usize> = HashMap::new();
    for r in records {
        let Record::Event(e) = r else { continue };
        match idx.get(&e.id) {
            Some(&i) => {
                let pos = out[i].pos;
                out[i] = e;
                out[i].pos = pos;
            }
            None => {
                idx.insert(e.id.clone(), out.len());
                out.push(e);
            }
        }
    }
    out
}

fn trim_line(mut l: &[u8]) -> &[u8] {
    while let [rest @ .., b'\r' | b' ' | b'\t'] = l {
        l = rest;
    }
    l
}

fn read_range(f: &mut File, start: u64, end: u64) -> Result<Vec<u8>> {
    let len = end.saturating_sub(start) as usize;
    let mut buf = vec![0u8; len];
    let got = read_at(f, start, &mut buf)?;
    buf.truncate(got);
    Ok(buf)
}

fn read_at(f: &mut File, start: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    f.seek(SeekFrom::Start(start))?;
    let mut got = 0;
    while got < buf.len() {
        let n = f.read(&mut buf[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    Ok(got)
}

/// Read from `start`, growing the window until it holds at least one newline (or EOF / cap).
fn read_window_fwd(f: &mut File, start: u64, size: u64, initial: u64) -> Result<Vec<u8>> {
    let mut want = initial;
    loop {
        let end = (start + want).min(size);
        let buf = read_range(f, start, end)?;
        if end >= size || memchr::memchr(b'\n', &buf).is_some() || want >= MAX_WINDOW {
            return Ok(buf);
        }
        want *= 2;
    }
}

/// Read the last `initial` bytes (never before `floor`), aligned to a line start.
/// Grows the window when a single line is longer than it.
fn read_window_back(f: &mut File, floor: u64, size: u64, initial: u64) -> Result<(u64, Vec<u8>)> {
    let mut want = initial;
    loop {
        let start = size.saturating_sub(want).max(floor);
        if start == floor {
            return Ok((start, read_range(f, start, size)?));
        }
        // Include one byte before `start` to know whether `start` is already a line start.
        let buf = read_range(f, start - 1, size)?;
        if let Some(i) = memchr::memchr(b'\n', &buf) {
            let base = start - 1 + i as u64 + 1;
            let skip = i + 1;
            if skip < buf.len() || base == size {
                return Ok((base, buf[skip..].to_vec()));
            }
        }
        if want >= MAX_WINDOW {
            // One gigantic trailing line: give up on it, resume from the end.
            return Ok((size, Vec::new()));
        }
        want *= 2;
    }
}

/// Iterates lines backwards from `end` (exclusive), yielding `(line_start_offset, bytes)`.
pub struct RevLines<'f> {
    f: &'f mut File,
    buf: Vec<u8>,
    buf_start: u64,
    remaining: usize,
}

impl<'f> RevLines<'f> {
    pub fn new(f: &'f mut File, end: u64) -> Self {
        Self { f, buf: Vec::new(), buf_start: end, remaining: 0 }
    }

    pub fn next_line(&mut self) -> std::io::Result<Option<(u64, Vec<u8>)>> {
        Ok(self.next_slice()?.map(|(pos, raw)| (pos, raw.to_vec())))
    }

    // The caller consumes the line before advancing, so a page need not allocate
    // and copy every raw line. Defer truncation until the previous borrow ends.
    fn next_slice(&mut self) -> std::io::Result<Option<(u64, &[u8])>> {
        self.buf.truncate(self.remaining);
        loop {
            let body = match self.buf.last() {
                Some(b'\n') => self.buf.len() - 1,
                _ => self.buf.len(),
            };
            if let Some(i) = memchr::memrchr(b'\n', &self.buf[..body]) {
                let pos = self.buf_start + i as u64 + 1;
                self.remaining = i + 1;
                return Ok(Some((pos, &self.buf[i + 1..body])));
            }
            if self.buf_start == 0 {
                if body == 0 {
                    return Ok(None);
                }
                self.remaining = 0;
                return Ok(Some((0, &self.buf[..body])));
            }
            let chunk = REV_CHUNK.max(self.buf.len() as u64);
            let new_start = self.buf_start.saturating_sub(chunk);
            // Reuse the previous window. Move only the incomplete first line;
            // never allocate another full window just to prepend a block.
            let prefix = (self.buf_start - new_start) as usize;
            let tail = self.buf.len();
            self.buf.resize(prefix + tail, 0);
            self.buf.copy_within(..tail, prefix);
            let got = read_at(self.f, new_start, &mut self.buf[..prefix])?;
            if got < prefix {
                // A concurrent truncate is a short read, not a run of NULs.
                self.buf.copy_within(prefix.., got);
                self.buf.truncate(got + tail);
            }
            self.buf_start = new_start;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::io::Write;
    use uniflo_schema::Status;

    #[test]
    fn history_text_budget_truncates_utf8_on_a_character_boundary() {
        let mut value = serde_json::json!({"content": "中文🙂尾"});
        truncate_history_fields(&mut value, 5);
        let text = value["content"].as_str().unwrap();
        assert!(text.is_char_boundary(text.len()));
        assert!(text.len() <= 5);
    }

    /// Minimal decoder: `{"t":"u"|"a"|"end"|"meta", "id", "x", "ts"}`; state counts lines.
    struct Toy {
        root: PathBuf,
    }

    #[derive(Default, Serialize, Deserialize)]
    struct Count(u64);

    impl LineDecoder for Toy {
        type State = Count;
        fn info(&self) -> HarnessInfo {
            HarnessInfo { id: "toy", name: "Toy" }
        }
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.root.clone()]
        }
        fn is_source(&self, p: &Path) -> bool {
            p.extension().is_some_and(|e| e == "jsonl" || e == "json")
        }
        fn identify(&self, p: &Path) -> Option<SourceId> {
            let stem = p.file_stem()?.to_str()?.to_owned();
            let parent = p.parent()?.file_name()?.to_str().filter(|s| s.starts_with("p-")).map(|s| s[2..].to_owned());
            Some(SourceId { id: stem, parent })
        }
        fn whole_file(&self, p: &Path) -> bool {
            p.extension().is_some_and(|e| e == "json")
        }
        fn decode(&self, v: &Value, cx: &mut Cx<'_, Count>) {
            if let Some(msgs) = v.get("messages").and_then(Value::as_array) {
                for m in msgs {
                    self.decode(m, cx);
                }
                return;
            }
            cx.state.0 += 1;
            let ts = v.get("ts").and_then(Value::as_i64).unwrap_or(0);
            let x = v.get("x").and_then(Value::as_str).unwrap_or("").to_owned();
            let id = v.get("id").and_then(Value::as_str).map(str::to_owned);
            let body = match v.get("t").and_then(Value::as_str) {
                Some("u") => Body::UserMessage { text: x, synthetic: false },
                Some("a") => Body::AssistantMessage { text: x, model: None },
                Some("end") => Body::TurnEnd { reason: None },
                Some("meta") => {
                    cx.meta().cwd = Some(x);
                    return;
                }
                other => {
                    cx.unknown(format!("t={other:?}"));
                    return;
                }
            };
            match id {
                Some(id) => cx.emit(id, ts, body),
                None => cx.emit_at(ts, body),
            };
        }
    }

    fn line(t: &str, x: &str, ts: i64) -> String {
        format!("{{\"t\":\"{t}\",\"x\":\"{x}\",\"ts\":{ts}}}\n")
    }

    fn events(out: &ReadOutput) -> Vec<&Event> {
        out.batch
            .items
            .iter()
            .filter_map(|(_, r)| match r {
                Record::Event(e) => Some(e),
                _ => None,
            })
            .collect()
    }

    fn setup() -> (tempfile::TempDir, JsonlAdapter<Toy>, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let a = JsonlAdapter::new(Toy { root: dir.path().to_path_buf() });
        let p = dir.path().join("s1.jsonl");
        (dir, a, p)
    }

    #[test]
    fn follow_handles_partial_lines_and_appends() {
        let (_d, a, p) = setup();
        std::fs::write(&p, format!("{}{}", line("meta", "/w", 1), line("u", "hi", 2))).unwrap();
        let out = a.read(&p, None).unwrap();
        assert!(out.summary);
        assert_eq!(events(&out).len(), 1);
        assert!(out.batch.items.iter().any(|(_, r)| matches!(r, Record::Meta(m) if m.cwd.as_deref() == Some("/w"))));
        let c1 = out.cursor.clone();
        assert_eq!(c1.offset, std::fs::metadata(&p).unwrap().len());
        assert_eq!(c1.state, serde_json::json!(2));

        // A writer flushes half a line: nothing is consumed yet.
        let full = line("a", "yo", 3);
        let (h1, h2) = full.split_at(7);
        std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(h1.as_bytes()).unwrap();
        let out = a.read(&p, Some(&c1)).unwrap();
        assert!(!out.summary && events(&out).is_empty() && out.batch.bad_lines == 0);
        assert_eq!(out.cursor.offset, c1.offset);

        std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(h2.as_bytes()).unwrap();
        let out = a.read(&p, Some(&out.cursor)).unwrap();
        let evs = events(&out);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].pos, Some(c1.offset));
        assert_eq!(evs[0].id, format!("o{}.0", c1.offset));
        assert_eq!(out.cursor.state, serde_json::json!(3), "state carried across reads");
    }

    #[test]
    fn unterminated_complete_object_is_consumed() {
        let (_d, a, p) = setup();
        std::fs::write(&p, "{\"t\":\"u\",\"x\":\"a\",\"ts\":1}").unwrap();
        let out = a.read(&p, None).unwrap();
        assert_eq!(events(&out).len(), 1);
        assert_eq!(out.cursor.offset, std::fs::metadata(&p).unwrap().len());
    }

    #[test]
    fn rewrite_triggers_reset() {
        let (_d, a, p) = setup();
        std::fs::write(&p, line("u", "aaaaaaaaaaaaaaaaaaaa", 1)).unwrap();
        let c = a.read(&p, None).unwrap().cursor;
        std::fs::write(&p, line("u", "b", 2)).unwrap();
        let out = a.read(&p, Some(&c)).unwrap();
        assert!(out.reset && out.summary);
        assert_eq!(events(&out).len(), 1);
    }

    #[test]
    fn summary_reads_head_and_tail_of_big_files() {
        let (_d, a, p) = setup();
        let mut f = File::create(&p).unwrap();
        f.write_all(line("u", "first", 1).as_bytes()).unwrap();
        let pad = "x".repeat(1000);
        for i in 0..2000 {
            f.write_all(line("a", &pad, 10 + i).as_bytes()).unwrap();
        }
        f.write_all(line("end", "", 99_999).as_bytes()).unwrap();
        drop(f);
        let out = a.read(&p, None).unwrap();
        let evs = events(&out);
        assert!(evs.len() < 1000, "middle skipped: {}", evs.len());
        assert!(matches!(&evs[0].body, Body::UserMessage { text, .. } if text == "first"));
        assert!(matches!(evs.last().unwrap().body, Body::TurnEnd { .. }));
        assert_eq!(out.cursor.offset, std::fs::metadata(&p).unwrap().len());
        assert_eq!(out.batch.bad_lines, 0, "tail window must start on a line boundary");
        let mut t = crate::status::StatusTracker::default();
        for e in evs {
            t.observe(e);
        }
        assert_eq!(t.status, Status::Idle);
    }

    #[test]
    fn summary_survives_lines_longer_than_windows() {
        let (_d, a, p) = setup();
        let huge = "y".repeat((HEAD_BYTES + TAIL_BYTES) as usize);
        std::fs::write(&p, format!("{}{}{}", line("u", &huge, 1), line("a", &huge, 2), line("end", "", 3))).unwrap();
        let out = a.read(&p, None).unwrap();
        let kinds: Vec<_> = events(&out).iter().map(|e| e.body.kind()).collect();
        assert_eq!(kinds.first(), Some(&"user_message"));
        assert_eq!(kinds.last(), Some(&"turn_end"));
        assert_eq!(out.batch.bad_lines, 0);
    }

    #[test]
    fn history_pages_backwards_without_gaps() {
        let (_d, a, p) = setup();
        let mut s = String::new();
        for i in 0..50 {
            s.push_str(&line("u", &format!("m{i}"), i));
        }
        std::fs::write(&p, s).unwrap();
        let mut before = None;
        let mut seen = Vec::new();
        loop {
            let page = a.history(&p, "s1", &HistoryQuery { before, limit: 7 }).unwrap();
            if page.is_empty() {
                break;
            }
            assert!(page.windows(2).all(|w| w[0].pos < w[1].pos), "chronological");
            before = page[0].pos;
            for e in page.into_iter().rev() {
                if let Body::UserMessage { text, .. } = e.body {
                    seen.push(text);
                }
            }
        }
        seen.reverse();
        assert_eq!(seen, (0..50).map(|i| format!("m{i}")).collect::<Vec<_>>());
    }

    #[test]
    fn history_dedupes_upserts_keeping_first_position_latest_content() {
        let (_d, a, p) = setup();
        let s = "{\"t\":\"a\",\"id\":\"m1\",\"x\":\"par\",\"ts\":1}\n{\"t\":\"u\",\"id\":\"m2\",\"x\":\"q\",\"ts\":2}\n{\"t\":\"a\",\"id\":\"m1\",\"x\":\"partial done\",\"ts\":3}\n";
        std::fs::write(&p, s).unwrap();
        let h = a.history(&p, "s1", &HistoryQuery { before: None, limit: 10 }).unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].id, "m1");
        assert!(matches!(&h[0].body, Body::AssistantMessage { text, .. } if text == "partial done"));
        assert_eq!(h[0].pos, Some(0));
    }

    #[test]
    fn whole_file_sources_emit_only_changes_on_follow() {
        let (d, a, _) = setup();
        let p = d.path().join("w.json");
        std::fs::write(&p, r#"{"messages":[{"t":"u","id":"1","x":"a","ts":1}]}"#).unwrap();
        let out = a.read(&p, None).unwrap();
        assert_eq!(events(&out).len(), 1);
        std::fs::write(&p, r#"{"messages":[{"t":"u","id":"1","x":"a","ts":1},{"t":"a","id":"2","x":"b","ts":2}]}"#)
            .unwrap();
        let out2 = a.read(&p, Some(&out.cursor)).unwrap();
        let evs = events(&out2);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].id, "2");
        let h = a.history(&p, "w", &HistoryQuery { before: Some(2), limit: 5 }).unwrap();
        assert_eq!(h.len(), 1);
    }

    #[test]
    fn identity_parent_and_discovery() {
        let (d, a, _) = setup();
        let sub = d.path().join("p-root1");
        std::fs::create_dir_all(&sub).unwrap();
        let child = sub.join("kid.jsonl");
        std::fs::write(&child, line("u", "x", 1)).unwrap();
        std::fs::write(d.path().join("ignore.txt"), "").unwrap();
        let found = a.discover();
        assert_eq!(found, vec![child.clone()]);
        let out = a.read(&child, None).unwrap();
        assert!(
            matches!(&out.batch.items[0], (id, Record::Meta(m)) if id == "kid" && m.parent.as_deref() == Some("root1"))
        );
    }

    #[test]
    fn bad_lines_and_unknown_are_counted() {
        let (_d, a, p) = setup();
        std::fs::write(&p, "not json\n{\"t\":\"zzz\"}\n").unwrap();
        let out = a.read(&p, None).unwrap();
        assert_eq!(out.batch.bad_lines, 1);
        assert_eq!(out.batch.unknown, vec!["t=Some(\"zzz\")".to_string()]);
    }

    #[test]
    fn read_all_streams_every_line_and_resumes() {
        let (_d, a, p) = setup();
        let mut s = line("meta", "/w", 0);
        let long = "z".repeat((SCAN_CHUNK + 10) as usize);
        s.push_str(&line("u", &long, 1));
        for i in 0..2000 {
            s.push_str(&line("a", &"x".repeat(5000), 10 + i));
        }
        std::fs::write(&p, &s).unwrap();
        std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"{\"t\":\"u\",\"x\":\"ha").unwrap();
        let mut n = 0;
        let mut metas = 0;
        let c = a
            .read_all(&p, &[], &mut |id, r| {
                assert_eq!(id, "s1");
                match r {
                    Record::Event(_) => n += 1,
                    Record::Meta(_) => metas += 1,
                }
            })
            .unwrap();
        assert_eq!((n, metas), (2001, 1), "middle of a big file is read, not sampled");
        assert_eq!(c.offset, s.len() as u64, "torn last line left for the next read");
        assert_eq!(c.state, serde_json::json!(2002));
        std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"llo\",\"ts\":9}\n").unwrap();
        let out = a.read(&p, Some(&c)).unwrap();
        assert!(!out.summary);
        assert_eq!(events(&out).len(), 1);
    }

    #[test]
    fn rev_lines_handles_no_trailing_newline_and_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        std::fs::write(&p, "a\r\nbb\n\nccc").unwrap();
        let mut f = File::open(&p).unwrap();
        let mut r = RevLines::new(&mut f, 10);
        let mut got = Vec::new();
        while let Some((pos, l)) = r.next_line().unwrap() {
            got.push((pos, String::from_utf8(l).unwrap()));
        }
        assert_eq!(got, vec![(7, "ccc".into()), (6, "".into()), (3, "bb".into()), (0, "a\r".into())]);
    }

    #[test]
    fn reverse_window_reuses_storage_across_oversized_lines_and_nonzero_cursors() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f");
        let lines = ["首行", &"a".repeat(REV_CHUNK as usize - 1), "", &"文".repeat(REV_CHUNK as usize + 1), "last"];
        let input = lines.join("\n");
        std::fs::write(&p, &input).unwrap();
        let mut file = File::open(&p).unwrap();
        for end in [input.len() + 13, input.len(), input.len() - 4, input.len() - 5] {
            let mut reader = RevLines::new(&mut file, end as u64);
            let mut starts = input[..end.min(input.len())]
                .split_terminator('\n')
                .scan(0, |off, line| {
                    let pos = *off;
                    *off += line.len() + 1;
                    Some((pos as u64, line.as_bytes()))
                })
                .collect::<Vec<_>>();
            while let Some(expected) = starts.pop() {
                assert_eq!(reader.next_slice().unwrap(), Some(expected));
            }
            assert!(reader.next_slice().unwrap().is_none());
        }
    }

    /// Fragments `{"f":"…"}` accumulate in state until `{"t":"end"}`; open text is flushed partial.
    /// The message sits at its first fragment; `{"tick":1}` is an event inside a run. Pages
    /// start only after an end.
    struct Frag;

    impl LineDecoder for Frag {
        type State = Option<(u64, String)>;
        fn info(&self) -> HarnessInfo {
            HarnessInfo { id: "frag", name: "Frag" }
        }
        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn is_source(&self, _: &Path) -> bool {
            true
        }
        fn identify(&self, p: &Path) -> Option<SourceId> {
            Some(SourceId { id: p.file_stem()?.to_str()?.to_owned(), parent: None })
        }
        fn decode(&self, v: &Value, cx: &mut Cx<'_, Self::State>) {
            match v.get("f").and_then(Value::as_str) {
                Some(f) => cx.state.get_or_insert_with(|| (cx.pos, String::new())).1.push_str(f),
                None if v.get("tick").is_some() => {
                    cx.emit_at(0, Body::System { subtype: "tick".into(), text: String::new() });
                }
                None => {
                    if let Some((at, text)) = cx.state.take() {
                        cx.emit(format!("m{at}"), 0, Body::AssistantMessage { text, model: None }).pos = Some(at);
                    }
                    cx.emit_at(0, Body::TurnEnd { reason: None });
                }
            }
        }
        fn finish(&self, cx: &mut Cx<'_, Self::State>, more: bool) {
            if let Some((at, text)) = cx.state.clone() {
                let e = cx.emit(format!("m{at}"), 0, Body::AssistantMessage { text, model: None });
                (e.pos, e.partial) = (Some(at), !more);
            }
        }
        fn page_start(&self, prev: &Value, _record: &Value) -> bool {
            prev.get("t").is_some()
        }
    }

    #[test]
    fn finish_flushes_open_fragments_as_partial_then_completes_same_id() {
        let dir = tempfile::tempdir().unwrap();
        let a = JsonlAdapter::new(Frag);
        let p = dir.path().join("f.jsonl");
        std::fs::write(&p, "{\"f\":\"he\"}\n{\"f\":\"llo \"}\n").unwrap();
        let out = a.read(&p, None).unwrap();
        let evs = events(&out);
        assert_eq!(evs.len(), 1);
        assert!(evs[0].partial);
        assert!(matches!(&evs[0].body, Body::AssistantMessage { text, .. } if text == "hello "));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"{\"f\":\"you\"}\n{\"t\":\"end\"}\n")
            .unwrap();
        let out2 = a.read(&p, Some(&out.cursor)).unwrap();
        let evs2 = events(&out2);
        assert_eq!(evs2.len(), 2);
        assert_eq!(evs2[0].id, evs[0].id, "completed version replaces the partial one");
        assert!(!evs2[0].partial);
        assert!(matches!(&evs2[0].body, Body::AssistantMessage { text, .. } if text == "hello you"));
        let h = a.history(&p, "f", &HistoryQuery { before: None, limit: 10 }).unwrap();
        assert_eq!(h.iter().map(|e| e.body.kind()).collect::<Vec<_>>(), ["assistant_message", "turn_end"]);
    }

    #[test]
    fn history_pages_never_start_inside_a_fragment_run() {
        let dir = tempfile::tempdir().unwrap();
        let a = JsonlAdapter::new(Frag);
        let p = dir.path().join("f.jsonl");
        let mut s = String::new();
        for turn in ["a", "b"] {
            for i in 0..40 {
                s += &format!("{{\"f\":\"{turn}{i} \"}}\n");
                if i % 10 == 9 {
                    s += "{\"tick\":1}\n";
                }
            }
            s += "{\"t\":\"end\"}\n";
        }
        for i in 0..3 {
            s += &format!("{{\"f\":\"c{i} \"}}\n");
        }
        std::fs::write(&p, &s).unwrap();
        let out = a.read(&p, None).unwrap();
        let full: Vec<Event> = events(&out).into_iter().cloned().collect();
        assert_eq!(full.len(), 13);
        // Page backwards with a limit far below the fragment count; every page boundary is an
        // event position, as clients and the full-text indexer use it.
        let mut paged: Vec<Event> = Vec::new();
        let mut before = None;
        for _ in 0..10 {
            let page = a.history(&p, "f", &HistoryQuery { before, limit: 2 }).unwrap();
            let Some(first) = page.first() else { break };
            assert!(before.is_none_or(|b| first.pos.unwrap() < b), "pages move backwards");
            before = first.pos;
            paged.splice(0..0, page);
        }
        let view = |evs: &[Event]| -> std::collections::BTreeMap<String, (bool, String)> {
            evs.iter()
                .map(|e| {
                    let text = match &e.body {
                        Body::AssistantMessage { text, .. } => text.clone(),
                        _ => String::new(),
                    };
                    (e.id.clone(), (e.partial, text))
                })
                .collect()
        };
        assert_eq!(paged.len(), full.len(), "no event twice");
        assert_eq!(view(&paged), view(&full), "same ids, texts and partial flags as one whole read");
        assert!(paged.windows(2).all(|w| w[0].pos <= w[1].pos));
        let (partial, a) = &view(&full)["m0"];
        assert!(!partial && a.starts_with("a0 a1 ") && a.ends_with("a39 "));
    }

    #[test]
    fn decode_record_feeds_values_outside_files() {
        let toy = Toy { root: PathBuf::new() };
        let mut st = Count::default();
        let v: Value = serde_json::from_str(&line("u", "hi", 5)).unwrap();
        let d = decode_record(&toy, "toy:x", Path::new("/db"), 42, &v, &mut st);
        assert!(matches!(&d.records[..], [Record::Event(e)] if e.pos == Some(42) && e.session == "toy:x" && e.ts == 5));
        let bad: Value = serde_json::json!({"t":"zzz"});
        let d2 = decode_record(&toy, "toy:x", Path::new("/db"), 43, &bad, &mut st);
        assert!(d2.records.is_empty());
        assert_eq!(d2.unknown, vec!["t=Some(\"zzz\")".to_string()]);
        assert_eq!(st.0, 2);
    }
}

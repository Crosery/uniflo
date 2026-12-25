#![cfg(feature = "antigravity")]

//! Regression, concurrency, and large-BLOB SQLite performance tests for the Antigravity adapter
//! (Ticket 02: incremental `conversation_summaries.db` + singleflight + covering-index deletes,
//! `conversations/<id>.db` per-DB singleflight + PK point lookup, and removal of 1024B truncation).

use rusqlite::Connection;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};
use uniflo_core::{Adapter, HistoryQuery, MetaPatch, Record};
use uniflo_schema::{Body, Event};

/// Serializes the brief `UNIFLO_HOME` override needed to construct `WithSidecars<Antigravity>`
/// via `uniflo_adapters::antigravity::adapters()`. Once constructed, the adapter stores its
/// resolved root paths internally and runs fully concurrently without touching env vars.
static HOME_ENV_LOCK: Mutex<()> = Mutex::new(());

/// Prevents separate 16-thread / 40MB-DB latency benchmark tests in this binary from competing
/// with each other for CPU/disk under default parallel `cargo test` while each test still runs
/// its full 16–17 thread internal concurrency storm.
static PERF_SUITE_LOCK: Mutex<()> = Mutex::new(());

fn new_antigravity_adapter(home_dir: &Path) -> Arc<dyn Adapter> {
    let _guard = HOME_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = std::env::var_os("UNIFLO_HOME");
    // SAFETY: Serialized by `HOME_ENV_LOCK` for the duration of adapter construction, which
    // only reads `UNIFLO_HOME` once synchronously and restores the prior value immediately.
    unsafe {
        std::env::set_var("UNIFLO_HOME", home_dir);
    }
    let adapter = uniflo_adapters::antigravity::adapters().pop().expect("antigravity adapter");
    // SAFETY: Paired restoration under the same `HOME_ENV_LOCK`.
    unsafe {
        match prev {
            Some(v) => std::env::set_var("UNIFLO_HOME", v),
            None => std::env::remove_var("UNIFLO_HOME"),
        }
    }
    adapter
}

fn cli_base(home_dir: &Path) -> PathBuf {
    home_dir.join(".gemini/antigravity-cli")
}

fn write_transcript(base: &Path, id: &str, content: &str) -> PathBuf {
    let p = base.join("brain").join(id).join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, content).unwrap();
    p
}

fn append_transcript(p: &Path, content: &str) {
    use std::io::Write;
    fs::OpenOptions::new().append(true).open(p).unwrap().write_all(content.as_bytes()).unwrap();
}

fn step_line(step: i64, ty: &str, status: &str, extra: Value) -> String {
    let mut o = json!({
        "step_index": step,
        "source": "MODEL",
        "type": ty,
        "status": status,
        "created_at": "2026-12-25T04:00:00Z"
    });
    o.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    format!("{o}\n")
}

fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

fn pb_varint(field: u64, v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    push_varint(&mut out, field << 3);
    push_varint(&mut out, v);
    out
}

fn pb_bytes(field: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    push_varint(&mut out, (field << 3) | 2);
    push_varint(&mut out, payload.len() as u64);
    out.extend_from_slice(payload);
    out
}

fn encode_step_metadata(
    model_enum: u64,
    input: u64,
    output: u64,
    cache_write: u64,
    cache_read: u64,
    thinking: u64,
    response_out: u64,
) -> Vec<u8> {
    let mut usage = Vec::new();
    for (f, v) in
        [(1, model_enum), (2, input), (3, output), (4, cache_write), (5, cache_read), (9, thinking), (10, response_out)]
    {
        if v != 0 {
            usage.extend_from_slice(&pb_varint(f, v));
        }
    }
    let mut step = Vec::new();
    step.extend_from_slice(&pb_bytes(9, &usage));
    if model_enum != 0 {
        step.extend_from_slice(&pb_varint(11, model_enum));
    }
    step
}

fn merge_meta(items: &[(String, Record)], id: &str) -> MetaPatch {
    let mut merged = MetaPatch::default();
    for (sid, rec) in items {
        if sid != id {
            continue;
        }
        if let Record::Meta(p) = rec {
            if p.parent.is_some() {
                merged.parent.clone_from(&p.parent);
            }
            if let Some((rank, t)) = &p.title
                && merged.title.as_ref().is_none_or(|(r, _)| rank >= r)
            {
                merged.title = Some((*rank, t.clone()));
            }
            if p.cwd.is_some() {
                merged.cwd.clone_from(&p.cwd);
            }
            if p.model.is_some() {
                merged.model.clone_from(&p.model);
            }
        }
    }
    merged
}

fn p95(samples: &mut [Duration]) -> Duration {
    assert!(!samples.is_empty());
    samples.sort();
    let idx = ((samples.len() as f64) * 0.95).ceil() as usize;
    samples[idx.saturating_sub(1).min(samples.len() - 1)]
}

fn create_summaries_schema(conn: &Connection) {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE conversation_summaries (
             conversation_id TEXT PRIMARY KEY,
             title TEXT NOT NULL DEFAULT '',
             preview TEXT NOT NULL DEFAULT '',
             step_count INTEGER NOT NULL DEFAULT 0,
             last_modified_time DATETIME NOT NULL,
             workspace_uris TEXT NOT NULL DEFAULT '',
             status TEXT NOT NULL DEFAULT '',
             source TEXT NOT NULL DEFAULT '',
             project_id TEXT NOT NULL DEFAULT '',
             agent_name TEXT NOT NULL DEFAULT '',
             parent_conversation_id TEXT NOT NULL DEFAULT '',
             raw_summary BLOB
         );
         CREATE INDEX idx_conversation_summaries_recency
             ON conversation_summaries (last_modified_time DESC, conversation_id ASC);",
    )
    .unwrap();
}

fn create_conv_db_schema(conn: &Connection) {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         CREATE TABLE trajectory_metadata_blob (
             id TEXT PRIMARY KEY DEFAULT 'main',
             data BLOB
         );
         CREATE TABLE steps (
             idx INTEGER PRIMARY KEY,
             step_type INTEGER NOT NULL DEFAULT 0,
             status INTEGER NOT NULL DEFAULT 0,
             has_subtrajectory NUMERIC NOT NULL DEFAULT 0,
             metadata BLOB,
             error_details BLOB,
             permissions BLOB,
             task_details BLOB,
             render_info BLOB,
             step_payload BLOB,
             step_format INTEGER NOT NULL DEFAULT 0
         );",
    )
    .unwrap();
}

/// AC-1: Large (30MB+) `conversation_summaries.db` with variable-length RFC3339 timestamps,
/// 16-thread concurrent incremental WAL refreshes (p95 < 20ms), covering-index deletion detection,
/// and clearing title/parent/workspace_uris with `last_conversations.json` fallback.
#[test]
fn ac1_large_summaries_db_concurrent_incremental_refresh_deletes_and_clear_fallback() {
    let _perf_guard = PERF_SUITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    const ROW_COUNT: usize = 1_600;
    const RAW_SUMMARY_BLOB_BYTES: usize = 20 * 1024;
    const READER_THREADS: usize = 16;
    const CONCURRENT_ROUNDS: usize = 20;

    let tmp = tempfile::tempdir().unwrap();
    let base = cli_base(tmp.path());
    fs::create_dir_all(base.join("cache")).unwrap();

    // Populate fallback cwds in `last_conversations.json`.
    let lc_path = base.join("cache/last_conversations.json");
    fs::write(&lc_path, r#"{"/fallback/from-lc":"sess-target","/fallback/deleted-lc":"sess-delete"}"#).unwrap();

    // Build a 32MB+ `conversation_summaries.db` in WAL mode.
    let sdb_path = base.join("conversation_summaries.db");
    let writer = Connection::open(&sdb_path).unwrap();
    create_summaries_schema(&writer);
    let big_blob = vec![0x5Au8; RAW_SUMMARY_BLOB_BYTES];
    {
        let tx = writer.unchecked_transaction().unwrap();
        let mut ins = tx
            .prepare(
                "INSERT INTO conversation_summaries
                 (conversation_id, title, last_modified_time, workspace_uris, agent_name, parent_conversation_id, raw_summary)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .unwrap();
        for i in 0..ROW_COUNT {
            let id = format!("sess-{i:04}");
            let title = format!("Background Session {i}");
            let ts = format!("2026-12-25T03:{:02}:{:02}.123456+00:00", (i / 60) % 60, i % 60);
            let uris = format!(r#"["file:///work/bg-{i}"]"#);
            ins.execute(rusqlite::params![id, title, ts, uris, "worker", "", &big_blob]).unwrap();
        }
        // Target session starts at `.500000+00:00` (greater in ASCII than `+00:00` in the SAME second!).
        ins.execute(rusqlite::params![
            "sess-target",
            "Initial Target Title",
            "2026-12-25T04:00:00.500000+00:00",
            r#"["file:///work/from-db"]"#,
            "scout",
            "parent-root",
            &big_blob,
        ])
        .unwrap();
        ins.execute(rusqlite::params![
            "sess-delete",
            "To Be Deleted",
            "2026-12-25T03:59:59+00:00",
            r#"["file:///work/delete-db"]"#,
            "temp-agent",
            "parent-del",
            &big_blob,
        ])
        .unwrap();
        drop(ins);
        tx.commit().unwrap();
    }
    writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    let db_bytes = fs::metadata(&sdb_path).unwrap().len();
    assert!(db_bytes >= 30 * 1024 * 1024, "fixture conversation_summaries.db must be >= 30MB, got {db_bytes} bytes");

    let line = step_line(0, "USER_INPUT", "DONE", json!({"source": "USER_EXPLICIT", "content": "ping"}));
    let target_src = write_transcript(&base, "sess-target", &line);
    let delete_src = write_transcript(&base, "sess-delete", &line);
    let sibling_src = write_transcript(&base, "sess-0001", &line);

    let adapter = new_antigravity_adapter(tmp.path());

    // Cold load.
    let out0 = adapter.read(&target_src, None).unwrap();
    let meta0 = merge_meta(&out0.batch.items, "sess-target");
    assert_eq!(meta0.title, Some((2, "Initial Target Title".into())));
    assert_eq!(meta0.cwd.as_deref(), Some("/work/from-db"));
    assert_eq!(meta0.parent.as_deref(), Some("parent-root"));

    let sib_out0 = adapter.read(&sibling_src, None).unwrap();

    // 1. Variable-length RFC3339 same-second update: `.500000+00:00` -> `+00:00` (`'+' < '.'` in ASCII).
    writer
        .execute(
            "UPDATE conversation_summaries
             SET title = ?1, last_modified_time = ?2
             WHERE conversation_id = 'sess-target'",
            ["Same-Second No-Frac Title", "2026-12-25T04:00:00+00:00"],
        )
        .unwrap();
    assert!(adapter.changed(&target_src, &out0.cursor), "same-second +00:00 update must be observed");
    assert!(
        !adapter.changed(&sibling_src, &sib_out0.cursor),
        "updating sess-target must not mark unrelated sess-0001 changed"
    );
    let out1 = adapter.read(&target_src, None).unwrap();
    assert_eq!(merge_meta(&out1.batch.items, "sess-target").title, Some((2, "Same-Second No-Frac Title".into())));

    // 2. Same-second update back to fractional `.999999+00:00` + clearing `title` -> falls back to `agent_name`.
    writer
        .execute(
            "UPDATE conversation_summaries
             SET title = '', last_modified_time = '2026-12-25T04:00:00.999999+00:00'
             WHERE conversation_id = 'sess-target'",
            [],
        )
        .unwrap();
    let out2 = adapter.read(&target_src, None).unwrap();
    assert_eq!(
        merge_meta(&out2.batch.items, "sess-target").title,
        Some((1, "scout".into())),
        "clearing title must downgrade to rank-1 agent_name"
    );

    // 3. Clearing `agent_name`, `parent_conversation_id`, and `workspace_uris` -> cwd falls back to last_conversations.json.
    writer
        .execute(
            "UPDATE conversation_summaries
             SET agent_name = '', parent_conversation_id = '', workspace_uris = '',
                 last_modified_time = '2026-12-25T04:00:01+00:00'
             WHERE conversation_id = 'sess-target'",
            [],
        )
        .unwrap();
    let out3 = adapter.read(&target_src, None).unwrap();
    let meta3 = merge_meta(&out3.batch.items, "sess-target");
    assert_eq!(meta3.title, None, "clearing title and agent_name must clear title");
    assert_eq!(meta3.parent, None, "clearing parent_conversation_id must clear parent");
    assert_eq!(
        meta3.cwd.as_deref(),
        Some("/fallback/from-lc"),
        "clearing workspace_uris must fall back to last_conversations.json"
    );

    // 4. Removing `sess-target` from `last_conversations.json` must clear the fallback cwd without stale retention.
    fs::write(&lc_path, r#"{"/fallback/deleted-lc":"sess-delete"}"#).unwrap();
    let out4 = adapter.read(&target_src, None).unwrap();
    assert_eq!(
        merge_meta(&out4.batch.items, "sess-target").cwd,
        None,
        "removing key from last_conversations.json must not retain stale cwd"
    );

    // 5. Covering-index DELETE detection: delete `sess-delete` AND insert `sess-new` in one transaction
    //    (total table count unchanged before upsert, testing `db_rows.len() > db_count` after upsert!).
    let del_before = adapter.read(&delete_src, None).unwrap();
    assert_eq!(merge_meta(&del_before.batch.items, "sess-delete").title, Some((2, "To Be Deleted".into())));
    let new_src = write_transcript(&base, "sess-new", &line);
    {
        let tx = writer.unchecked_transaction().unwrap();
        tx.execute("DELETE FROM conversation_summaries WHERE conversation_id = 'sess-delete'", []).unwrap();
        tx.execute(
            "INSERT INTO conversation_summaries
             (conversation_id, title, last_modified_time, workspace_uris, agent_name, parent_conversation_id, raw_summary)
             VALUES ('sess-new', 'Fresh Inserted', '2026-12-25T04:00:02.123+00:00', '[\"file:///work/new\"]', '', 'parent-new', ?1)",
            [&big_blob],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    assert!(adapter.changed(&delete_src, &del_before.cursor), "deleted row must trigger changed()");
    let del_after = adapter.read(&delete_src, None).unwrap();
    let del_meta = merge_meta(&del_after.batch.items, "sess-delete");
    assert_eq!(del_meta.title, None, "deleted row title must disappear");
    assert_eq!(del_meta.parent, None, "deleted row parent must disappear");
    assert_eq!(
        del_meta.cwd.as_deref(),
        Some("/fallback/deleted-lc"),
        "deleted row cwd must fall back to last_conversations.json"
    );
    let new_after = adapter.read(&new_src, None).unwrap();
    let new_meta = merge_meta(&new_after.batch.items, "sess-new");
    assert_eq!(new_meta.title, Some((2, "Fresh Inserted".into())));
    assert_eq!(new_meta.cwd.as_deref(), Some("/work/new"));
    assert_eq!(new_meta.parent.as_deref(), Some("parent-new"));

    // 6. Pure DELETE (row count strictly shrinks) also detected via covering index, AND
    //    rewinds watermark so a subsequent update at a timestamp below the deleted row is seen.
    writer.execute("DELETE FROM conversation_summaries WHERE conversation_id = 'sess-new'", []).unwrap();
    let new_deleted = adapter.read(&new_src, None).unwrap();
    assert_eq!(merge_meta(&new_deleted.batch.items, "sess-new").title, None);
    writer
        .execute(
            "UPDATE conversation_summaries
             SET title = 'After Delete Rewind', last_modified_time = '2026-12-25T04:00:01.500000+00:00'
             WHERE conversation_id = 'sess-target'",
            [],
        )
        .unwrap();
    assert_eq!(
        merge_meta(&adapter.read(&target_src, None).unwrap().batch.items, "sess-target").title,
        Some((2, "After Delete Rewind".into())),
        "deleting the newest row must rewind watermark so updates below the deleted timestamp are seen"
    );

    // 6b. WAL checkpoint (TRUNCATE) + unrelated table writes must stay incremental (not full scan).
    writer.execute_batch("CREATE TABLE IF NOT EXISTS summarystore_meta (key TEXT PRIMARY KEY, value TEXT);").unwrap();
    writer.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    let mut meta_latencies = Vec::with_capacity(20);
    for tick in 0..20u32 {
        writer
            .execute("INSERT OR REPLACE INTO summarystore_meta (key, value) VALUES ('tick', ?1)", [tick.to_string()])
            .unwrap();
        let t_meta = Instant::now();
        let _ = adapter.read(&target_src, None).unwrap();
        meta_latencies.push(t_meta.elapsed());
    }
    let meta_p95 = p95(&mut meta_latencies);
    assert!(
        meta_p95 < Duration::from_millis(20),
        "WAL checkpoint + unrelated table writes on 32MB+ summaries DB p95 must stay < 20ms, got {meta_p95:?}"
    );

    // 7. 16-thread concurrent WAL write + incremental refresh stress benchmark.
    let mut cursor = adapter.read(&target_src, None).unwrap().cursor;
    let mut round_latencies = Vec::with_capacity(CONCURRENT_ROUNDS * READER_THREADS);
    for round in 0..CONCURRENT_ROUNDS {
        let expected_title = format!("Concurrent Round {round}");
        let ts = if round % 2 == 0 {
            format!("2026-12-25T04:01:{:02}+00:00", round)
        } else {
            format!("2026-12-25T04:01:{:02}.456789+00:00", round)
        };
        writer
            .execute(
                "UPDATE conversation_summaries
                 SET title = ?1, last_modified_time = ?2
                 WHERE conversation_id = 'sess-target'",
                [expected_title.as_str(), ts.as_str()],
            )
            .unwrap();

        let barrier = Arc::new(Barrier::new(READER_THREADS));
        let mut handles = Vec::with_capacity(READER_THREADS);
        for _ in 0..READER_THREADS {
            let a = adapter.clone();
            let src = target_src.clone();
            let cur = cursor.clone();
            let b = barrier.clone();
            let want = expected_title.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let t0 = Instant::now();
                let chg = a.changed(&src, &cur);
                let out = a.read(&src, Some(&cur)).unwrap();
                let dt = t0.elapsed();
                assert!(chg, "WAL update must be detected by changed()");
                let m = merge_meta(&out.batch.items, "sess-target");
                assert_eq!(m.title, Some((2, want)), "must observe latest title without stale cache");
                (dt, out.cursor)
            }));
        }
        let mut next_cursor = None;
        for h in handles {
            let (dt, c) = h.join().expect("reader thread must not panic");
            round_latencies.push(dt);
            next_cursor = Some(c);
        }
        cursor = next_cursor.unwrap();
    }
    let p95_dt = p95(&mut round_latencies);
    let p50_dt = round_latencies[round_latencies.len() / 2];
    let max_dt = *round_latencies.last().unwrap();
    eprintln!("[ac1] summaries 32MB+ 16-thread incremental: p50={p50_dt:?} p95={p95_dt:?} max={max_dt:?}");
    assert!(
        p95_dt < Duration::from_millis(20),
        "16-thread concurrent incremental summary refresh on 32MB+ DB p95 must be < 20ms, got {p95_dt:?}"
    );
}

/// AC-1b: Compatibility with legacy schema (no `last_modified_time`), integer timestamps,
/// RFC3339 `Z` vs `.123Z` same-second ordering, Go space-separated timestamps, and NULL/empty fallback.
#[test]
fn ac1b_summaries_db_legacy_schema_integer_ts_z_format_and_null_fallback() {
    let line = step_line(0, "USER_INPUT", "DONE", json!({"source": "USER_EXPLICIT", "content": "hi"}));

    // Case A: Legacy table without `last_modified_time`.
    {
        let tmp = tempfile::tempdir().unwrap();
        let base = cli_base(tmp.path());
        fs::create_dir_all(&base).unwrap();
        let sdb = base.join("conversation_summaries.db");
        let conn = Connection::open(&sdb).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE conversation_summaries (
                 conversation_id TEXT PRIMARY KEY,
                 title TEXT,
                 workspace_uris TEXT,
                 parent_conversation_id TEXT,
                 agent_name TEXT
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('leg-1', 'Legacy V1', '[\"file:///leg/v1\"]', 'p1', 'ag')",
            [],
        )
        .unwrap();
        let src = write_transcript(&base, "leg-1", &line);
        let a = new_antigravity_adapter(tmp.path());
        assert_eq!(merge_meta(&a.read(&src, None).unwrap().batch.items, "leg-1").title, Some((2, "Legacy V1".into())));

        conn.execute(
            "UPDATE conversation_summaries SET title = 'Legacy V2', parent_conversation_id = '' WHERE conversation_id = 'leg-1'",
            [],
        )
        .unwrap();
        let m2 = merge_meta(&a.read(&src, None).unwrap().batch.items, "leg-1");
        assert_eq!(m2.title, Some((2, "Legacy V2".into())));
        assert_eq!(m2.parent, None);

        conn.execute("DELETE FROM conversation_summaries WHERE conversation_id = 'leg-1'", []).unwrap();
        assert_eq!(merge_meta(&a.read(&src, None).unwrap().batch.items, "leg-1").title, None);
    }

    // Case B: Integer `last_modified_time` + RFC3339 `Z` vs `.123456Z` (ASCII `.` < `Z`) + Go space format.
    {
        let tmp = tempfile::tempdir().unwrap();
        let base = cli_base(tmp.path());
        fs::create_dir_all(&base).unwrap();
        let sdb = base.join("conversation_summaries.db");
        let conn = Connection::open(&sdb).unwrap();
        create_summaries_schema(&conn);
        conn.execute(
            "INSERT INTO conversation_summaries (conversation_id, title, last_modified_time, workspace_uris)
             VALUES ('int-1', 'Int V1', 1766635200, '[\"file:///int/1\"]')",
            [],
        )
        .unwrap();
        let src = write_transcript(&base, "int-1", &line);
        let a = new_antigravity_adapter(tmp.path());
        assert_eq!(merge_meta(&a.read(&src, None).unwrap().batch.items, "int-1").title, Some((2, "Int V1".into())));

        conn.execute(
            "UPDATE conversation_summaries SET title = 'Int V2', last_modified_time = 1766635201 WHERE conversation_id = 'int-1'",
            [],
        )
        .unwrap();
        assert_eq!(merge_meta(&a.read(&src, None).unwrap().batch.items, "int-1").title, Some((2, "Int V2".into())));
    }

    // Case C: RFC3339 `Z` -> `.123456Z` in the same second (ASCII '.' (46) < 'Z' (90)!).
    {
        let tmp = tempfile::tempdir().unwrap();
        let base = cli_base(tmp.path());
        fs::create_dir_all(&base).unwrap();
        let sdb = base.join("conversation_summaries.db");
        let conn = Connection::open(&sdb).unwrap();
        create_summaries_schema(&conn);
        conn.execute(
            "INSERT INTO conversation_summaries (conversation_id, title, last_modified_time, workspace_uris)
             VALUES ('z-1', 'Z Whole Sec', '2026-12-25T04:00:00Z', '[\"file:///z/1\"]')",
            [],
        )
        .unwrap();
        let src = write_transcript(&base, "z-1", &line);
        let a = new_antigravity_adapter(tmp.path());
        assert_eq!(merge_meta(&a.read(&src, None).unwrap().batch.items, "z-1").title, Some((2, "Z Whole Sec".into())));

        conn.execute(
            "UPDATE conversation_summaries SET title = 'Z Frac Same Sec', last_modified_time = '2026-12-25T04:00:00.123456Z' WHERE conversation_id = 'z-1'",
            [],
        )
        .unwrap();
        assert_eq!(
            merge_meta(&a.read(&src, None).unwrap().batch.items, "z-1").title,
            Some((2, "Z Frac Same Sec".into())),
            "19-byte prefix truncation must match .123456Z after Z in the same second"
        );
    }

    // Case C2: Go SQLite space-separated timestamps (`2026-12-25 04:00:00.500000+00:00` -> `2026-12-25 04:00:00+00:00`).
    {
        let tmp = tempfile::tempdir().unwrap();
        let base = cli_base(tmp.path());
        fs::create_dir_all(&base).unwrap();
        let sdb = base.join("conversation_summaries.db");
        let conn = Connection::open(&sdb).unwrap();
        create_summaries_schema(&conn);
        conn.execute(
            "INSERT INTO conversation_summaries (conversation_id, title, last_modified_time, workspace_uris)
             VALUES ('go-1', 'Go Frac', '2026-12-25 04:00:00.500000+00:00', '[\"file:///go/1\"]')",
            [],
        )
        .unwrap();
        let src = write_transcript(&base, "go-1", &line);
        let a = new_antigravity_adapter(tmp.path());
        assert_eq!(merge_meta(&a.read(&src, None).unwrap().batch.items, "go-1").title, Some((2, "Go Frac".into())));

        conn.execute(
            "UPDATE conversation_summaries SET title = 'Go Whole Same Sec', last_modified_time = '2026-12-25 04:00:00+00:00' WHERE conversation_id = 'go-1'",
            [],
        )
        .unwrap();
        assert_eq!(
            merge_meta(&a.read(&src, None).unwrap().batch.items, "go-1").title,
            Some((2, "Go Whole Same Sec".into())),
            "19-byte prefix truncation must handle Go space-separated timestamps within the same second"
        );
    }

    // Case D: NULL / empty `last_modified_time` safely falls back to full reload.
    {
        let tmp = tempfile::tempdir().unwrap();
        let base = cli_base(tmp.path());
        fs::create_dir_all(&base).unwrap();
        let sdb = base.join("conversation_summaries.db");
        let conn = Connection::open(&sdb).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE conversation_summaries (
                 conversation_id TEXT PRIMARY KEY,
                 title TEXT,
                 last_modified_time TEXT,
                 workspace_uris TEXT,
                 parent_conversation_id TEXT,
                 agent_name TEXT
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('n-1', 'Null V1', NULL, '[\"file:///n/1\"]', '', '')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries VALUES ('n-2', 'Empty V1', '', '[\"file:///n/2\"]', '', '')",
            [],
        )
        .unwrap();
        let src1 = write_transcript(&base, "n-1", &line);
        let src2 = write_transcript(&base, "n-2", &line);
        let a = new_antigravity_adapter(tmp.path());
        assert_eq!(merge_meta(&a.read(&src1, None).unwrap().batch.items, "n-1").title, Some((2, "Null V1".into())));
        assert_eq!(merge_meta(&a.read(&src2, None).unwrap().batch.items, "n-2").title, Some((2, "Empty V1".into())));

        conn.execute("UPDATE conversation_summaries SET title = 'Null V2' WHERE conversation_id = 'n-1'", []).unwrap();
        conn.execute("UPDATE conversation_summaries SET title = 'Empty V2' WHERE conversation_id = 'n-2'", []).unwrap();
        assert_eq!(merge_meta(&a.read(&src1, None).unwrap().batch.items, "n-1").title, Some((2, "Null V2".into())));
        assert_eq!(merge_meta(&a.read(&src2, None).unwrap().batch.items, "n-2").title, Some((2, "Empty V2".into())));
    }
}

/// AC-2: Large (40MB+, 6,000+ rows) `conversations/<id>.db` on-demand PK point lookup,
/// p95 < 50ms under continuous WAL writes, per-DB concurrency isolation (A does not block B),
/// WAL delayed flush enrichment, and in-place `UPDATE steps SET metadata` visibility.
#[test]
fn ac2_large_conv_db_point_lookup_per_db_isolation_and_wal_updates() {
    let _perf_guard = PERF_SUITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    const TOTAL_DB_STEPS: i64 = 6_400;
    const STEP_PAYLOAD_BYTES: usize = 6_500;
    const WAL_ROUNDS: usize = 40;

    let tmp = tempfile::tempdir().unwrap();
    let base = cli_base(tmp.path());
    fs::create_dir_all(base.join("conversations")).unwrap();

    // Build 40MB+ `conversations/big-a.db` in WAL mode.
    let cdb_a = base.join("conversations/big-a.db");
    let writer_a = Connection::open(&cdb_a).unwrap();
    create_conv_db_schema(&writer_a);
    let big_payload = vec![0xA5u8; STEP_PAYLOAD_BYTES];
    {
        let tx = writer_a.unchecked_transaction().unwrap();
        let cwd_blob = pb_bytes(1, b"file:///work/big-a");
        tx.execute("INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)", [&cwd_blob]).unwrap();
        let mut ins = tx
            .prepare("INSERT INTO steps (idx, step_type, status, metadata, step_payload) VALUES (?1, 1, 2, ?2, ?3)")
            .unwrap();
        for idx in 0..TOTAL_DB_STEPS {
            let meta = encode_step_metadata(1026, 1000 + idx as u64, 200, 50 + (idx % 100) as u64, 4000, 80, 120);
            ins.execute(rusqlite::params![idx, &meta, &big_payload]).unwrap();
        }
        drop(ins);
        tx.commit().unwrap();
    }
    writer_a.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    let db_a_bytes = fs::metadata(&cdb_a).unwrap().len();
    assert!(db_a_bytes >= 40 * 1024 * 1024, "fixture conversations/big-a.db must be >= 40MB, got {db_a_bytes} bytes");

    // Build transcript for `big-a` covering the tail 100 turns (200 steps: 6200..6400).
    let mut transcript_a = String::new();
    for turn in 0..100i64 {
        let user_step = 6200 + turn * 2;
        let planner_step = user_step + 1;
        transcript_a.push_str(&step_line(
            user_step,
            "USER_INPUT",
            "DONE",
            json!({"source": "USER_EXPLICIT", "content": format!("<USER_REQUEST>\nturn {turn}\n</USER_REQUEST>")}),
        ));
        transcript_a.push_str(&step_line(
            planner_step,
            "PLANNER_RESPONSE",
            "DONE",
            json!({
                "thinking": format!("plan {turn}"),
                "content": format!("reply {turn}"),
                "model": "claude-opus-4-6-thinking",
                "input_tokens": 1000 + planner_step as u64,
                "cache_read_tokens": 4000,
                "output_tokens": 200
            }),
        ));
    }
    let src_a = write_transcript(&base, "big-a", &transcript_a);

    // Build a small sibling session `fast-b` to verify per-DB lock isolation.
    let cdb_b = base.join("conversations/fast-b.db");
    let writer_b = Connection::open(&cdb_b).unwrap();
    create_conv_db_schema(&writer_b);
    let cwd_b_blob = pb_bytes(1, b"file:///work/fast-b");
    writer_b.execute("INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)", [&cwd_b_blob]).unwrap();
    let meta_b = encode_step_metadata(1535, 300, 90, 25, 1200, 30, 60);
    writer_b
        .execute(
            "INSERT INTO steps (idx, step_type, status, metadata, step_payload) VALUES (1, 1, 2, ?1, X'01')",
            [&meta_b],
        )
        .unwrap();
    let mut transcript_b = step_line(0, "USER_INPUT", "DONE", json!({"source": "USER_EXPLICIT", "content": "fast"}));
    transcript_b.push_str(&step_line(
        1,
        "PLANNER_RESPONSE",
        "DONE",
        json!({"content": "fast reply", "input_tokens": 300, "cache_read_tokens": 1200, "output_tokens": 90}),
    ));
    let src_b = write_transcript(&base, "fast-b", &transcript_b);

    let adapter = new_antigravity_adapter(tmp.path());

    // 1. Initial `read` + cwd lookup must not scan all 6,400 steps; verify metadata & cwd.
    let t_cwd = Instant::now();
    let out_a0 = adapter.read(&src_a, None).unwrap();
    let cwd_dt = t_cwd.elapsed();
    assert_eq!(merge_meta(&out_a0.batch.items, "big-a").cwd.as_deref(), Some("/work/big-a"));
    assert!(
        cwd_dt < Duration::from_millis(50),
        "cold summary read + conv_db cwd lookup on 40MB+ DB must not scan 6,400 steps, took {cwd_dt:?}"
    );

    // 2. Continuous WAL writes + `history(limit=60)` must stay p95 < 50ms and observe in-place updates.
    let mut hist_latencies = Vec::with_capacity(WAL_ROUNDS);
    for round in 0..WAL_ROUNDS {
        let new_cw = 700 + round as u64;
        let new_think = 95 + round as u64;
        let updated_meta = encode_step_metadata(1535, 7399, 200, new_cw, 4000, new_think, 105);
        // In-place UPDATE of step 6399 (the latest planner step in transcript_a) in WAL mode.
        writer_a.execute("UPDATE steps SET metadata = ?1 WHERE idx = 6399", [&updated_meta]).unwrap();

        let t0 = Instant::now();
        let evs = adapter.history(&src_a, "big-a", &HistoryQuery { before: None, limit: 60 }).unwrap();
        hist_latencies.push(t0.elapsed());

        let u_ev = evs
            .iter()
            .find(|e| e.id == "s6399:u")
            .expect("latest planner usage s6399:u must appear in history(limit=60)");
        assert!(
            matches!(
                &u_ev.body,
                Body::Usage(u) if u.cache_write == new_cw && u.reasoning == new_think
            ),
            "in-place UPDATE steps SET metadata must be reflected immediately on round {round}: got {:?}",
            u_ev.body
        );
    }
    let p95_hist = p95(&mut hist_latencies);
    let p50_hist = hist_latencies[hist_latencies.len() / 2];
    let max_hist = *hist_latencies.last().unwrap();
    eprintln!(
        "[ac2] cold_read={cwd_dt:?} history(limit=60) 40MB+ WAL: p50={p50_hist:?} p95={p95_hist:?} max={max_hist:?}"
    );
    assert!(
        p95_hist < Duration::from_millis(50),
        "history(limit=60) on 40MB+ WAL conv DB p95 must be < 50ms, got {p95_hist:?}"
    );

    // 3. Delayed WAL flush race: append step 6401 to transcript BEFORE DB row exists, then flush DB row.
    let mut cursor_a = adapter.read(&src_a, None).unwrap().cursor;
    append_transcript(
        &src_a,
        &step_line(
            6401,
            "PLANNER_RESPONSE",
            "DONE",
            json!({
                "content": "delayed wal reply",
                "input_tokens": 555,
                "cache_read_tokens": 2222,
                "output_tokens": 111
            }),
        ),
    );
    let follow1 = adapter.read(&src_a, Some(&cursor_a)).unwrap();
    let evs1: Vec<&Event> = follow1
        .batch
        .items
        .iter()
        .filter_map(|(_, r)| match r {
            Record::Event(e) => Some(e),
            _ => None,
        })
        .collect();
    assert!(
        evs1.iter()
            .any(|e| e.id == "s6401:u" && matches!(&e.body, Body::Usage(u) if u.cache_write == 0 && u.reasoning == 0)),
        "before WAL flush, s6401:u has only inline tokens"
    );
    cursor_a = follow1.cursor;

    // Now flush step 6401 into `big-a.db` via WAL insert with enum 1535 (gemini-4-neon-xhigh).
    let meta_6401 = encode_step_metadata(1535, 555, 111, 444, 2222, 66, 45);
    writer_a
        .execute(
            "INSERT INTO steps (idx, step_type, status, metadata, step_payload) VALUES (6401, 1, 2, ?1, ?2)",
            rusqlite::params![&meta_6401, &big_payload],
        )
        .unwrap();
    assert!(adapter.changed(&src_a, &cursor_a), "WAL insert on big-a.db must trigger changed()");
    let t0 = Instant::now();
    let follow2 = adapter.read(&src_a, Some(&cursor_a)).unwrap();
    let sidecar_dt = t0.elapsed();
    assert!(
        sidecar_dt < Duration::from_millis(50),
        "sidecar pending_usage backfill on 40MB+ DB must use PK lookup (< 50ms), took {sidecar_dt:?}"
    );
    let u_6401 = follow2
        .batch
        .items
        .iter()
        .find_map(|(_, r)| match r {
            Record::Event(e) if e.id == "s6401:u" => Some(e),
            _ => None,
        })
        .expect("sidecar must backfill s6401:u after delayed WAL flush");
    assert!(
        matches!(
            &u_6401.body,
            Body::Usage(u)
                if (u.input, u.output, u.cache_read, u.cache_write, u.reasoning) == (555, 111, 2222, 444, 66)
                    && u.model.as_deref() == Some("gemini-4-neon-xhigh")
        ),
        "unexpected backfilled usage: {:?}",
        u_6401.body
    );
    assert_eq!(
        merge_meta(&follow2.batch.items, "big-a").model.as_deref(),
        Some("gemini-4-neon-xhigh"),
        "sidecar must emit model resolved from DB enum"
    );

    // 4. Per-DB concurrency isolation: 8 threads hammering big-a while 8 threads read fast-b.
    let barrier = Arc::new(Barrier::new(16));
    let mut a_handles = Vec::new();
    let mut b_handles = Vec::new();
    for _ in 0..8 {
        let a = adapter.clone();
        let src = src_a.clone();
        let b = barrier.clone();
        a_handles.push(std::thread::spawn(move || {
            b.wait();
            for _ in 0..6 {
                let evs = a.history(&src, "big-a", &HistoryQuery { before: None, limit: 60 }).unwrap();
                assert!(!evs.is_empty());
            }
        }));
    }
    for _ in 0..8 {
        let a = adapter.clone();
        let src = src_b.clone();
        let b = barrier.clone();
        b_handles.push(std::thread::spawn(move || {
            b.wait();
            let mut lats = Vec::new();
            for _ in 0..10 {
                let t0 = Instant::now();
                let evs = a.history(&src, "fast-b", &HistoryQuery { before: None, limit: 60 }).unwrap();
                lats.push(t0.elapsed());
                assert!(evs.iter().any(|e| e.id == "s1:u"
                    && matches!(&e.body, Body::Usage(u) if u.model.as_deref() == Some("gemini-4-neon-xhigh"))));
            }
            lats
        }));
    }
    for h in a_handles {
        h.join().expect("big-a worker must not panic");
    }
    let mut b_lats = Vec::new();
    for h in b_handles {
        b_lats.extend(h.join().expect("fast-b worker must not panic"));
    }
    let b_p95 = p95(&mut b_lats);
    assert!(
        b_p95 < Duration::from_millis(20),
        "reading fast-b must not be blocked by concurrent big-a DB reads (p95 < 20ms, got {b_p95:?})"
    );

    // 5. Verify read-only mode leaves a non-WAL DB untouched (no -wal/-shm side effects).
    let ro_cdb = base.join("conversations/readonly-c.db");
    {
        let c = Connection::open(&ro_cdb).unwrap();
        c.execute_batch(
            "CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);",
        )
        .unwrap();
        let blob = pb_bytes(1, b"file:///work/ro-c");
        c.execute("INSERT INTO trajectory_metadata_blob VALUES ('main', ?1)", [&blob]).unwrap();
    }
    let ro_src = write_transcript(
        &base,
        "readonly-c",
        &step_line(0, "USER_INPUT", "DONE", json!({"source": "USER_EXPLICIT", "content": "ro"})),
    );
    let ro_out = adapter.read(&ro_src, None).unwrap();
    assert_eq!(merge_meta(&ro_out.batch.items, "readonly-c").cwd.as_deref(), Some("/work/ro-c"));
    assert!(!base.join("conversations/readonly-c.db-wal").exists(), "open_ro must not create -wal");
    assert!(!base.join("conversations/readonly-c.db-shm").exists(), "open_ro must not create -shm");

    // 6. Regression: repeated full-window sequential `read(&src_a, None)` after WAL sig invalidation
    //    must amortize `step_from_db` across aligned PK windows (no N+1 `open_ro` storm across 100
    //    sequential PLANNER_RESPONSE steps), and a previously-NULL step inside an already-loaded
    //    window must become visible immediately after WAL UPDATE invalidates `loaded_windows`.
    writer_a.execute("UPDATE steps SET metadata = NULL WHERE idx = 6397", []).unwrap();
    const SEQ_READ_ROUNDS: usize = 40;
    let mut read_latencies = Vec::with_capacity(SEQ_READ_ROUNDS);
    for round in 0..SEQ_READ_ROUNDS as u64 {
        let touch = encode_step_metadata(1026, 100 + round, 20, 5, 50, 10, 10);
        writer_a.execute("UPDATE steps SET metadata = ?1 WHERE idx = 10", [&touch]).unwrap();
        let t0 = Instant::now();
        let out = adapter.read(&src_a, None).unwrap();
        read_latencies.push(t0.elapsed());
        assert_eq!(merge_meta(&out.batch.items, "big-a").cwd.as_deref(), Some("/work/big-a"));
    }
    let read_p95 = p95(&mut read_latencies);
    let read_p50 = read_latencies[read_latencies.len() / 2];
    let read_max = *read_latencies.last().unwrap();
    eprintln!(
        "[ac2] 100-step sequential read() after WAL invalidation: p50={read_p50:?} p95={read_p95:?} max={read_max:?}"
    );
    assert!(
        read_p50 < Duration::from_millis(25),
        "100-step sequential read() after WAL invalidation on 40MB+ DB p50 must stay < 25ms (rules out N+1 open_ro storm), got p50={read_p50:?} p95={read_p95:?}"
    );
    // Now backfill step 6397 (which was NULL inside the loaded window) and verify visibility.
    let backfilled_6397 = encode_step_metadata(1535, 7397, 200, 888, 4000, 77, 123);
    writer_a.execute("UPDATE steps SET metadata = ?1 WHERE idx = 6397", [&backfilled_6397]).unwrap();
    let evs_after = adapter.history(&src_a, "big-a", &HistoryQuery { before: None, limit: 60 }).unwrap();
    let u_6397 = evs_after.iter().find(|e| e.id == "s6397:u").expect("step 6397 usage");
    assert!(
        matches!(&u_6397.body, Body::Usage(u) if u.cache_write == 888 && u.reasoning == 77),
        "WAL UPDATE on previously-NULL step inside loaded window must invalidate window cache: {:?}",
        u_6397.body
    );
}

/// AC-3: Removal of `Antigravity::history_text_budget()` 1024B pre-truncation —
/// > 10KB multi-byte UTF-8 payloads with `<USER_REQUEST>` and `Completed At:` survive intact.
#[test]
fn ac3_history_preserves_long_utf8_text_without_1024b_truncation() {
    let tmp = tempfile::tempdir().unwrap();
    let base = cli_base(tmp.path());

    let chinese_chunk = "并发读卡顿根治测试正文内容，包含中文多字节字符与关键上下文。";
    let user_body = format!("{}TAIL_USER_SENTINEL_12KB", chinese_chunk.repeat(160));
    let think_body = format!("{}TAIL_THINKING_SENTINEL_12KB", chinese_chunk.repeat(160));
    let assistant_body = format!("{}TAIL_ASSISTANT_SENTINEL_12KB", chinese_chunk.repeat(160));
    let tool_body = format!("{}TAIL_TOOL_SENTINEL_12KB", chinese_chunk.repeat(160));
    let err_body = format!("{}TAIL_ERROR_SENTINEL_12KB", chinese_chunk.repeat(160));
    assert!(user_body.len() > 10_240);
    assert!(think_body.len() > 10_240);
    assert!(assistant_body.len() > 10_240);
    assert!(tool_body.len() > 10_240);
    assert!(err_body.len() > 10_240);

    let mut transcript = String::new();
    transcript.push_str(&step_line(
        0,
        "USER_INPUT",
        "DONE",
        json!({
            "source": "USER_EXPLICIT",
            "content": format!("<USER_REQUEST>\n{user_body}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nignored\n</ADDITIONAL_METADATA>")
        }),
    ));
    transcript.push_str(&step_line(
        1,
        "PLANNER_RESPONSE",
        "DONE",
        json!({
            "thinking": think_body,
            "content": assistant_body,
            "tool_calls": [{"name": "run_command", "args": {"CommandLine": "echo ok"}}]
        }),
    ));
    transcript.push_str(&step_line(
        2,
        "GENERIC",
        "DONE",
        json!({
            "content": format!("Created At: 2026-12-25T04:00:00Z\nCompleted At: 2026-12-25T04:00:05Z\n\n{tool_body}")
        }),
    ));
    transcript.push_str(&step_line(3, "ERROR_MESSAGE", "DONE", json!({"error": err_body})));

    let src = write_transcript(&base, "long-utf8", &transcript);
    let adapter = new_antigravity_adapter(tmp.path());
    let evs = adapter.history(&src, "long-utf8", &HistoryQuery { before: None, limit: 100 }).unwrap();

    let user_ev = evs.iter().find(|e| e.id == "s0").expect("user_message");
    assert!(
        matches!(&user_ev.body, Body::UserMessage { text, synthetic: false } if text == &user_body),
        "USER_INPUT >10KB must preserve full UTF-8 body and strip <USER_REQUEST> cleanly"
    );

    let think_ev = evs.iter().find(|e| e.id == "s1:r").expect("reasoning");
    assert!(
        matches!(&think_ev.body, Body::Reasoning { text } if text == &think_body),
        "PLANNER_RESPONSE thinking >10KB must not be truncated at 1024B"
    );

    let assistant_ev = evs.iter().find(|e| e.id == "s1:a").expect("assistant_message");
    assert!(
        matches!(&assistant_ev.body, Body::AssistantMessage { text, .. } if text == &assistant_body),
        "PLANNER_RESPONSE content >10KB must not be truncated at 1024B"
    );

    let tool_ev = evs.iter().find(|e| e.id == "s2").expect("tool_result");
    assert_eq!(tool_ev.ts, 1_798_171_205_000, "Completed At timestamp must still be parsed");
    assert!(
        matches!(&tool_ev.body, Body::ToolResult { output, .. } if output == &tool_body),
        "tool output >10KB must not be truncated at 1024B"
    );

    let err_ev = evs.iter().find(|e| e.id == "s3").expect("error system event");
    assert!(
        matches!(&err_ev.body, Body::System { subtype, text } if subtype == "error" && text == &err_body),
        "ERROR_MESSAGE >10KB must not be truncated at 1024B"
    );
}

/// Chaos concurrency stress: live WAL writer concurrently mutating a 30MB+ summaries DB and
/// 40MB+ conversation DB while 16 reader threads hammer `changed()`, `read()`, and `history()`.
/// Verifies zero panics, zero deadlocks, zero stale cache poisoning, and convergence to final state.
#[test]
fn stress_concurrent_wal_writer_with_16_readers_converges_without_poisoning() {
    let _perf_guard = PERF_SUITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    use std::sync::atomic::{AtomicBool, Ordering};

    const SUMMARY_ROWS: usize = 1_550;
    const SUMMARY_BLOB_BYTES: usize = 20 * 1024;
    const CONV_STEPS: i64 = 6_200;
    const STEP_BLOB_BYTES: usize = 6_600;
    const WRITER_UPDATES: usize = 24;
    const READER_THREADS: usize = 16;

    let tmp = tempfile::tempdir().unwrap();
    let base = cli_base(tmp.path());
    fs::create_dir_all(base.join("conversations")).unwrap();

    let sdb_path = base.join("conversation_summaries.db");
    let cdb_path = base.join("conversations/chaos-1.db");
    let summary_blob = vec![0x33u8; SUMMARY_BLOB_BYTES];
    let step_blob = vec![0x77u8; STEP_BLOB_BYTES];

    {
        let conn = Connection::open(&sdb_path).unwrap();
        create_summaries_schema(&conn);
        let tx = conn.unchecked_transaction().unwrap();
        let mut ins = tx
            .prepare(
                "INSERT INTO conversation_summaries
                 (conversation_id, title, last_modified_time, workspace_uris, raw_summary)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .unwrap();
        for i in 0..SUMMARY_ROWS {
            ins.execute(rusqlite::params![
                format!("bg-{i:04}"),
                format!("BG {i}"),
                "2026-12-25T02:00:00+00:00",
                r#"["file:///work/bg"]"#,
                &summary_blob,
            ])
            .unwrap();
        }
        ins.execute(rusqlite::params![
            "chaos-1",
            "Chaos 0",
            "2026-12-25T04:00:00+00:00",
            r#"["file:///work/chaos"]"#,
            &summary_blob,
        ])
        .unwrap();
        drop(ins);
        tx.commit().unwrap();
    }
    {
        let conn = Connection::open(&cdb_path).unwrap();
        create_conv_db_schema(&conn);
        let tx = conn.unchecked_transaction().unwrap();
        let cwd_blob = pb_bytes(1, b"file:///work/chaos-db");
        tx.execute("INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)", [&cwd_blob]).unwrap();
        let mut ins = tx
            .prepare("INSERT INTO steps (idx, step_type, status, metadata, step_payload) VALUES (?1, 1, 2, ?2, ?3)")
            .unwrap();
        for idx in 0..CONV_STEPS {
            let meta = encode_step_metadata(1026, 500, 100, 10, 1000, 20, 80);
            ins.execute(rusqlite::params![idx, &meta, &step_blob]).unwrap();
        }
        drop(ins);
        tx.commit().unwrap();
    }

    let mut tx_body = String::new();
    for step in (CONV_STEPS - 40)..CONV_STEPS {
        if step % 2 == 0 {
            tx_body.push_str(&step_line(
                step,
                "USER_INPUT",
                "DONE",
                json!({"source": "USER_EXPLICIT", "content": format!("q {step}")}),
            ));
        } else {
            tx_body.push_str(&step_line(
                step,
                "PLANNER_RESPONSE",
                "DONE",
                json!({
                    "content": format!("a {step}"),
                    "model": "claude-opus-4-6-thinking",
                    "input_tokens": 500,
                    "cache_read_tokens": 1000,
                    "output_tokens": 100
                }),
            ));
        }
    }
    let src = write_transcript(&base, "chaos-1", &tx_body);
    let adapter = new_antigravity_adapter(tmp.path());
    let initial = adapter.read(&src, None).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let start_barrier = Arc::new(Barrier::new(READER_THREADS + 1));

    let mut readers = Vec::with_capacity(READER_THREADS);
    for tid in 0..READER_THREADS {
        let a = adapter.clone();
        let p = src.clone();
        let cur = initial.cursor.clone();
        let done = stop.clone();
        let b = start_barrier.clone();
        readers.push(std::thread::spawn(move || {
            b.wait();
            let mut iters = 0usize;
            while !done.load(Ordering::Acquire) || iters < 4 {
                if tid % 2 == 0 {
                    let _ = a.changed(&p, &cur);
                    let out = a.read(&p, None).unwrap();
                    assert!(merge_meta(&out.batch.items, "chaos-1").title.is_some());
                } else {
                    let evs = a.history(&p, "chaos-1", &HistoryQuery { before: None, limit: 60 }).unwrap();
                    assert!(!evs.is_empty());
                }
                iters += 1;
            }
            iters
        }));
    }

    let final_step = CONV_STEPS - 1;
    let final_cw = 900 + WRITER_UPDATES as u64;
    let final_title = format!("Chaos Final {WRITER_UPDATES}");
    let writer_handle = {
        let sdb = sdb_path.clone();
        let cdb = cdb_path.clone();
        let done = stop.clone();
        let b = start_barrier.clone();
        let ft = final_title.clone();
        std::thread::spawn(move || {
            let sw = Connection::open(&sdb).unwrap();
            let cw = Connection::open(&cdb).unwrap();
            sw.execute_batch("PRAGMA synchronous = NORMAL;").unwrap();
            cw.execute_batch("PRAGMA synchronous = NORMAL;").unwrap();
            sw.busy_timeout(Duration::from_secs(5)).unwrap();
            cw.busy_timeout(Duration::from_secs(5)).unwrap();
            b.wait();
            for i in 1..=WRITER_UPDATES {
                let title = if i == WRITER_UPDATES { ft.clone() } else { format!("Chaos {i}") };
                let ts = format!("2026-12-25T04:05:{:02}.{:06}+00:00", i % 60, i * 1000);
                sw.execute(
                    "UPDATE conversation_summaries SET title = ?1, last_modified_time = ?2 WHERE conversation_id = 'chaos-1'",
                    [title.as_str(), ts.as_str()],
                )
                .unwrap();
                let meta = encode_step_metadata(1535, 500, 100, 900 + i as u64, 1000, 35, 65);
                cw.execute("UPDATE steps SET metadata = ?1 WHERE idx = ?2", rusqlite::params![&meta, final_step])
                    .unwrap();
            }
            done.store(true, Ordering::Release);
        })
    };

    writer_handle.join().expect("WAL writer must not panic");
    for h in readers {
        assert!(h.join().expect("reader thread must not panic") >= 4);
    }

    // After writer stops, caches must converge to the exact final committed state (zero poisoning).
    let final_read = adapter.read(&src, None).unwrap();
    assert_eq!(merge_meta(&final_read.batch.items, "chaos-1").title, Some((2, final_title)));
    let final_evs = adapter.history(&src, "chaos-1", &HistoryQuery { before: None, limit: 60 }).unwrap();
    let target_id = format!("s{final_step}:u");
    let final_u = final_evs.iter().find(|e| e.id == target_id).expect("final step usage");
    assert!(
        matches!(&final_u.body, Body::Usage(u) if u.cache_write == final_cw && u.reasoning == 35),
        "expected final_cw={final_cw} after chaos storm, got {:?}",
        final_u.body
    );
}

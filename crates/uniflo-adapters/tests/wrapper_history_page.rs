//! Ticket 03 contract tests for wrapper adapters (`WithSidecars`, `CursorAgent`, `OpenClaw`)
//! overriding `Adapter::history_page` and for `Antigravity::{estimate_events, prepare_batch}`.
//!
//! Each adapter suite is feature-gated so `scripts/verify.sh` single-feature builds compile
//! cleanly with `-D warnings`.

#[cfg(feature = "antigravity")]
mod antigravity_tests {
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use uniflo_adapters::antigravity::{Antigravity, Links};
    use uniflo_core::{Adapter, HistoryQuery, LineDecoder, Record, decode_record};
    use uniflo_schema::{Body, Event};

    static HOME_LOCK: Mutex<()> = Mutex::new(());

    fn new_antigravity_adapter(home_dir: &Path) -> Arc<dyn Adapter> {
        let _guard = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("UNIFLO_HOME");
        // SAFETY: Serialized by `HOME_LOCK`; `antigravity::adapters()` reads `UNIFLO_HOME` once synchronously.
        unsafe {
            std::env::set_var("UNIFLO_HOME", home_dir);
        }
        let adapter = uniflo_adapters::antigravity::adapters().pop().expect("antigravity adapter");
        // SAFETY: Paired restoration under `HOME_LOCK`.
        unsafe {
            match prev {
                Some(v) => std::env::set_var("UNIFLO_HOME", v),
                None => std::env::remove_var("UNIFLO_HOME"),
            }
        }
        adapter
    }

    fn step_line(step: i64, ty: &str, status: &str, extra: Value) -> String {
        let mut o = json!({
            "step_index": step,
            "source": "MODEL",
            "type": ty,
            "status": status,
            "created_at": "2026-12-25T05:00:00Z"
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
    ) -> Vec<u8> {
        let mut usage = Vec::new();
        for (f, v) in [(1, model_enum), (2, input), (3, output), (4, cache_write), (5, cache_read), (9, thinking)] {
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

    fn reference_history_page(
        adapter: &dyn Adapter,
        src: &Path,
        session_id: &str,
        q: &HistoryQuery,
    ) -> (Vec<Event>, Option<u64>) {
        let evs = adapter.history(src, session_id, q).unwrap();
        let first = evs.first().and_then(|e| e.pos);
        let more = match first {
            Some(0) | None => false,
            Some(pos) => {
                !adapter.history(src, session_id, &HistoryQuery { before: Some(pos), limit: 1 }).unwrap().is_empty()
            }
        };
        (evs, first.filter(|_| more))
    }

    #[test]
    fn antigravity_estimate_events_covers_all_step_types_without_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let dec = Antigravity::new(vec![dir.path().join("brain")], None);

        // USER_INPUT always emits 1 UserMessage.
        assert_eq!(dec.estimate_events(&json!({"type": "USER_INPUT", "content": "hi"})), Some(1));
        assert_eq!(dec.estimate_events(&json!({"type": "USER_INPUT", "content": ""})), Some(1));

        // PLANNER_RESPONSE: thinking + content + 2 tool_calls + inline usage (DONE, calls non-empty => no turn_end).
        assert_eq!(
            dec.estimate_events(&json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "thinking": "plan",
                "content": "answer",
                "tool_calls": [{"name": "a"}, {"name": "b"}],
                "input_tokens": 100
            })),
            Some(5)
        );
        // PLANNER_RESPONSE: DONE with content, no calls, no inline tokens => content + turn_end = 2.
        assert_eq!(
            dec.estimate_events(&json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "final"
            })),
            Some(2)
        );
        // PLANNER_RESPONSE: CANCELED with array content => content + turn_end = 2.
        assert_eq!(
            dec.estimate_events(&json!({
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "status": "CANCELED",
                "content": [{"type": "text", "text": "stopped"}]
            })),
            Some(2)
        );
        // PLANNER_RESPONSE: RUNNING with thinking + content => 2 (no usage, no turn_end).
        assert_eq!(
            dec.estimate_events(&json!({
                "step_index": 4,
                "type": "PLANNER_RESPONSE",
                "status": "RUNNING",
                "thinking": [{"type": "text", "text": "hmm"}],
                "content": [{"type": "image"}],
                "input_tokens": 99
            })),
            Some(2)
        );
        // PLANNER_RESPONSE: RUNNING with completely empty fields => 0.
        assert_eq!(
            dec.estimate_events(&json!({
                "step_index": 5,
                "type": "PLANNER_RESPONSE",
                "status": "RUNNING",
                "thinking": [{"type": "text", "text": ""}],
                "content": []
            })),
            Some(0)
        );
        // PLANNER_RESPONSE: non-RUNNING, step >= 0, zero inline events => None so boundary check can
        // fall back to probe for rare DB-only usage rows.
        assert_eq!(
            dec.estimate_events(&json!({
                "step_index": 6,
                "type": "PLANNER_RESPONSE",
                "status": "ERROR",
                "content": ""
            })),
            None
        );
        // PLANNER_RESPONSE: non-RUNNING, step < 0 (never queries DB), zero inline events => Some(0).
        assert_eq!(
            dec.estimate_events(&json!({
                "step_index": -1,
                "type": "PLANNER_RESPONSE",
                "status": "ERROR",
                "content": ""
            })),
            Some(0)
        );

        // CHECKPOINT: always System(checkpoint) + optional inline usage when !running.
        assert_eq!(dec.estimate_events(&json!({"type": "CHECKPOINT", "status": "DONE", "content": "c"})), Some(1));
        assert_eq!(dec.estimate_events(&json!({"type": "CHECKPOINT", "status": "DONE", "output_tokens": 50})), Some(2));
        assert_eq!(
            dec.estimate_events(&json!({"type": "CHECKPOINT", "status": "RUNNING", "output_tokens": 50})),
            Some(1)
        );

        // ERROR_MESSAGE, SYSTEM_STEPS, tool results, and empty/missing type.
        assert_eq!(dec.estimate_events(&json!({"type": "ERROR_MESSAGE", "error": "boom"})), Some(1));
        for sys in ["SYSTEM_MESSAGE", "CONVERSATION_HISTORY", "DIRECTORY_RULES", "EPHEMERAL_MESSAGE"] {
            assert_eq!(dec.estimate_events(&json!({"type": sys, "content": "x"})), Some(1), "sys={sys}");
        }
        assert_eq!(dec.estimate_events(&json!({"type": "GENERIC", "status": "DONE", "content": "ok"})), Some(1));
        assert_eq!(dec.estimate_events(&json!({"type": "RUN_COMMAND", "status": "DONE", "content": "ok"})), Some(1));
        assert_eq!(dec.estimate_events(&json!({"type": ""})), Some(0));
        assert_eq!(dec.estimate_events(&json!({})), Some(0));
    }

    #[test]
    fn antigravity_prepare_batch_prefetches_sparse_steps_in_one_batch_before_decode() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join(".gemini/antigravity-cli");
        let brain = base.join("brain");
        let src = brain.join("sparse-1/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "{}\n").unwrap();

        let cdb = base.join("conversations/sparse-1.db");
        fs::create_dir_all(cdb.parent().unwrap()).unwrap();
        let conn = Connection::open(&cdb).unwrap();
        conn.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);").unwrap();

        // Populate sparse steps across 5 distant 128-step windows (5, 500, 1200, 2000, 2500, 3000).
        let rows: &[(i64, u64, u64, u64, u64, u64, u64)] = &[
            (5, 1026, 1000, 200, 300, 4000, 80),   // claude-opus-4-6-thinking (DONE PLANNER)
            (500, 1461, 800, 150, 200, 3000, 60),  // gemini-4-hydrogen-high (DONE CHECKPOINT)
            (1200, 1535, 600, 120, 100, 2000, 40), // gemini-4-neon-xhigh (DONE PLANNER)
            (2000, 1035, 500, 100, 50, 1000, 20),  // claude-sonnet-4-6 (RUNNING missing model)
            (2500, 1667, 400, 80, 40, 800, 10),    // gemini-pro-orchestrator (RUNNING unknown placeholder)
            (3000, 1084, 300, 60, 30, 600, 5),     // gemini-3.5-flash (RUNNING with known inline model)
        ];
        for &(idx, model, inp, out, cw, cr, think) in rows {
            let blob = encode_step_metadata(model, inp, out, cw, cr, think);
            conn.execute("INSERT INTO steps (idx, metadata) VALUES (?1, ?2)", rusqlite::params![idx, blob]).unwrap();
        }

        let records = [
            json!({"step_index": 5, "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-12-25T05:00:00Z", "content": "p5", "input_tokens": 1000, "output_tokens": 200}),
            json!({"step_index": 500, "type": "CHECKPOINT", "status": "DONE", "created_at": "2026-12-25T05:00:01Z", "content": "cp500"}),
            json!({"step_index": 1200, "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-12-25T05:00:02Z", "content": "p1200"}),
            json!({"step_index": 2000, "type": "PLANNER_RESPONSE", "status": "RUNNING", "created_at": "2026-12-25T05:00:03Z", "content": "p2000"}),
            json!({"step_index": 2500, "type": "PLANNER_RESPONSE", "status": "RUNNING", "created_at": "2026-12-25T05:00:04Z", "content": "p2500", "model": "MODEL_PLACEHOLDER_M99999"}),
            json!({"step_index": 3000, "type": "PLANNER_RESPONSE", "status": "RUNNING", "created_at": "2026-12-25T05:00:05Z", "content": "p3000", "model": "gemini-3.5-flash"}),
        ];
        let refs: Vec<&Value> = records.iter().collect();

        let dec = Antigravity::new(vec![brain], None);
        dec.prepare_batch(&src, &refs);

        // Lock the DB exclusively in rollback journal mode so ANY subsequent SQLite query from
        // `decode` fails with SQLITE_BUSY without altering `db_file_sig` (mtime/size unchanged).
        conn.execute_batch("BEGIN EXCLUSIVE").unwrap();

        let mut st = Links::default();
        let mut all_events = Vec::new();
        for (i, v) in records.iter().enumerate() {
            let decoded = decode_record(&dec, "antigravity:sparse-1", &src, i as u64, v, &mut st);
            for r in decoded.records {
                if let Record::Event(e) = r {
                    all_events.push(e);
                }
            }
        }
        conn.execute_batch("ROLLBACK").unwrap();

        let assistant_model = |id: &str| -> Option<String> {
            all_events.iter().find_map(|e| {
                if e.id == id
                    && let Body::AssistantMessage { model, .. } = &e.body
                {
                    return model.clone();
                }
                None
            })
        };
        let usage_of = |id: &str| -> Option<(Option<String>, u64, u64)> {
            all_events.iter().find_map(|e| {
                if e.id == id
                    && let Body::Usage(u) = &e.body
                {
                    return Some((u.model.clone(), u.cache_write, u.reasoning));
                }
                None
            })
        };

        assert_eq!(assistant_model("s5:a").as_deref(), Some("claude-opus-4-6-thinking"));
        assert_eq!(usage_of("s5:u"), Some((Some("claude-opus-4-6-thinking".into()), 300, 80)));
        assert_eq!(usage_of("s500:u"), Some((Some("gemini-4-hydrogen-high".into()), 200, 60)));
        assert_eq!(assistant_model("s1200:a").as_deref(), Some("gemini-4-neon-xhigh"));
        assert_eq!(usage_of("s1200:u"), Some((Some("gemini-4-neon-xhigh".into()), 100, 40)));
        assert_eq!(assistant_model("s2000:a").as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(assistant_model("s2500:a").as_deref(), Some("gemini-pro-orchestrator"));
        assert_eq!(assistant_model("s3000:a").as_deref(), Some("gemini-3.5-flash"));
    }

    #[test]
    fn with_sidecars_antigravity_history_page_boundaries_and_equivalence() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = new_antigravity_adapter(dir.path());
        let brain = dir.path().join(".gemini/antigravity-cli/brain");

        // 1) `pos == 0` single-line transcript => next_before == None.
        let p_zero: PathBuf = brain.join("z0/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(p_zero.parent().unwrap()).unwrap();
        fs::write(&p_zero, step_line(0, "USER_INPUT", "DONE", json!({"content": "only"}))).unwrap();
        let (evs, next) = adapter.history_page(&p_zero, "z0", &HistoryQuery { before: None, limit: 10 }).unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].pos, Some(0));
        assert_eq!(next, None);

        // 2) Leading blank lines + bad JSON + unknown empty-type lines before first real event =>
        //    first event has pos > 0, yet next_before MUST be None.
        let p_prefix = brain.join("pref/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(p_prefix.parent().unwrap()).unwrap();
        let mut prefix_body = String::from("\n   \nnot-json\n{\"type\":\"\"}\n");
        prefix_body.push_str(&step_line(0, "USER_INPUT", "DONE", json!({"content": "first"})));
        prefix_body.push_str(&step_line(1, "PLANNER_RESPONSE", "DONE", json!({"content": "reply"})));
        fs::write(&p_prefix, &prefix_body).unwrap();
        let (evs, next) = adapter.history_page(&p_prefix, "pref", &HistoryQuery { before: None, limit: 10 }).unwrap();
        assert!(evs[0].pos.unwrap() > 0);
        assert_eq!(next, None, "non-event prefix lines must yield next_before == None");

        // 3) Multi-page transcript with rewrites, >32KB Chinese text, and DB usage:
        //    every page matches reference two-call `history` + full decode 100%.
        let p_multi = brain.join("multi/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(p_multi.parent().unwrap()).unwrap();
        let long_cn = format!("前段中文🙂{}尾段校验", "汉".repeat(14_000));
        assert!(long_cn.len() > 40_000);
        let mut s = String::from("\n{\"type\":\"\"}\n");
        for turn in 0..8i64 {
            let base = turn * 3;
            s.push_str(&step_line(
                base,
                "USER_INPUT",
                "DONE",
                json!({"content": if turn == 2 { long_cn.clone() } else { format!("q-{turn}") }}),
            ));
            s.push_str(&step_line(base + 1, "PLANNER_RESPONSE", "RUNNING", json!({"content": "partial"})));
            s.push_str(&step_line(
                base + 1,
                "PLANNER_RESPONSE",
                "DONE",
                json!({"thinking": format!("th-{turn}"), "content": format!("ans-{turn}"), "input_tokens": 50, "output_tokens": 20}),
            ));
            s.push_str(&step_line(base + 2, "CHECKPOINT", "DONE", json!({"content": format!("cp-{turn}")})));
        }
        fs::write(&p_multi, &s).unwrap();

        let full = adapter.history(&p_multi, "multi", &HistoryQuery { before: None, limit: 1000 }).unwrap();
        for limit in [2usize, 5, 11] {
            let mut before = None;
            let mut paged = Vec::new();
            for _ in 0..64 {
                let (page, next) = adapter.history_page(&p_multi, "multi", &HistoryQuery { before, limit }).unwrap();
                let (ref_page, ref_next) =
                    reference_history_page(adapter.as_ref(), &p_multi, "multi", &HistoryQuery { before, limit });
                assert_eq!(page, ref_page, "limit={limit} before={before:?} events diverged");
                assert_eq!(next, ref_next, "limit={limit} before={before:?} next_before diverged");
                paged.splice(0..0, page);
                match next {
                    Some(b) => before = Some(b),
                    None => break,
                }
            }
            let by_id = |evs: &[Event]| -> BTreeMap<String, (Option<u64>, Body)> {
                evs.iter().map(|e| (e.id.clone(), (e.pos, e.body.clone()))).collect()
            };
            let deduped = uniflo_core::jsonl::dedupe_events(paged.into_iter().map(Record::Event).collect());
            assert_eq!(deduped.len(), full.len(), "limit={limit} deduped event count mismatch");
            assert_eq!(by_id(&deduped), by_id(&full), "limit={limit} full reconstruction mismatch");
            assert!(
                deduped.iter().any(|e| matches!(&e.body, Body::UserMessage { text, .. } if text == &long_cn)),
                "limit={limit} lost >32KB Chinese text"
            );
        }
        // 4) Rare DB-only usage on an otherwise-empty non-running PLANNER_RESPONSE at offset 0:
        //    `estimate_events` returns `None`, so `history_page` probes it and MUST return
        //    `next_before = Some(first_pos)` instead of dropping the older DB-only usage event.
        let p_dbonly = brain.join("dbonly/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(p_dbonly.parent().unwrap()).unwrap();
        let cdb_dbonly = dir.path().join(".gemini/antigravity-cli/conversations/dbonly.db");
        fs::create_dir_all(cdb_dbonly.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&cdb_dbonly).unwrap();
            conn.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);").unwrap();
            let blob = encode_step_metadata(1026, 250, 75, 10, 500, 20);
            conn.execute("INSERT INTO steps (idx, metadata) VALUES (0, ?1)", [blob]).unwrap();
        }
        let dbonly_body = step_line(0, "PLANNER_RESPONSE", "ERROR", json!({"content": ""}))
            + &step_line(1, "USER_INPUT", "DONE", json!({"content": "after"}));
        fs::write(&p_dbonly, &dbonly_body).unwrap();
        let (p1, next1) = adapter.history_page(&p_dbonly, "dbonly", &HistoryQuery { before: None, limit: 1 }).unwrap();
        let (ref_p1, ref_next1) =
            reference_history_page(adapter.as_ref(), &p_dbonly, "dbonly", &HistoryQuery { before: None, limit: 1 });
        assert_eq!(p1, ref_p1);
        assert_eq!(next1, ref_next1);
        assert!(next1.is_some(), "DB-only usage on empty ERROR planner step must keep next_before=Some");
        let (p2, next2) = adapter.history_page(&p_dbonly, "dbonly", &HistoryQuery { before: next1, limit: 1 }).unwrap();
        assert_eq!(p2.len(), 1);
        assert!(matches!(&p2[0].body, Body::Usage(u) if u.input == 250 && u.cache_write == 10));
        assert_eq!(next2, None);
    }
}

#[cfg(feature = "grok")]
mod grok_tests {
    use serde_json::json;
    use std::fs;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use uniflo_core::{Adapter, HistoryQuery};
    use uniflo_schema::Event;

    static GROK_HOME_LOCK: Mutex<()> = Mutex::new(());

    fn new_grok_adapter(home_dir: &Path) -> Arc<dyn Adapter> {
        let _guard = GROK_HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("UNIFLO_HOME");
        // SAFETY: Serialized by `GROK_HOME_LOCK`; `grok::adapters()` reads `UNIFLO_HOME` once synchronously.
        unsafe {
            std::env::set_var("UNIFLO_HOME", home_dir);
        }
        let adapter = uniflo_adapters::grok::adapters().pop().expect("grok adapter");
        // SAFETY: Paired restoration under `GROK_HOME_LOCK`.
        unsafe {
            match prev {
                Some(v) => std::env::set_var("UNIFLO_HOME", v),
                None => std::env::remove_var("UNIFLO_HOME"),
            }
        }
        adapter
    }

    fn reference_history_page(
        adapter: &dyn Adapter,
        src: &Path,
        session_id: &str,
        q: &HistoryQuery,
    ) -> (Vec<Event>, Option<u64>) {
        let evs = adapter.history(src, session_id, q).unwrap();
        let first = evs.first().and_then(|e| e.pos);
        let more = match first {
            Some(0) | None => false,
            Some(pos) => {
                !adapter.history(src, session_id, &HistoryQuery { before: Some(pos), limit: 1 }).unwrap().is_empty()
            }
        };
        (evs, first.filter(|_| more))
    }

    #[test]
    fn with_sidecars_grok_history_page_preserves_fragment_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = new_grok_adapter(dir.path());
        let sid = "11111111-aaaa-bbbb-cccc-000000000001";
        let p = dir.path().join(format!(".grok/sessions/%2Fw%2Fproj/{sid}/updates.jsonl"));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let upd = |t: i64, update: serde_json::Value| {
            format!(
                "{}\n",
                json!({"timestamp": t, "method": "_x.ai/session/update",
                    "params": {"sessionId": "x", "_meta": {"agentTimestampMs": t * 1000}, "update": update}})
            )
        };
        let mut s = upd(
            1790000000,
            json!({"sessionUpdate":"hook_execution","event_name":"session_start","runs":[{"name":"h","status":"ok"}]}),
        );
        for turn in 0..3u64 {
            let t = 1790000001 + turn as i64 * 100;
            s.push_str(&upd(
                t,
                json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":format!("q{turn} ")},
                    "_meta":{"modelId":"grok-code-fast-1","promptIndex":turn}}),
            ));
            s.push_str(&upd(
                t,
                json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"details"},
                    "_meta":{"modelId":"grok-code-fast-1","promptIndex":turn}}),
            ));
            for k in 0..5 {
                s.push_str(&upd(
                    t + 1,
                    json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":format!("c{turn}-{k} ")}}),
                ));
            }
            if turn < 2 {
                s.push_str(&upd(t + 2, json!({"sessionUpdate":"turn_completed","stop_reason":"end_turn"})));
            }
        }
        fs::write(&p, &s).unwrap();

        let full = adapter.history(&p, sid, &HistoryQuery { before: None, limit: 200 }).unwrap();
        assert!(full.len() >= 6, "expected real decoded Grok events, got {}", full.len());
        for limit in [1usize, 2, 5] {
            let mut before = None;
            let mut paged = Vec::new();
            for _ in 0..32 {
                let (page, next) = adapter.history_page(&p, sid, &HistoryQuery { before, limit }).unwrap();
                let (ref_page, ref_next) =
                    reference_history_page(adapter.as_ref(), &p, sid, &HistoryQuery { before, limit });
                assert_eq!(page, ref_page, "grok limit={limit} before={before:?} events diverged");
                assert_eq!(next, ref_next, "grok limit={limit} before={before:?} next_before diverged");
                paged.splice(0..0, page);
                match next {
                    Some(b) => before = Some(b),
                    None => break,
                }
            }
            assert_eq!(paged.len(), full.len(), "grok limit={limit} total event count diverged");
        }
    }
}

#[cfg(feature = "cursor")]
mod cursor_tests {
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use std::fs;
    use std::path::Path;
    use uniflo_adapters::cursor::CursorAgent;
    use uniflo_core::{Adapter, HistoryQuery};
    use uniflo_schema::Event;

    fn reference_history_page(
        adapter: &dyn Adapter,
        src: &Path,
        session_id: &str,
        q: &HistoryQuery,
    ) -> (Vec<Event>, Option<u64>) {
        let evs = adapter.history(src, session_id, q).unwrap();
        let first = evs.first().and_then(|e| e.pos);
        let more = match first {
            Some(0) | None => false,
            Some(pos) => {
                !adapter.history(src, session_id, &HistoryQuery { before: Some(pos), limit: 1 }).unwrap().is_empty()
            }
        };
        (evs, first.filter(|_| more))
    }

    fn jline(v: Value) -> String {
        format!("{v}\n")
    }

    #[test]
    fn cursor_agent_jsonl_and_ide_history_page_boundaries_and_equivalence() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects");
        let db = dir.path().join("state.vscdb");
        let adapter = CursorAgent::new(projects.clone(), db.clone());

        // 1) JSONL `pos == 0` single event => next_before == None.
        let p0 = projects.join("slug/agent-transcripts/c0/c0.jsonl");
        fs::create_dir_all(p0.parent().unwrap()).unwrap();
        fs::write(&p0, jline(json!({"role":"user","message":{"content":[{"type":"text","text":"hi"}]}}))).unwrap();
        let (evs, next) = adapter.history_page(&p0, "c0", &HistoryQuery { before: None, limit: 5 }).unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].pos, Some(0));
        assert_eq!(next, None);

        // 2) JSONL leading blank/bad/unknown lines before first real message => next_before == None.
        let p_pref = projects.join("slug/agent-transcripts/cpref/cpref.jsonl");
        fs::create_dir_all(p_pref.parent().unwrap()).unwrap();
        let mut pref = String::from("\nnot-json\n{\"role\":\"tool\"}\n");
        pref.push_str(&jline(json!({"role":"user","message":{"content":[{"type":"text","text":"q1"}]}})));
        pref.push_str(&jline(json!({"role":"assistant","message":{"content":[{"type":"text","text":"a1"}]}})));
        fs::write(&p_pref, &pref).unwrap();
        let (evs, next) = adapter.history_page(&p_pref, "cpref", &HistoryQuery { before: None, limit: 10 }).unwrap();
        assert!(evs[0].pos.unwrap() > 0);
        assert_eq!(next, None);

        // 3) JSONL multi-page backward pagination matches reference 100%.
        let p_multi = projects.join("slug/agent-transcripts/cmulti/cmulti.jsonl");
        fs::create_dir_all(p_multi.parent().unwrap()).unwrap();
        let mut body = String::from("\n{\"role\":\"tool\"}\n");
        for i in 0..10 {
            body.push_str(&jline(
                json!({"role":"user","message":{"content":[{"type":"text","text":format!("u{i}")}]}}),
            ));
            body.push_str(&jline(
                json!({"role":"assistant","message":{"content":[{"type":"text","text":format!("a{i}")}]}}),
            ));
        }
        fs::write(&p_multi, &body).unwrap();
        let full = adapter.history(&p_multi, "cmulti", &HistoryQuery { before: None, limit: 200 }).unwrap();
        for limit in [2usize, 5] {
            let mut before = None;
            let mut paged = Vec::new();
            for _ in 0..64 {
                let (page, next) = adapter.history_page(&p_multi, "cmulti", &HistoryQuery { before, limit }).unwrap();
                let (ref_page, ref_next) =
                    reference_history_page(&adapter, &p_multi, "cmulti", &HistoryQuery { before, limit });
                assert_eq!(page, ref_page);
                assert_eq!(next, ref_next);
                paged.splice(0..0, page);
                match next {
                    Some(b) => before = Some(b),
                    None => break,
                }
            }
            assert_eq!(paged, full);
        }

        // 4) IDE SQLite store (`state.vscdb`) multi-page backward pagination matches reference 100%.
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
             CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY, isSubagent INTEGER, value TEXT);",
        )
        .unwrap();
        let mut heads = Vec::new();
        for i in 1..=6 {
            let bid = format!("b{i}");
            let kind = if i % 2 == 1 { 1 } else { 2 };
            heads.push(json!({"bubbleId": bid, "type": kind}));
            let b = if kind == 1 {
                json!({"type": 1, "text": format!("q{i}"), "createdAt": "2026-12-25T05:00:00Z"})
            } else {
                json!({"type": 2, "text": format!("a{i}"), "thinking": {"text": format!("th{i}")}, "createdAt": "2026-12-25T05:00:01Z"})
            };
            conn.execute(
                "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
                rusqlite::params![format!("bubbleId:ide-1:{bid}"), b.to_string()],
            )
            .unwrap();
        }
        let composer = json!({
            "composerId": "ide-1",
            "name": "IDE Chat",
            "createdAt": 1790000000000i64,
            "fullConversationHeadersOnly": heads
        });
        conn.execute(
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            rusqlite::params!["composerData:ide-1", composer.to_string()],
        )
        .unwrap();
        drop(conn);

        for limit in [2usize, 4, 20] {
            let mut before = None;
            let mut steps = 0;
            loop {
                steps += 1;
                assert!(steps < 32, "IDE pagination did not terminate");
                let (page, next) = adapter.history_page(&db, "ide-1", &HistoryQuery { before, limit }).unwrap();
                let (ref_page, ref_next) =
                    reference_history_page(&adapter, &db, "ide-1", &HistoryQuery { before, limit });
                assert_eq!(page, ref_page, "IDE limit={limit} before={before:?} events diverged");
                assert_eq!(next, ref_next, "IDE limit={limit} before={before:?} next_before diverged");
                match next {
                    Some(b) => before = Some(b),
                    None => break,
                }
            }
        }
    }
}

#[cfg(feature = "openclaw")]
mod openclaw_tests {
    use rusqlite::Connection;
    use serde_json::{Value, json};
    use std::fs;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use uniflo_core::{Adapter, HistoryQuery};
    use uniflo_schema::Event;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn new_openclaw_adapter(state_dir: &Path) -> Arc<dyn Adapter> {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_home = std::env::var_os("UNIFLO_HOME");
        let prev_state = std::env::var_os("OPENCLAW_STATE_DIR");
        // SAFETY: Serialized by `ENV_LOCK`; `openclaw::adapters()` reads env vars once synchronously.
        unsafe {
            std::env::set_var("UNIFLO_HOME", state_dir);
            std::env::set_var("OPENCLAW_STATE_DIR", state_dir);
        }
        let adapter = uniflo_adapters::openclaw::adapters().pop().expect("openclaw adapter");
        // SAFETY: Paired restoration under `ENV_LOCK`.
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("UNIFLO_HOME", v),
                None => std::env::remove_var("UNIFLO_HOME"),
            }
            match prev_state {
                Some(v) => std::env::set_var("OPENCLAW_STATE_DIR", v),
                None => std::env::remove_var("OPENCLAW_STATE_DIR"),
            }
        }
        adapter
    }

    fn reference_history_page(
        adapter: &dyn Adapter,
        src: &Path,
        session_id: &str,
        q: &HistoryQuery,
    ) -> (Vec<Event>, Option<u64>) {
        let evs = adapter.history(src, session_id, q).unwrap();
        let first = evs.first().and_then(|e| e.pos);
        let more = match first {
            Some(0) | None => false,
            Some(pos) => {
                !adapter.history(src, session_id, &HistoryQuery { before: Some(pos), limit: 1 }).unwrap().is_empty()
            }
        };
        (evs, first.filter(|_| more))
    }

    fn pi_msg(id: &str, role: &str, text: &str) -> Value {
        let mut msg = json!({"role": role, "content": [{"type": "text", "text": text}]});
        if role == "assistant" {
            msg.as_object_mut().unwrap().insert("stopReason".into(), json!("stop"));
        }
        json!({"type": "message", "id": id, "timestamp": "2026-12-25T05:00:00Z", "message": msg})
    }

    #[test]
    fn openclaw_legacy_jsonl_and_sqlite_history_page_boundaries_and_equivalence() {
        let dir = tempfile::tempdir().unwrap();
        let agents = dir.path().join("agents");
        fs::create_dir_all(&agents).unwrap();
        let adapter = new_openclaw_adapter(dir.path());

        // 1) Legacy JSONL `pos == 0` single message => next_before == None.
        let p0 = agents.join("ops/sessions/L0.jsonl");
        fs::create_dir_all(p0.parent().unwrap()).unwrap();
        fs::write(&p0, format!("{}\n", pi_msg("u0", "user", "only"))).unwrap();
        let (evs, next) = adapter.history_page(&p0, "L0", &HistoryQuery { before: None, limit: 10 }).unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].pos, Some(0));
        assert_eq!(next, None);

        // 2) Legacy JSONL leading session meta + blank + bad JSON before first message => next_before == None.
        let p_pref = agents.join("ops/sessions/Lpref.jsonl");
        let mut pref = format!(
            "{}\n\nnot-json\n",
            json!({"type": "session", "version": 3, "id": "Lpref", "timestamp": "2026-12-25T05:00:00Z", "cwd": "/w"})
        );
        pref.push_str(&format!("{}\n", pi_msg("u1", "user", "q1")));
        pref.push_str(&format!("{}\n", pi_msg("a1", "assistant", "a1")));
        fs::write(&p_pref, &pref).unwrap();
        let (evs, next) = adapter.history_page(&p_pref, "Lpref", &HistoryQuery { before: None, limit: 10 }).unwrap();
        assert!(evs[0].pos.unwrap() > 0);
        assert_eq!(next, None);

        // 3) Legacy JSONL multi-page backward pagination matches reference 100%.
        let p_multi = agents.join("ops/sessions/Lmulti.jsonl");
        let mut body = format!(
            "{}\n\n",
            json!({"type": "session", "version": 3, "id": "Lmulti", "timestamp": "2026-12-25T05:00:00Z", "cwd": "/w"})
        );
        for i in 0..8 {
            body.push_str(&format!("{}\n", pi_msg(&format!("u{i}"), "user", &format!("q{i}"))));
            body.push_str(&format!("{}\n", pi_msg(&format!("a{i}"), "assistant", &format!("a{i}"))));
        }
        fs::write(&p_multi, &body).unwrap();
        let full = adapter.history(&p_multi, "Lmulti", &HistoryQuery { before: None, limit: 200 }).unwrap();
        for limit in [2usize, 5] {
            let mut before = None;
            let mut paged = Vec::new();
            for _ in 0..64 {
                let (page, next) = adapter.history_page(&p_multi, "Lmulti", &HistoryQuery { before, limit }).unwrap();
                let (ref_page, ref_next) =
                    reference_history_page(adapter.as_ref(), &p_multi, "Lmulti", &HistoryQuery { before, limit });
                assert_eq!(page, ref_page);
                assert_eq!(next, ref_next);
                paged.splice(0..0, page);
                match next {
                    Some(b) => before = Some(b),
                    None => break,
                }
            }
            assert_eq!(paged, full);
        }

        // 4) SQLite store (`openclaw-agent.sqlite`) with leading session meta at seq=1 + multi-page.
        let db = agents.join("main/agent/openclaw-agent.sqlite");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_windows (session_id TEXT PRIMARY KEY, session_key TEXT, spawned_by TEXT, created_at INTEGER,
                updated_at INTEGER, transcript_updated_at INTEGER, started_at INTEGER, model TEXT, channel TEXT, display_name TEXT);
             CREATE TABLE transcript_events (session_id TEXT, seq INTEGER, event_json TEXT, created_at INTEGER,
                PRIMARY KEY (session_id, seq));
             CREATE TABLE session_transcript_active_events (session_id TEXT, event_seq INTEGER, active_position INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_windows VALUES ('s1','agent:main:main',NULL,1790000000000,1790000100000,1790000100000,1790000000000,'claude-opus-4.1','cli',NULL)",
            [],
        )
        .unwrap();
        let put = |seq: i64, v: Value| {
            conn.execute(
                "INSERT INTO transcript_events VALUES ('s1', ?1, ?2, 1790000000)",
                rusqlite::params![seq, v.to_string()],
            )
            .unwrap();
        };
        put(1, json!({"type": "session", "version": 3, "id": "s1", "timestamp": "2026-12-25T05:00:00Z", "cwd": "/w"}));
        let mut active = Vec::new();
        for seq in 2..=9 {
            let role = if seq % 2 == 0 { "user" } else { "assistant" };
            put(seq, pi_msg(&format!("m{seq}"), role, &format!("msg-{seq}")));
            active.push(seq);
        }
        for (pos, seq) in active.iter().enumerate() {
            conn.execute(
                "INSERT INTO session_transcript_active_events VALUES ('s1', ?1, ?2)",
                rusqlite::params![seq, pos as i64],
            )
            .unwrap();
        }
        drop(conn);

        for limit in [2usize, 4, 20] {
            let mut before = None;
            let mut steps = 0;
            loop {
                steps += 1;
                assert!(steps < 32, "OpenClaw DB pagination did not terminate");
                let (page, next) = adapter.history_page(&db, "s1", &HistoryQuery { before, limit }).unwrap();
                let (ref_page, ref_next) =
                    reference_history_page(adapter.as_ref(), &db, "s1", &HistoryQuery { before, limit });
                assert_eq!(page, ref_page, "DB limit={limit} before={before:?} events diverged");
                assert_eq!(next, ref_next, "DB limit={limit} before={before:?} next_before diverged");
                match next {
                    Some(b) => before = Some(b),
                    None => break,
                }
            }
        }
    }
}

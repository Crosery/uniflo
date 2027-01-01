//! CodeBuddy Code (Tencent) transcripts: the WorkBuddy kernel, decoded by
//! [`crate::workbuddy::WorkBuddy`].
//!
//! Layout: `$CODEBUDDY_CONFIG_DIR` (when it holds `projects/`) or `~/.codebuddy`, then
//! `projects/<cwd-slug>/<session>.jsonl`, sub-agents under `<session>/subagents/agent-*.jsonl`.
//! Usage comes from `providerData.rawUsage` (OpenAI completions shape, cache inside the
//! prompt count) when the record has no `providerData.usage`.

use crate::workbuddy::WorkBuddy;
use std::sync::Arc;
use uniflo_core::util::{env_dir, home};
use uniflo_core::{Adapter, HarnessInfo, JsonlAdapter};

pub fn adapters() -> Vec<Arc<dyn Adapter>> {
    let base = env_dir("CODEBUDDY_CONFIG_DIR")
        .filter(|p| p.join("projects").is_dir())
        .unwrap_or_else(|| home().join(".codebuddy"));
    vec![Arc::new(JsonlAdapter::new(codebuddy(&base)))]
}

fn codebuddy(base: &std::path::Path) -> WorkBuddy {
    WorkBuddy::new(HarnessInfo { id: "codebuddy", name: "CodeBuddy" }, base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::testkit::{Fixture, kinds};
    use serde_json::{Value, json};
    use uniflo_core::{LineDecoder, SourceId};
    use uniflo_schema::{Body, Status};

    fn rec(id: &str, extra: Value) -> String {
        let mut o = json!({"id":id,"timestamp":1790942400000i64,"cwd":"/w/cb","sessionId":"cb1"});
        o.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        format!("{o}\n")
    }

    #[test]
    fn turn_titles_raw_usage_and_subagent() {
        let fx = Fixture::new();
        let a = JsonlAdapter::new(codebuddy(fx.root()));
        let raw = json!({"prompt_tokens":1000,"completion_tokens":60,"total_tokens":1060,
            "prompt_tokens_details":{"cached_tokens":700},"completion_tokens_details":{"reasoning_tokens":25}});
        let mut s =
            rec("u1", json!({"type":"message","role":"user","content":[{"type":"input_text","text":"refactor"}]}));
        s += &rec("r1", json!({"type":"reasoning","rawContent":[{"type":"reasoning_text","text":"plan"}]}));
        s += &rec(
            "f1",
            json!({"type":"function_call","callId":"c1","name":"Read","arguments":"{\"path\":\"a.rs\"}",
                "providerData":{"requestModelName":"hunyuan-t1","rawUsage":raw}}),
        );
        s += &rec(
            "f1r",
            json!({"type":"function_call_result","callId":"c1","name":"Read","status":"completed","output":{"type":"text","text":"fn a"}}),
        );
        s += &rec("t1", json!({"type":"topic","topic":"Refactoring"}));
        s += &rec("t2", json!({"type":"ai-title","aiTitle":"Refactor a.rs"}));
        s += &rec("t3", json!({"type":"custom-title","customTitle":"My refactor"}));
        s += &rec("t4", json!({"type":"ai-title","aiTitle":"(No content)"}));
        s += &rec(
            "a1",
            json!({"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done"}],
                "providerData":{"requestModelName":"hunyuan-t1"}}),
        );
        s += &rec("m1", json!({"type":"turn-metrics","durationMs":10}));
        let p = fx.write("projects/-w-cb/cb1.jsonl", &s);
        let r = fx.index(&a, &p);
        assert_eq!(
            kinds(&r.events),
            ["user_message", "reasoning", "tool_call", "usage", "tool_result", "assistant_message", "turn_end"]
        );
        assert_eq!(r.meta.title.as_deref(), Some("My refactor"));
        assert!(matches!(&r.events[3].body, Body::Usage(u)
            if (u.input, u.cache_read, u.output, u.reasoning) == (300, 700, 60, 25) && u.model.as_deref() == Some("hunyuan-t1")));
        assert_eq!(r.status(), Status::Idle);
        assert_eq!(r.meta.cwd.as_deref(), Some("/w/cb"));
        assert_eq!(r.meta.model.as_deref(), Some("hunyuan-t1"));
        assert!(r.unknown.is_empty(), "{:?}", r.unknown);

        let sub = fx.write(
            "projects/-w-cb/cb1/subagents/agent-x1.jsonl",
            &rec("s1", json!({"type":"message","role":"user","content":"sub"})),
        );
        assert_eq!(a.decoder.identify(&sub), Some(SourceId { id: "agent-x1".into(), parent: Some("cb1".into()) }));
        assert_eq!(fx.index(&a, &sub).meta.parent.as_deref(), Some("cb1"));
        assert_eq!(uniflo_core::Adapter::info(&a).id, "codebuddy");
    }

    #[test]
    fn workflow_log_does_not_fabricate_conversation_events() {
        let fx = Fixture::new();
        let a = JsonlAdapter::new(codebuddy(fx.root()));
        let records = [
            json!({"type":"run_started","runId":"r","name":"workflow","contentHash":"h","startedAt":1,"cwd":"/w"}),
            json!({"type":"agent_started","runId":"r","key":"a","phase":"p","prevKey":"","label":"test","startedAt":2}),
            json!({"type":"agent_finished","runId":"r","key":"a","sessionId":"s","tokens":8,"result":"ok","endedAt":3}),
            json!({"type":"run_finished","runId":"r","status":"completed","output":{"test":"ok"},"endedAt":4}),
            json!({"type":"agent_finished","runId":"q","key":"b","error":"stopped","endedAt":5}),
            json!({"type":"run_finished","runId":"q","status":"failed","error":"stopped","endedAt":6}),
        ];
        let s: String = records.iter().map(|v| format!("{v}\n")).collect();
        let p = fx.write("projects/-w-cb/log.jsonl", &s);
        let batch = a.read(&p, None).unwrap().batch;
        assert!(batch.unknown.is_empty(), "{:?}", batch.unknown);
        assert!(batch.items.is_empty());
        fx.append(&p, &rec("x", json!({"type":"agent_finished","runId":"q","key":"b","endedAt":6})));
        fx.append(&p, &rec("y", json!({"type":"run_finishing","runId":"q"})));
        assert_eq!(a.read(&p, None).unwrap().batch.unknown, ["type=agent_finished", "type=run_finishing"]);
    }

    #[test]
    fn workflow_journal_has_no_parent_cleanup_or_cwd_session() {
        let fx = Fixture::new();
        let a = JsonlAdapter::new(codebuddy(fx.root()));
        let mut s =
            rec("a", json!({"type":"agent_started","runId":"r","key":"test","label":"x","phase":"p","startedAt":1}));
        s += &rec("b", json!({"type":"run_finished","runId":"r","status":"future","endedAt":2}));
        s += &rec("c", json!({"type":"future"}));
        s += &rec("d", json!({"type":"message","role":"user","content":"not a conversation"}));
        s += &rec("e", json!({"type":"topic","topic":"not a title"}));
        let p = fx.write("projects/-w-cb/cb1/subagents/workflows/w1/journal.jsonl", &s);
        assert!(a.decoder.is_source(&p));
        assert_eq!(a.decoder.identify(&p).unwrap().parent, None);
        assert!(a.decoder.cleanup_targets(&p).is_none());
        let batch = a.read(&p, None).unwrap().batch;
        assert!(batch.items.is_empty());
        assert_eq!(batch.unknown, ["type=run_finished", "type=future", "type=message", "type=topic"]);

        let wb = WorkBuddy::new(HarnessInfo { id: "workbuddy", name: "WorkBuddy" }, fx.root());
        let other = fx.write("projects/-w-cb/cb1/subagents/workflows/w1/agent-x.jsonl", "");
        let near = fx.write("projects/-w-cb/cb1/subagents/other/w1/journal.jsonl", "");
        for (decoder, path) in [(&wb, &p), (&a.decoder, &other), (&a.decoder, &near)] {
            assert_eq!(decoder.identify(path).unwrap().parent.as_deref(), Some("cb1"));
            assert!(decoder.cleanup_targets(path).is_some());
        }
    }

    fn ptc_in(container: &str, id: &str, event: &str, data: Value) -> String {
        rec(
            id,
            json!({"type":"ptc-execution","event":event,"data":data,
            "replOrigin":{"containerToolCallId":container},"source":{"messageEntryId":"f"}}),
        )
    }

    fn ptc(id: &str, event: &str, data: Value) -> String {
        ptc_in("outer", id, event, data)
    }

    #[test]
    fn ptc_ids_scope_repeated_inner_ids_and_separators_to_their_containers() {
        let fx = Fixture::new();
        let mut s = String::new();
        for (i, (outer, inner)) in [("one", "x"), ("one:two", "x"), ("one", "two:x")].into_iter().enumerate() {
            s += &ptc_in(outer, &format!("c{i}"), "tool/call", json!({"callId":inner,"name":"Read","input":{}}));
            s += &ptc_in(
                outer,
                &format!("r{i}"),
                "tool/result",
                json!({"callId":inner,"name":"Read",
                "status":"succeeded","output":{"value":{"content":"ok"}}}),
            );
        }
        let p = fx.write("projects/-w-cb/cb1.jsonl", &s);
        let r = fx.index(&JsonlAdapter::new(codebuddy(fx.root())), &p);
        assert_eq!(r.events.len(), 6);
        let mut seen = std::collections::HashSet::new();
        for pair in r.events.as_chunks::<2>().0 {
            let Body::ToolCall { call_id, .. } = &pair[0].body else { panic!() };
            let Body::ToolResult { call_id: other, .. } = &pair[1].body else { panic!() };
            assert_eq!(call_id, other);
            assert!(seen.insert(call_id));
        }
    }

    #[test]
    fn ptc_output_blocks_do_not_serialize_nested_references() {
        let fx = Fixture::new();
        let mut s = String::new();
        for (i, content) in [
            json!(["first",{"type":"text","text":"second"},{"type":"image","data":"hidden"}]),
            json!([{"content":{"ref":{"key":"hidden"}}}]),
            json!([{"type":"text","text":{"ref":"hidden"}}]),
            json!([{"type":"future","text":"hidden"}]),
        ]
        .into_iter()
        .enumerate()
        {
            s += &ptc(
                &format!("r{i}"),
                "tool/result",
                json!({"callId":"n","name":"Read",
                "status":"succeeded","output":{"value":{"content":content}}}),
            );
        }
        let p = fx.write("projects/-w-cb/cb1.jsonl", &s);
        let r = fx.index(&JsonlAdapter::new(codebuddy(fx.root())), &p);
        assert_eq!(kinds(&r.events), ["tool_result"]);
        assert!(matches!(&r.events[0].body, Body::ToolResult { output, .. } if output == "first\nsecond\n[image]"));
        assert_eq!(r.unknown, ["type=ptc-execution"; 3]);
    }

    #[test]
    fn ptc_nested_tools_keep_their_own_ids_and_do_not_repeat_usage() {
        let fx = Fixture::new();
        let mut s = ptc("n", "tool/call", json!({"callId":"inner","name":"Read","input":{"x":1},"requestedAt":1}));
        s += &rec(
            "f",
            json!({"type":"function_call","callId":"outer","name":"Runner","arguments":"{}",
            "providerData":{"rawUsage":{"prompt_tokens":10,"completion_tokens":2}}}),
        );
        s += &ptc(
            "r",
            "tool/result",
            json!({"callId":"inner","name":"Read","status":"succeeded",
            "errorCode":"none","output":{"value":{"content":["first","second"]}}}),
        );
        s += &rec("fr", json!({"type":"function_call_result","callId":"outer","name":"Runner","output":"ok"}));
        s += &ptc("g", "recording/gap", json!({"omittedCount":3,"reason":"limit"}));
        s += &rec("a", json!({"type":"message","role":"assistant","status":"completed","content":"done"}));
        s += &rec(
            "c",
            json!({"type":"context-usage","parentId":"a","contextTokens":12,
            "usageByCategory":{"conversation":12}}),
        );
        let p = fx.write("projects/-w-cb/cb1.jsonl", &s);
        let r = fx.index(&JsonlAdapter::new(codebuddy(fx.root())), &p);
        assert!(r.unknown.is_empty(), "{:?}", r.unknown);
        assert_eq!(
            kinds(&r.events),
            [
                "tool_call",
                "tool_call",
                "usage",
                "tool_result",
                "tool_result",
                "system",
                "assistant_message",
                "turn_end"
            ]
        );
        assert!(matches!(&r.events[0].body, Body::ToolCall { call_id, name, input }
            if call_id == "ptc:5:outer:inner" && name == "Read" && input["x"] == 1));
        assert!(matches!(&r.events[3].body, Body::ToolResult { call_id, output, is_error: false, .. }
            if call_id == "ptc:5:outer:inner" && output == "first\nsecond"));
        assert!(matches!(&r.events[5].body, Body::System { subtype, text }
            if subtype == "recording/gap" && text.contains('3')));
        assert_eq!(r.status(), Status::Idle);
    }

    #[test]
    fn ptc_result_decodes_across_summary_gap_and_history_page() {
        use uniflo_core::HistoryQuery;
        let fx = Fixture::new();
        let a = JsonlAdapter::new(codebuddy(fx.root()));
        let padding = rec("m", json!({"type":"session-meta","pad":".".repeat(300_000)}));
        let mut s = rec("u", json!({"type":"message","role":"user","content":"go"}));
        s += &padding;
        s += &ptc("n", "tool/call", json!({"callId":"child","name":"Read","input":{},"requestedAt":1}));
        s += &padding;
        s += &ptc(
            "r",
            "tool/result",
            json!({"callId":"child","name":"Read","status":"failed",
            "error":{"message":"not found"},"output":{"ref":{"key":"unread","bytes":120}}}),
        );
        let p = fx.write("projects/-w-cb/cb1.jsonl", &s);
        let r = fx.index(&a, &p);
        assert_eq!(kinds(&r.events), ["user_message", "tool_result"]);
        assert!(matches!(&r.events[1].body, Body::ToolResult { call_id, output, is_error: true, .. }
            if call_id == "ptc:5:outer:child" && output.contains("not found") && !output.contains("unread")));
        let (last, before) = a.history_page(&p, "cb1", &HistoryQuery { before: None, limit: 1 }).unwrap();
        assert_eq!(last, r.events[1..]);
        let older = a.history(&p, "cb1", &HistoryQuery { before, limit: 1 }).unwrap();
        assert!(matches!(&older[0].body, Body::ToolCall { call_id, .. } if call_id == "ptc:5:outer:child"));
    }

    #[test]
    fn ptc_unknown_variants_and_malformed_payloads_stay_visible() {
        let fx = Fixture::new();
        let mut s = ptc(
            "r",
            "tool/result",
            json!({"callId":"n","name":"Read","status":"succeeded",
            "output":{"ref":{"key":"unread","bytes":100}}}),
        );
        s += &ptc("x", "tool/call", json!({"name":"Read","input":{}}));
        s += &ptc("y", "tool/result", json!({"callId":"n","name":"Read","status":"future","output":{}}));
        s += &ptc("z", "tool/retry", json!({"callId":"n","name":"Read","input":{}}));
        s += &ptc("w", "recording/gap", json!({"omittedCount":"two"}));
        s += &ptc("q", "tool/call", json!({"callId":"outer","name":"Runner","input":{}}));
        let p = fx.write("projects/-w-cb/cb1.jsonl", &s);
        let r = fx.index(&JsonlAdapter::new(codebuddy(fx.root())), &p);
        assert_eq!(kinds(&r.events), ["tool_result"]);
        assert!(matches!(&r.events[0].body, Body::ToolResult { output, is_error: false, .. }
            if !output.is_empty() && !output.contains("unread")));
        assert_eq!(r.unknown, ["type=ptc-execution"; 5]);
    }

    #[test]
    fn placeholder_ai_title_falls_back_to_topic() {
        let fx = Fixture::new();
        let a = JsonlAdapter::new(codebuddy(fx.root()));
        let mut s = rec("u1", json!({"type":"message","role":"user","content":"hi"}));
        s += &rec("t1", json!({"type":"topic","topic":"Greeting"}));
        s += &rec("t2", json!({"type":"ai-title","aiTitle":"/compact"}));
        let p = fx.write("projects/-w-cb/cb2.jsonl", &s);
        assert_eq!(fx.index(&a, &p).meta.title.as_deref(), Some("Greeting"));
    }
}

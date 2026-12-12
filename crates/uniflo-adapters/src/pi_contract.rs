//! The same message envelope has distinct accounting and completion rules.
use crate::common::testkit::{Fixture, kinds};
use crate::{pi, prime};
use serde_json::json;
use uniflo_schema::Body;

#[test]
fn distinct_pi_and_prime_message_rules() {
    let fx = Fixture::new();
    let mut lines = String::new();
    for (id, message) in [
        json!({"role":"user","content":["one",null,{"text":"two"},{"type":"tool_result","tool_use_id":"x","content":"ok"},{"content":[{"text":"three"}]},{"type":"image"}]}),
        json!({"role":"assistant","content":[{"type":"text","text":"answer"}],"usage":{"inputTokens":7,"output":2,"reasoning":5}}),
        json!({"role":"assistant","content":[],"stopReason":"aborted","errorMessage":"cancelled"}),
    ].into_iter().enumerate() {
        lines += &format!("{}\n", json!({"type":"message","id":id.to_string(),"message":message}));
    }
    let path = fx.write("sessions/test.jsonl", &lines);
    let pi = fx.index(&pi::pi(), &path);
    let prime = fx.index(&prime::prime(), &path);
    for (r, counts, reason) in [(&pi, (7, 7, 5), Some("stop")), (&prime, (0, 2, 0), None)] {
        assert_eq!(&kinds(&r.events)[..5], &["tool_result", "user_message", "assistant_message", "usage", "turn_end"]);
        assert!(matches!(&r.events[1].body, Body::UserMessage {text, ..} if text == "one\ntwo\nthree\n[image]"));
        assert!(matches!(&r.events[3].body, Body::Usage(u) if (u.input,u.output,u.reasoning)==counts));
        assert!(matches!(&r.events[4].body, Body::TurnEnd {reason: actual} if actual.as_deref()==reason));
    }
    assert_eq!(&kinds(&pi.events)[5..], &["system", "turn_end"]);
    assert_eq!(prime.events.len(), 5);
}

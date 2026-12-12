//! Compare indexed child placement with a literal scan over the source order.
use uniflo_core::trajectory::link_children;
use uniflo_schema::{Session, SessionTrajectory, TrajectoryItem, TrajectoryStep, TrajectoryTurn};

fn child(i: usize, ts: i64, parent: Option<String>) -> Session {
    serde_json::from_value(serde_json::json!({
        "key":format!("t:{i}"), "harness":"t", "source":"fixture", "id":i.to_string(),
        "updated_at":ts, "status":"idle", "status_since":0, "parent_call":parent,
    }))
    .unwrap()
}

fn call(i: usize, ts: i64, id: String, agent: bool) -> TrajectoryItem {
    TrajectoryItem::Tool {
        event: i.to_string(),
        ts,
        name: if agent { "Agent" } else { "Read" }.into(),
        call_id: id,
        input_preview: String::new(),
        ended_at: None,
        is_error: None,
        output_preview: None,
        running: true,
        children: vec![],
    }
}

#[test]
fn unsorted_overlapping_steps_and_explicit_claims_match_source_order() {
    let mut state = 1_u64;
    let mut pick = |n| {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        (state >> 32) as usize % n
    };
    for case in 0..1000 {
        let mut t = SessionTrajectory::default();
        let mut calls = Vec::new();
        let mut steps = Vec::new();
        for _ in 0..pick(5) {
            let mut turn = TrajectoryTurn::default();
            for _ in 0..pick(10) {
                let (start, end) = (pick(15) as i64, pick(15) as i64);
                let index = steps.len() as u32 + 1;
                steps.push((start, end, index));
                let mut step = TrajectoryStep { started_at: start, ts: end, index, ..Default::default() };
                for _ in 0..pick(4) {
                    let (ts, id, agent) = (pick(13) as i64, pick(10).to_string(), pick(2) == 0);
                    step.items.push(call(calls.len(), ts, id.clone(), agent));
                    calls.push((ts, id, agent, Some(index)));
                }
                turn.steps.push(step);
            }
            let ts = pick(12) as i64;
            turn.items.push(call(calls.len(), ts, "tail".into(), true));
            calls.push((ts, "tail".to_owned(), true, None));
            t.turns.push(turn);
        }
        let mut kids = (0..pick(30))
            .map(|i| {
                let parent = match pick(4) {
                    0 => Some(pick(12).to_string()),
                    1 => Some("tail".into()),
                    _ => None,
                };
                child(i, pick(18) as i64, parent)
            })
            .collect::<Vec<_>>();
        link_children(&mut t, &kids);
        kids.sort_by_key(|k| (k.updated_at, k.key.clone()));
        let explicit = |k: &Session| calls.iter().position(|c| Some(&c.1) == k.parent_call.as_ref());
        let mut claimed = kids.iter().filter_map(explicit).collect::<Vec<_>>();
        let mut expected = vec![Vec::new(); calls.len()];
        assert_eq!(t.children.len(), kids.len());
        for (k, got) in kids.iter().zip(&t.children) {
            let ts = k.updated_at;
            let chosen = if k.parent_call.is_some() {
                explicit(k)
            } else {
                calls
                    .iter()
                    .enumerate()
                    .filter(|(i, c)| c.2 && c.0 <= ts && !claimed.contains(i))
                    .max_by_key(|(i, c)| (c.0, *i))
                    .map(|(i, _)| i)
            };
            let (call, step) = match chosen {
                Some(i) => {
                    claimed.push(i);
                    expected[i].push(k.key.clone());
                    (Some(calls[i].1.clone()), calls[i].3)
                }
                None => (
                    None,
                    steps
                        .iter()
                        .find(|s| s.0 <= ts && ts <= s.1)
                        .or_else(|| steps.iter().rfind(|s| s.0 <= ts))
                        .map(|s| s.2),
                ),
            };
            assert_eq!((&got.key, &got.call_id, got.step), (&k.key, &call, step), "case {case}");
        }
        let actual = t
            .turns
            .iter()
            .flat_map(|turn| turn.steps.iter().flat_map(|s| &s.items).chain(&turn.items))
            .map(|item| match item {
                TrajectoryItem::Tool { children, .. } => children.clone(),
                _ => unreachable!(),
            })
            .collect::<Vec<_>>();
        assert_eq!(actual, expected, "case {case}");
    }
}

#[test]
fn empty_children_clear_previous_summary_and_many_ties_match_in_reverse_order() {
    const N: usize = 16384;
    let mut t = SessionTrajectory {
        turns: vec![TrajectoryTurn {
            items: (0..N).map(|i| call(i, i64::MAX, i.to_string(), true)).collect(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let kids = (0..N).map(|i| child(i, i64::MAX, None)).collect::<Vec<_>>();
    link_children(&mut t, &kids);
    assert_eq!(t.children.len(), N);
    for (i, k) in t.children.iter().enumerate() {
        assert_eq!(k.call_id, Some((N - 1 - i).to_string()));
    }
    link_children(&mut t, &[]);
    assert!(t.children.is_empty());
}

//! Release benchmark for two public report paths. Fixture construction, serialization and
//! instrumentation are outside latency samples. `dump` produces the entire wire result.
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Instant;
use uniflo_core::Record;
use uniflo_core::pricing::Pricing;
use uniflo_core::trajectory::link_children;
use uniflo_core::usage::report::{GroupBy, Query, report};
use uniflo_core::usage::tz::Tz;
use uniflo_core::usage::{Ledger, Names, SourceLedger, UsageIndex};
use uniflo_schema::{Body, Event, Session, SessionTrajectory, TrajectoryItem, TrajectoryStep, TrajectoryTurn, Usage};

struct Count;
#[global_allocator]
static ALLOC: Count = Count;
static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

fn note(size: usize) {
    if COUNTING.load(Relaxed) {
        ALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(size as u64, Relaxed);
    }
}

// Forward every operation to System with the original pointer and layout.
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(l.size());
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        note(n);
        unsafe { System.realloc(p, l, n) }
    }
}

fn session(i: usize) -> Session {
    serde_json::from_value(serde_json::json!({"key":format!("test:{i}"),"id":i.to_string(),"harness":"test","source":"synthetic","updated_at": i as i64,"status":"idle","status_since":0})).unwrap()
}

fn measure<I, O: serde::Serialize>(
    mode: &str,
    count: usize,
    mut setup: impl FnMut() -> I,
    mut run: impl FnMut(I) -> O,
) {
    if mode == "dump" {
        serde_json::to_writer(std::io::stdout().lock(), &run(setup())).unwrap();
        return;
    }
    for _ in 0..3 {
        black_box(run(setup()));
    }
    let input = setup();
    COUNTING.store(true, Relaxed);
    let output = run(input);
    COUNTING.store(false, Relaxed);
    drop(black_box(output));
    let mut ns = Vec::with_capacity(count);
    for _ in 0..count {
        let input = setup();
        let start = Instant::now();
        let out = black_box(run(black_box(input)));
        ns.push(start.elapsed().as_nanos());
        drop(out);
    }
    ns.sort_unstable();
    let p = |q: usize| ns[(count * q).div_ceil(100) - 1];
    println!(
        "{}",
        serde_json::json!({"samples":count,"p50_ns":p(50),"p90_ns":p(90),"p99_ns":p(99),"calls_per_sec":1e9*count as f64/ns.iter().sum::<u128>() as f64,"allocations":ALLOCS.load(Relaxed),"requested_bytes":BYTES.load(Relaxed)})
    );
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).take_while(|s| s != "--bench").collect();
    if args.is_empty() {
        return;
    }
    let case = &*args[0];
    let n: usize = args[1].parse().unwrap();
    let mode = args.get(2).map_or("time", String::as_str);
    let count = args.get(3).map_or(101, |s| s.parse::<usize>().unwrap()).max(1);
    if case.starts_with("usage-") {
        let price = Pricing::new(None).current();
        let sessions: Vec<_> = (0..n).map(session).collect();
        let mut source = SourceLedger::queued(0, "test".into());
        let mut names = Names::default();
        for (i, s) in sessions.iter().enumerate() {
            let mut ledger = Ledger::default();
            for j in 0..5 {
                let model = if (i + j) % 2 == 0 { "synthetic-alpha" } else { "synthetic-beta" };
                let ts = 1_700_000_000_000 + ((i * 17 + j * 61) % 1000) as i64 * 3_600_000;
                let body = if j == 0 {
                    Body::UserMessage { text: "prompt".into(), synthetic: false }
                } else {
                    Body::Usage(Usage {
                        model: Some(model.into()),
                        input: ((i * 13 + j * 37) % 131) as u64,
                        output: j as u64,
                        cost_usd: (i % 3 != 0).then_some((i % 23 + 1) as f64 / 7.0),
                        ..Default::default()
                    })
                };
                ledger.apply(
                    &Record::Event(Event {
                        id: j.to_string(),
                        session: s.key.clone(),
                        ts,
                        pos: None,
                        partial: false,
                        truncated: false,
                        body,
                    }),
                    &mut names,
                    &price,
                );
            }
            source.ledgers.insert(s.key.clone(), ledger);
        }
        let mut index = UsageIndex::default();
        index.put_source("synthetic".into(), source);
        let refs: Vec<_> = sessions.iter().collect();
        let group_by = GroupBy::parse(case.strip_prefix("usage-").unwrap()).unwrap();
        let q = Query { group_by, limit: Some(10), tz: Tz::Fixed(0), ..Default::default() };
        measure(mode, count, || (), |()| report(&index, &refs, &q, &price, 1_800_000_000_000));
    } else {
        let mut t = SessionTrajectory::default();
        let mut kids = Vec::new();
        let steps = (0..n)
            .map(|i| {
                let ts = 20 * (i as i64 / 2);
                if case == "trajectory-fan" || case == "trajectory-mixed" && i % 16 == 0 {
                    let mut k = session(i);
                    k.updated_at = ts + 2;
                    k.parent_call = match i % 5 {
                        0 => Some(format!("call-{i}")),
                        1 => Some("missing".into()),
                        _ => None,
                    };
                    kids.push(k);
                }
                TrajectoryStep {
                    index: i as u32 + 1,
                    started_at: ts,
                    ts: ts + 4,
                    items: vec![TrajectoryItem::Tool {
                        event: i.to_string(),
                        ts,
                        name: if i % 7 == 0 { "Read" } else { "Agent" }.into(),
                        call_id: format!("call-{i}"),
                        input_preview: String::new(),
                        ended_at: None,
                        is_error: None,
                        output_preview: None,
                        running: true,
                        children: vec![],
                    }],
                    ..Default::default()
                }
            })
            .collect();
        t.turns.push(TrajectoryTurn { steps, ..Default::default() });
        assert!(matches!(case, "trajectory-fan" | "trajectory-mixed" | "trajectory-leaf"));
        measure(
            mode,
            count,
            || t.clone(),
            |mut input| {
                link_children(&mut input, &kids);
                input
            },
        );
    }
}

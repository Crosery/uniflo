//! Seeded black-box checks; the oracle aggregates fixture facts, never ledger totals.

use chrono::{DateTime, Datelike, FixedOffset, Timelike};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use uniflo_core::pricing::{Loaded, Pricing};
use uniflo_core::usage::report::{GroupBy, Query, Sort, report};
use uniflo_core::usage::tz::Tz;
use uniflo_core::usage::{Ledger, LedgerTotals, Names, Phase, SourceLedger, UsageIndex};
use uniflo_core::{MetaPatch, Record};
use uniflo_schema::{Body, Event, Session, Status, Usage, UsageProgress, UsageRow};

const DAY: i64 = 86_400_000;
const BASE: i64 = 1_767_225_600_000;
const MODEL: [(Option<&str>, &str); 6] = [
    (None, ""),
    (Some("uniflo-prop-a"), "uniflo-prop-a"),
    (Some("routed/uniflo-prop-a (priority)"), "uniflo-prop-a"),
    (Some("uniflo-prop-b"), "uniflo-prop-b"),
    (Some("vendor/uniflo-prop-c"), "uniflo-prop-c"),
    (Some("uniflo-prop-d"), "uniflo-prop-d"),
];
const GROUP: [GroupBy; 10] = [
    GroupBy::Harness,
    GroupBy::Model,
    GroupBy::Project,
    GroupBy::Cwd,
    GroupBy::Dir,
    GroupBy::Day,
    GroupBy::Hour,
    GroupBy::Weekday,
    GroupBy::Session,
    GroupBy::WeekdayHour,
];
const SORT: [Sort; 7] = [Sort::Auto, Sort::Cost, Sort::Tokens, Sort::Steps, Sort::Sessions, Sort::Prompts, Sort::Key];

// SplitMix64 makes each case independently replayable, without external RNG state or dependencies.
struct Rng(u64);

impl Rng {
    fn pick(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}

#[derive(Clone, Copy)]
struct Charge {
    tokens: [u64; 5],
    usd: Option<f64>,
}

impl Charge {
    fn generate(rng: &mut Rng) -> (Self, Option<f64>) {
        let tokens =
            if rng.pick(7) == 0 { [0; 5] } else { std::array::from_fn(|i| (i as u64 + 1) * (1 + rng.pick(17) as u64)) };
        // Binary fractions give an exact expected sum. The separate rounding check uses orders of magnitude.
        let reported = match rng.pick(5) {
            0 => None,
            1 => Some(0.0),
            2 => Some(-1.0),
            _ => Some((rng.pick(127) + 1) as f64 / 64.0),
        };
        let usd = reported.filter(|c| *c > 0.0).or_else(|| (tokens == [0; 5]).then_some(0.0));
        (Self { tokens, usd }, reported)
    }
}

#[derive(Clone, Copy)]
struct Fact {
    session: usize,
    time: i64,
    model: &'static str,
    charge: Option<Charge>, // None denotes a human prompt, not an unpriced step.
}

fn event(session: &Session, id: String, ts: i64, body: Body) -> Record {
    Record::Event(Event { id, session: session.key.clone(), ts, pos: None, partial: false, truncated: false, body })
}

fn step(session: &Session, id: String, ts: i64, model: Option<&str>, charge: Charge, reported: Option<f64>) -> Record {
    let [input, output, cache_read, cache_write, reasoning] = charge.tokens;
    event(
        session,
        id,
        ts,
        Body::Usage(Usage {
            model: model.map(str::to_owned),
            input,
            output,
            cache_read,
            cache_write,
            reasoning,
            cost_usd: reported,
        }),
    )
}

fn prompt(session: &Session, id: String, ts: i64, synthetic: bool) -> Record {
    event(session, id, ts, Body::UserMessage { text: String::new(), synthetic })
}

fn session(i: usize, harness: &str, cwd: Option<String>) -> Session {
    let id = i.to_string();
    Session {
        key: format!("{harness}:{id}"),
        harness: harness.into(),
        id,
        cwd,
        source: "synthetic".into(),
        title: (i.is_multiple_of(3)).then(|| format!("title {i}")),
        preview: (i % 3 == 1).then(|| format!("preview {i}")),
        parent: None,
        parent_call: None,
        model: None,
        started_at: None,
        updated_at: 0,
        status: Status::Idle,
        status_since: 0,
        status_reason: None,
        pid: None,
        usage: None,
        family: None,
        archived: false,
    }
}

fn fixture(seed: usize, rng: &mut Rng, base: &str, p: &Loaded) -> (UsageIndex, Vec<Session>, Vec<Fact>) {
    let mut source = SourceLedger::queued(0, "synthetic".into());
    if !seed.is_multiple_of(3) {
        source.phase = Phase::Ready;
    }
    let mut names = Names::default();
    let mut sessions = Vec::new();
    let mut facts = Vec::new();
    for i in 0..(3 + rng.pick(5)) {
        let cwd = match rng.pick(7) {
            0 => None,
            1 => Some(base.to_owned()),
            2 => Some(format!("{base}-sibling")),
            n => Some(format!("{base}/repo{}/src/{}", n % 2, rng.pick(3))),
        };
        let s = session(i, ["alpha", "beta", "gamma"][rng.pick(3)], cwd);
        let initial_model = [0, 1, 3][rng.pick(3)];
        let fallback = MODEL[initial_model];
        let mut ledger = Ledger::priced(1);
        ledger.apply(
            &Record::Meta(MetaPatch { model: fallback.0.map(str::to_owned), ..Default::default() }),
            &mut names,
            p,
        );
        let mut inherited = fallback;
        for t in 0..rng.pick(5) {
            let start = match rng.pick(11) {
                0 => 0,
                1 => -1,
                n => BASE + ((n - 2) as i64 - 4) * DAY + [0, 1, -1, 19_800_000, 57_600_000][rng.pick(5)],
            };
            let synthetic = rng.pick(5) == 0;
            ledger.apply(&event(&s, format!("start{t}"), start, Body::TurnStart {}), &mut names, p);
            ledger.apply(&prompt(&s, format!("p{t}"), start, synthetic), &mut names, p);
            // Prompt-only turns must be closed so the next prompt starts a separate turn.
            ledger.apply(&event(&s, format!("end{t}"), start, Body::TurnEnd { reason: None }), &mut names, p);
            let n_steps = rng.pick(4);
            let mut first = None;
            for j in 0..n_steps {
                let given = MODEL[rng.pick(MODEL.len())];
                if inherited.0.is_none() && given.0.is_some() {
                    inherited = given;
                }
                let counted = if given.0.is_none() { inherited } else { given };
                first.get_or_insert(counted.1);
                let ts = [start, start + 1, BASE - 1, BASE, BASE + 1, BASE + DAY][rng.pick(6)];
                let (charge, reported) = Charge::generate(rng);
                let r = step(&s, format!("u{t}-{j}"), ts, given.0, charge, reported);
                ledger.apply(&r, &mut names, p);
                if rng.pick(4) == 0 {
                    // Put the same final step in twice; the report should count it once.
                    ledger.apply(&r, &mut names, p);
                }
                facts.push(Fact { session: i, time: ts, model: counted.1, charge: Some(charge) });
            }
            if !synthetic {
                facts.push(Fact { session: i, time: start, model: first.unwrap_or(""), charge: None });
            }
        }
        // A prompt in a turn without a step falls back to the final ledger model. If the first
        // step had no model, an explicit model learned later supplies that same fallback.
        for pr in facts.iter_mut().rev().take_while(|f| f.session == i) {
            if pr.charge.is_none() && pr.model.is_empty() {
                pr.model = inherited.1;
            }
        }
        source.ledgers.insert(s.key.clone(), ledger);
        sessions.push(s);
    }
    // The caller may know about a session that has no ledger yet.
    sessions.push(session(sessions.len(), "not-indexed", None));
    let mut index = UsageIndex::default();
    index.started = !seed.is_multiple_of(4);
    index.put_source("synthetic-ledger".into(), source);
    (index, sessions, facts)
}

fn local_bucket(group: GroupBy, ts: i64, offset: i32) -> (String, String) {
    if ts <= 0 {
        return (String::new(), "(unknown time)".into());
    }
    let local = DateTime::from_timestamp_millis(ts).unwrap().with_timezone(&FixedOffset::east_opt(offset).unwrap());
    let wd = local.weekday().number_from_monday();
    let day = local.format("%a");
    let h = local.hour();
    match group {
        GroupBy::Day => same(local.date_naive().to_string()),
        GroupBy::Hour => (format!("{h:02}"), format!("{h:02}:00")),
        GroupBy::Weekday => (wd.to_string(), day.to_string()),
        _ => (format!("{wd}-{h:02}"), format!("{day} {h:02}:00")),
    }
}

fn same(key: String) -> (String, String) {
    (key.clone(), key)
}

fn bucket(q: &Query, s: &Session, f: Fact, base: &str, offset: i32) -> (String, String) {
    let cwd = s.cwd.as_deref();
    match q.group_by {
        GroupBy::Harness => same(s.harness.clone()),
        GroupBy::Session => (s.key.clone(), s.title.as_ref().or(s.preview.as_ref()).unwrap_or(&s.key).clone()),
        GroupBy::Model if f.model.is_empty() => (String::new(), "(unknown)".into()),
        GroupBy::Model => same(f.model.into()),
        GroupBy::Cwd | GroupBy::Project | GroupBy::Dir if cwd.is_none() => (String::new(), "(no cwd)".into()),
        GroupBy::Cwd => same(cwd.unwrap().into()),
        GroupBy::Project => {
            let path = cwd.unwrap();
            let repo = format!("{base}/repo0");
            same(if path.starts_with(&repo) { repo } else { path.into() })
        }
        GroupBy::Dir => {
            let path = cwd.unwrap();
            if path == base {
                return (path.into(), ".".into());
            }
            let relative = path.strip_prefix(base).unwrap().trim_start_matches('/');
            let label = relative.split('/').take(q.depth.unwrap_or(1).max(1)).collect::<Vec<_>>().join("/");
            (format!("{base}/{label}"), label)
        }
        _ => local_bucket(q.group_by, f.time, offset),
    }
}

fn aggregate((key, label): (String, String), facts: &[Fact]) -> UsageRow {
    let charges = || facts.iter().filter_map(|f| f.charge);
    let field = |i: usize| charges().map(|c| c.tokens[i]).sum();
    UsageRow {
        key,
        label,
        sessions: facts.iter().map(|f| f.session).collect::<BTreeSet<_>>().len() as u64,
        steps: charges().count() as u64,
        prompts: facts.iter().filter(|f| f.charge.is_none()).count() as u64,
        input: field(0),
        output: field(1),
        cache_read: field(2),
        cache_write: field(3),
        reasoning: field(4),
        cost_usd: charges().filter_map(|c| c.usd).reduce(|a, b| a + b),
        unpriced_steps: charges().filter(|c| c.usd.is_none()).count() as u64,
    }
}

fn oracle(q: &Query, sessions: &[Session], facts: &[Fact], base: &str, offset: i32) -> (Vec<UsageRow>, UsageRow) {
    let picked = facts
        .iter()
        .copied()
        .filter(|f| {
            let cwd = sessions[f.session].cwd.as_deref();
            if q.under.is_some()
                && !cwd.is_some_and(|c| c == base || c.strip_prefix(base).is_some_and(|s| s.starts_with('/')))
            {
                return false;
            }
            q.model.as_deref().is_none_or(|m| f.model == m)
                && q.since.is_none_or(|ts| f.time >= ts)
                && q.until.is_none_or(|ts| f.time < ts)
        })
        .collect::<Vec<_>>();
    let mut buckets = BTreeMap::<_, Vec<_>>::new();
    for &f in &picked {
        buckets.entry(bucket(q, &sessions[f.session], f, base, offset)).or_default().push(f);
    }
    let mut table = buckets.into_iter().map(|(key, facts)| (aggregate(key, &facts), facts)).collect::<Vec<_>>();
    let sort = match (q.sort, q.group_by) {
        (Sort::Auto, GroupBy::Day | GroupBy::Hour | GroupBy::Weekday | GroupBy::WeekdayHour) => Sort::Key,
        (Sort::Auto, _) => Sort::Cost,
        (s, _) => s,
    };
    // Seeded prices are nonnegative, binary-exact amounts, so bit ordering equals numeric ordering.
    table.sort_by_key(|(r, _)| {
        let tokens = r.input + r.output + r.cache_read + r.cache_write;
        let rank = match sort {
            Sort::Cost => (r.cost_usd.unwrap_or(0.0).to_bits(), tokens),
            Sort::Tokens => (tokens, 0),
            Sort::Steps => (r.steps, 0),
            Sort::Sessions => (r.sessions, 0),
            Sort::Prompts => (r.prompts, 0),
            _ => (0, 0),
        };
        (Reverse(rank), r.key.clone())
    });
    let limit = q.limit.unwrap_or(table.len()).min(table.len());
    let mut rows = table[..limit].iter().map(|(row, _)| row.clone()).collect::<Vec<_>>();
    if limit < table.len() {
        let folded = table[limit..].iter().flat_map(|(_, facts)| facts.iter().copied()).collect::<Vec<_>>();
        rows.push(aggregate(("(other)".into(), format!("{} more", table.len() - limit)), &folded));
    }
    (rows, aggregate(same("total".into()), &picked))
}

#[test]
fn report_matches_10000_seeded_fact_sets() {
    let p = Pricing::new(None).current();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo0");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let base = tmp.path().to_str().unwrap().replace('\\', "/");
    let mut seen_folds = 0;
    for seed in 0..10_000 {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d ^ seed as u64);
        let group_by = GROUP[seed % GROUP.len()];
        let (since, until) = match (seed / GROUP.len()) % 9 {
            0 => (None, None),
            1 => (Some(BASE), Some(BASE + 1)),
            2 => (Some(BASE - DAY), Some(BASE + DAY)),
            3 => (None, Some(BASE)),
            4 => (Some(BASE), None),
            5 => (Some(BASE), Some(BASE)),
            6 => (Some(BASE + 90 * DAY), None),
            7 => (None, Some(0)),
            _ => (Some(0), Some(1)),
        };
        let (offset, tz_name) = [(0, "UTC"), (28_800, "+08:00"), (-19_800, "-05:30")][rng.pick(3)];
        let q = Query {
            group_by,
            since,
            until,
            tz: Tz::Fixed(offset),
            under: (group_by == GroupBy::Dir || rng.pick(4) == 0).then(|| format!("{base}/")),
            depth: [None, Some(0), Some(1), Some(2), Some(20)][rng.pick(5)],
            limit: [None, Some(0), Some(1), Some(2), Some(3), Some(20)][rng.pick(6)],
            sort: SORT[rng.pick(SORT.len())],
            model: [None, None, None, Some(""), Some("uniflo-prop-a"), Some("uniflo-prop-b"), Some("no-match")]
                [rng.pick(7)]
            .map(str::to_owned),
        };
        let (index, sessions, facts) = fixture(seed, &mut rng, &base, &p);
        let selected = sessions.iter().collect::<Vec<_>>();
        let got = report(&index, &selected, &q, &p, BASE);
        let (rows, totals) = oracle(&q, &sessions, &facts, &base, offset);
        seen_folds += usize::from(rows.last().is_some_and(|r| r.key == "(other)"));
        assert_eq!(got.rows, rows, "rows: seed {seed} {q:?}");
        assert_eq!(got.totals, totals, "totals: seed {seed} {q:?}");
        let done = u64::from(!seed.is_multiple_of(3));
        assert_eq!(
            got.indexing,
            UsageProgress { done, total: 1, ready: !seed.is_multiple_of(4) && done == 1 },
            "seed {seed}"
        );
        assert_eq!(
            (got.group_by.as_str(), got.since, got.until, got.tz.as_str(), got.under.as_deref()),
            (group_by.as_str(), since, until, tz_name, q.under.as_ref().map(|_| base.as_str())),
            "seed {seed}"
        );
    }
    assert!(seen_folds > 100, "only {seen_folds} cases exercised folding");
}

#[test]
fn folding_adds_costs_in_sorted_row_order_and_unions_sessions() {
    let p = Pricing::new(None).current();
    let s = session(0, "alpha", None);
    let mut names = Names::default();
    let mut ledger = Ledger::priced(1);
    // Source order would keep both $1 increments; key order rounds each away after $2^53.
    let huge = 9_007_199_254_740_992.0;
    for (i, (model, amount)) in [(3, 1.0), (4, 1.0), (1, huge)].into_iter().enumerate() {
        let charge = Charge { tokens: [2, 3, 5, 7, 11], usd: Some(amount) };
        ledger.apply(&step(&s, format!("u{i}"), BASE, MODEL[model].0, charge, charge.usd), &mut names, &p);
    }
    let mut source = SourceLedger::queued(0, s.harness.clone());
    source.ledgers.insert(s.key.clone(), ledger);
    let mut index = UsageIndex::default();
    index.put_source("synthetic-ledger".into(), source);
    let q = Query { group_by: GroupBy::Model, sort: Sort::Key, limit: Some(0), ..Default::default() };
    let got = report(&index, &[&s], &q, &p, BASE);
    assert_eq!(got.rows.len(), 1);
    assert_eq!(
        got.rows[0],
        UsageRow {
            key: "(other)".into(),
            label: "3 more".into(),
            sessions: 1,
            steps: 3,
            input: 6,
            output: 9,
            cache_read: 15,
            cache_write: 21,
            reasoning: 33,
            cost_usd: Some(huge),
            ..Default::default()
        }
    );
    assert_eq!(got.totals.cost_usd, Some(huge));
    assert_eq!(got.totals.sessions, 1);
}

#[test]
fn ledger_totals_add_assign_preserves_every_counter() {
    let mut total = LedgerTotals {
        steps: 10,
        prompts: 20,
        input: 30,
        output: 40,
        cache_read: 50,
        cache_write: 60,
        reasoning: 70,
        cost: 80.25,
        priced: 9,
        unpriced: 1,
    };
    total += LedgerTotals::default();
    total += LedgerTotals {
        steps: 15,
        prompts: 11,
        input: 13,
        output: 17,
        cache_read: 19,
        cache_write: 23,
        reasoning: 29,
        cost: 31.5,
        priced: 7,
        unpriced: 8,
    };
    assert_eq!(
        [
            total.steps,
            total.prompts,
            total.input,
            total.output,
            total.cache_read,
            total.cache_write,
            total.reasoning,
            total.priced,
            total.unpriced,
        ],
        [25, 31, 43, 57, 69, 83, 99, 16, 9]
    );
    assert_eq!(total.cost, 111.75);
}

#[test]
fn directories_without_a_common_drive_keep_the_unrooted_bucket() {
    let price = Pricing::new(None).current();
    let mut source = SourceLedger::queued(0, "test".into());
    let sessions = [session(0, "test", Some(r"C:\demo".into())), session(1, "test", Some(r"D:\demo".into()))];
    for s in &sessions {
        let mut l = Ledger::priced(1);
        l.apply(&prompt(s, "one".into(), BASE, false), &mut Names::default(), &price);
        source.ledgers.insert(s.key.clone(), l);
    }
    let mut index = UsageIndex::default();
    index.put_source("source".into(), source);
    let q = Query { group_by: GroupBy::Dir, ..Default::default() };
    let got = report(&index, &[&sessions[0], &sessions[1]], &q, &price, BASE);
    assert!(got.under.is_none());
    assert_eq!(got.rows.len(), 1);
    let row = &got.rows[0];
    assert_eq!((row.key.as_str(), row.label.as_str(), row.sessions, row.prompts), ("", "(no cwd)", 2, 2));
}

#[test]
fn replacing_and_removing_sources_preserves_every_remaining_ledger_and_snapshot() {
    use std::path::PathBuf;
    let mut index = UsageIndex::default();
    let paths: Vec<_> = (0..128).map(|i| PathBuf::from(format!("root/{i:03}"))).collect();
    let mut expected = BTreeMap::new();
    for (i, path) in paths.iter().enumerate().rev() {
        let mut source = SourceLedger::queued(i, "test".into());
        source.phase = Phase::Ready;
        source.ledgers.insert(format!("k{i}"), Ledger::priced(i as u64));
        index.put_source(path.clone(), source);
        index.ledger_mut(path, "shared", 0).unwrap().totals.input = i as u64;
        expected.insert(path, i as u64);
    }
    let snapshot = index.source_snapshot();
    for (i, path) in paths.iter().enumerate().step_by(2) {
        index.remove_source(path).unwrap();
        expected.remove(path);
        assert!(index.view(&format!("k{i}")).is_none());
        if i % 4 == 0 {
            let source = SourceLedger::queued(i, "test".into());
            index.put_source(path.clone(), source);
            index.ledger_mut(path, "shared", 0).unwrap().totals.input = 500 + i as u64;
            expected.insert(path, 500 + i as u64);
        }
        let got: Vec<_> = index.ledgers("shared").iter().map(|l| l.totals.input).collect();
        assert_eq!(got, expected.values().copied().collect::<Vec<_>>());
        for (p, value) in &expected {
            assert_eq!(index.source(p).unwrap().ledgers["shared"].totals.input, *value);
        }
    }
    for (path, source) in snapshot {
        assert_eq!(source.ledgers["shared"].totals.input, paths.iter().position(|p| *p == path).unwrap() as u64);
    }
    assert_eq!((index.progress().done, index.progress().total), (64, 96));
}

#[test]
fn automatic_directory_root_and_exact_model_aliases_across_sources() {
    let p = Pricing::new(None).current();
    let sessions = [session(0, "alpha", Some("/a/src".into())), session(1, "alpha", Some("/a/lib".into()))];
    let mut index = UsageIndex::default();
    let mut names = Names::default();
    for (i, key) in [0, 1, 0].into_iter().enumerate() {
        let s = &sessions[key];
        let mut ledger = Ledger::priced(1);
        let charge = Charge { tokens: [3, 0, 0, 0, 0], usd: Some(1.0) };
        ledger.apply(&step(s, format!("id{i}"), BASE, Some("GPT-5"), charge, charge.usd), &mut names, &p);
        let mut source = SourceLedger::queued(i, "alpha".into());
        source.ledgers.insert(s.key.clone(), ledger);
        index.put_source(format!("source{i}").into(), source);
    }
    let models = index.models(sessions.iter().map(|s| s.key.as_str()), &p);
    assert_eq!(models.len(), 1);
    assert_eq!((models[0].model.as_str(), models[0].sessions, models[0].steps), ("GPT-5", 2, 3));
    let refs = [&sessions[0], &sessions[1]];
    let q = Query { group_by: GroupBy::Dir, sort: Sort::Key, ..Default::default() };
    let dirs = report(&index, &refs, &q, &p, BASE);
    assert_eq!(dirs.under.as_deref(), Some("/a"));
    assert_eq!(dirs.rows.iter().map(|r| (r.key.as_str(), r.steps)).collect::<Vec<_>>(), [("/a/lib", 1), ("/a/src", 2)]);
    let q = Query { group_by: GroupBy::Model, model: Some("gpt-5".into()), ..Default::default() };
    let r = report(&index, &refs, &q, &p, BASE);
    assert_eq!(r.rows.len(), 1);
    assert_eq!((r.rows[0].key.as_str(), r.rows[0].steps, r.rows[0].sessions), ("gpt-5", 3, 2));
}

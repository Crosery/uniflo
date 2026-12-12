//! `GET /v1/usage`: group steps and prompts of a session set by one dimension.

use super::tz::Tz;
use super::{Ledger, LedgerTotals, Step, UsageIndex};
use crate::pricing::Loaded;
use crate::pricing::catalog::base_name;
use chrono::Datelike;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{OnceLock, RwLock};
use uniflo_schema::{MatchKind, PricingBrief, Session, UsageReport, UsageRow};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupBy {
    #[default]
    Harness,
    Model,
    Project,
    Cwd,
    Dir,
    Day,
    Hour,
    Weekday,
    Session,
    /// Weekday × hour of day (`3-09` = Wednesday 09:00–10:00).
    WeekdayHour,
}

impl GroupBy {
    pub const ALL: &[&str] =
        &["harness", "model", "project", "cwd", "dir", "day", "hour", "weekday", "session", "weekday_hour"];

    pub fn parse(s: &str) -> Result<GroupBy, String> {
        Ok(match s {
            "harness" | "h" => GroupBy::Harness,
            "model" | "m" => GroupBy::Model,
            "project" | "repo" => GroupBy::Project,
            "cwd" => GroupBy::Cwd,
            "dir" => GroupBy::Dir,
            "day" | "date" => GroupBy::Day,
            "hour" => GroupBy::Hour,
            "weekday" | "dow" => GroupBy::Weekday,
            "session" => GroupBy::Session,
            "weekday_hour" => GroupBy::WeekdayHour,
            other => return Err(format!("unknown group_by {other:?}; one of {}", GroupBy::ALL.join(", "))),
        })
    }

    pub fn as_str(self) -> &'static str {
        GroupBy::ALL[self as usize]
    }

    fn by_time(self) -> bool {
        matches!(self, GroupBy::Day | GroupBy::Hour | GroupBy::Weekday | GroupBy::WeekdayHour)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sort {
    /// Cost for dimensions, key for time buckets.
    #[default]
    Auto,
    Cost,
    Tokens,
    Steps,
    Sessions,
    Prompts,
    Key,
}

impl Sort {
    pub fn parse(s: &str) -> Result<Sort, String> {
        Ok(match s {
            "" | "auto" => Sort::Auto,
            "cost" => Sort::Cost,
            "tokens" => Sort::Tokens,
            "steps" => Sort::Steps,
            "sessions" => Sort::Sessions,
            "prompts" => Sort::Prompts,
            "key" | "name" => Sort::Key,
            other => return Err(format!("unknown sort {other:?}; one of cost, tokens, steps, sessions, prompts, key")),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub group_by: GroupBy,
    /// Event-time window `[since, until)`, epoch ms.
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub tz: Tz,
    /// Only sessions whose cwd is this directory or below it; the base of `dir` grouping.
    pub under: Option<String>,
    /// Path components below the base for `dir` grouping (default 1).
    pub depth: Option<usize>,
    /// Keep this many rows; the rest fold into one `(other)` row so totals still add up.
    pub limit: Option<usize>,
    pub sort: Sort,
    /// Only steps (and prompts of turns) whose model groups under this `group_by=model` key.
    pub model: Option<String>,
}

pub const OTHER_KEY: &str = "(other)";

#[derive(Default)]
struct Acc<'a> {
    label: Cow<'a, str>,
    sessions: u64,
    // Only overlapping dimensions need identities to count distinct sessions in (other).
    members: Vec<usize>,
    totals: LedgerTotals,
}

impl Acc<'_> {
    fn session(&mut self, si: usize) {
        if self.members.last() != Some(&si) {
            self.members.push(si);
            self.sessions += 1;
        }
    }

    fn row(self, key: Cow<'_, str>) -> UsageRow {
        UsageRow {
            key: key.into_owned(),
            label: self.label.into_owned(),
            sessions: self.sessions,
            steps: self.totals.steps,
            prompts: self.totals.prompts,
            input: self.totals.input,
            output: self.totals.output,
            cache_read: self.totals.cache_read,
            cache_write: self.totals.cache_write,
            reasoning: self.totals.reasoning,
            cost_usd: (self.totals.priced > 0).then_some(self.totals.cost),
            unpriced_steps: self.totals.unpriced,
        }
    }
}

/// Git root above `cwd` (only `stat`s, memoized per process), else `cwd` itself.
pub fn project_of(cwd: &str) -> String {
    static MEMO: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
    let memo = MEMO.get_or_init(Default::default);
    if let Some(r) = memo.read().unwrap().get(cwd) {
        return r.clone();
    }
    let root = Path::new(cwd)
        .ancestors()
        .find(|d| d.join(".git").exists())
        .map_or_else(|| cwd.to_owned(), |d| d.display().to_string());
    memo.write().unwrap().insert(cwd.to_owned(), root.clone());
    root
}

fn trim_dir(s: &str) -> &str {
    let t = s.trim_end_matches(['/', '\\']);
    if t.is_empty() && s.starts_with('/') { "/" } else { t }
}

/// `cwd` relative to `base` as components; `None` when it is not under it.
fn below<'a>(cwd: &'a str, base: &str) -> Option<Vec<&'a str>> {
    let cwd = trim_dir(cwd);
    let base = trim_dir(base);
    let rest = if base == "/" {
        cwd.strip_prefix('/')?
    } else if cwd == base {
        ""
    } else {
        cwd.strip_prefix(base)?.strip_prefix(['/', '\\'])?
    };
    Some(rest.split(['/', '\\']).filter(|c| !c.is_empty()).collect())
}

fn join(base: &str, parts: &[&str]) -> String {
    if parts.is_empty() {
        return base.to_owned();
    }
    let ch = if base.contains('\\') && !base.contains('/') { "\\" } else { "/" };
    let sep = if base.ends_with(['/', '\\']) { "" } else { ch };
    format!("{base}{sep}{}", parts.join(ch))
}

fn common_root<'a>(cwds: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut root: Option<Vec<&str>> = None;
    let mut sep = "/";
    for c in cwds {
        if c.contains('\\') && !c.contains('/') {
            sep = "\\";
        }
        let parts: Vec<&str> = trim_dir(c).split(['/', '\\']).collect();
        root = Some(match root {
            None => parts,
            Some(r) => r.iter().zip(&parts).take_while(|(a, b)| a == b).map(|(a, _)| *a).collect(),
        });
    }
    root.filter(|r| !r.is_empty() || sep == "/").map(|r| {
        let j = r.join(sep);
        if j.is_empty() { "/".to_owned() } else { j }
    })
}

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

// Visit steps first, then prompts. A prompt uses the first step of its turn even
// when that step is outside the time window. Store indices, not owned model names.
fn visit(ledger: &Ledger, q: &Query, turns: &mut HashMap<u32, usize>, mut add: impl FnMut(i64, &str, Option<&Step>)) {
    let in_window = |ts: i64| q.since.is_none_or(|s| ts >= s) && q.until.is_none_or(|u| ts < u);
    let need_model = !ledger.prompts.is_empty() && (q.model.is_some() || q.group_by == GroupBy::Model);
    turns.clear();
    let mut last = None;
    for (i, step) in ledger.steps.iter().enumerate() {
        if need_model && last != Some(step.turn) {
            turns.entry(step.turn).or_insert(i);
            last = Some(step.turn);
        }
        if in_window(step.ts) {
            add(step.ts, step.model.as_deref().unwrap_or_default(), Some(step));
        }
    }
    for prompt in &ledger.prompts {
        if in_window(prompt.ts) {
            let model = turns.get(&prompt.turn).and_then(|&i| ledger.steps[i].model.as_deref());
            add(prompt.ts, model.or(ledger.model.as_deref()).unwrap_or_default(), None);
        }
    }
}

impl LedgerTotals {
    fn record(&mut self, step: Option<&Step>) {
        if let Some(step) = step {
            self.add_step(step);
        } else {
            self.prompts += 1;
        }
    }
}

/// Aggregate `sessions` (already filtered by the caller's `q`) by `q.group_by`.
pub fn report(index: &UsageIndex, sessions: &[&Session], q: &Query, p: &Loaded, now: i64) -> UsageReport {
    let under = q.under.as_deref().map(trim_dir);
    let picked = sessions
        .iter()
        .copied()
        .filter(|s| under.is_none_or(|u| s.cwd.as_deref().is_some_and(|c| below(c, u).is_some())))
        .filter_map(|s| index.view(&s.key).map(|l| (s, l)));
    let dir_base: Option<String> = match (q.group_by, under) {
        (GroupBy::Dir, Some(u)) => Some(u.to_owned()),
        (GroupBy::Dir, None) => {
            common_root(sessions.iter().filter(|s| index.owners.contains_key(&s.key)).filter_map(|s| s.cwd.as_deref()))
        }
        _ => None,
    };
    let depth = q.depth.unwrap_or(1).max(1);
    // Callers cache by raw name, so each model is resolved only once.
    let model_key = |m: &str| {
        if m.is_empty() {
            return (String::new(), "(unknown)".to_owned());
        }
        let r = p.resolve(m);
        let key = match (r.kind, r.entry) {
            (MatchKind::Exact, Some(e)) => e.id.clone(),
            _ => base_name(m).to_owned(),
        };
        (key.clone(), key)
    };
    let mut model_filter_cache = HashMap::new();
    let mut matches = |raw: &str| {
        q.model.as_ref().is_none_or(|want| {
            if let Some(&ok) = model_filter_cache.get(raw) {
                return ok;
            }
            let ok = model_key(raw).0 == *want;
            model_filter_cache.insert(raw.to_owned(), ok);
            ok
        })
    };
    let mut turn_model = HashMap::new();
    let mut all_sessions = 0u64;

    let mut list: Vec<(Cow<str>, Acc)> = if !q.group_by.by_time() && q.group_by != GroupBy::Model {
        // Session-level dimensions: accumulate each session on the stack and touch `rows` ONCE per session.
        let mut rows: HashMap<Cow<str>, Acc> =
            HashMap::with_capacity(if q.group_by == GroupBy::Session { sessions.len() } else { 0 });
        for (s, l) in picked {
            if !l.overlaps(q.since, q.until) {
                continue;
            }
            let totals = if q.model.is_none() && l.contained_in(q.since, q.until) {
                l.totals
            } else {
                let mut totals = LedgerTotals::default();
                visit(&l, q, &mut turn_model, |_, raw, step| {
                    if matches(raw) {
                        totals.record(step);
                    }
                });
                totals
            };
            if totals.steps > 0 || totals.prompts > 0 {
                all_sessions += 1;
                let (key, label): (Cow<str>, Cow<str>) = match q.group_by {
                    GroupBy::Harness => (s.harness.as_str().into(), s.harness.as_str().into()),
                    GroupBy::Session => {
                        (s.key.as_str().into(), s.title.as_deref().or(s.preview.as_deref()).unwrap_or(&s.key).into())
                    }
                    _ => match s.cwd.as_deref() {
                        // No common drive (e.g. C: and D:) has no directory base.
                        Some(_) if q.group_by == GroupBy::Dir && dir_base.is_none() => ("".into(), "(no cwd)".into()),
                        None => ("".into(), "(no cwd)".into()),
                        Some(c) if q.group_by == GroupBy::Project => {
                            let root = project_of(c);
                            (root.clone().into(), root.into())
                        }
                        Some(c) => {
                            if let Some(base) = dir_base.as_deref()
                                && let Some(parts) = below(c, base)
                            {
                                let parts = &parts[..parts.len().min(depth)];
                                let label = if parts.is_empty() { ".".into() } else { parts.join("/").into() };
                                (join(base, parts).into(), label)
                            } else {
                                (c.into(), c.into())
                            }
                        }
                    },
                };
                let a = rows.entry(key).or_insert_with(|| Acc { label, ..Default::default() });
                a.sessions += 1;
                a.totals += totals;
            }
        }
        rows.into_iter().collect()
    } else if q.group_by == GroupBy::Model {
        // Model dimension: map raw model name -> bucket index once, zero String clones per step.
        let mut buckets: Vec<(Cow<str>, Acc)> = Vec::new();
        let mut by_key = HashMap::new();
        let mut raw_to_idx = HashMap::new();
        let mut bucket = |raw: &str, buckets: &mut Vec<(Cow<str>, Acc)>| {
            if let Some(&idx) = raw_to_idx.get(raw) {
                return idx;
            }
            let (key, label) = model_key(raw);
            let idx = q.model.as_ref().is_none_or(|want| key == *want).then(|| {
                *by_key.entry(key.clone()).or_insert_with(|| {
                    let i = buckets.len();
                    buckets.push((key.into(), Acc { label: label.into(), ..Default::default() }));
                    i
                })
            });
            raw_to_idx.insert(raw.to_owned(), idx);
            idx
        };
        for (si, (_, l)) in picked.enumerate() {
            if !l.overlaps(q.since, q.until) {
                continue;
            }
            let mut any = false;
            visit(&l, q, &mut turn_model, |_, raw, step| {
                if let Some(idx) = bucket(raw, &mut buckets) {
                    any = true;
                    let a = &mut buckets[idx].1;
                    a.session(si);
                    a.totals.record(step);
                }
            });
            all_sessions += u64::from(any);
        }
        buckets
    } else {
        // Time dimensions (`Day`, `Hour`, `Weekday`, `WeekdayHour`): resolve TZ once and bucket by integer,
        // formatting bucket strings ONCE at the end.
        let rtz = q.tz.resolve();
        let time_bucket = |ts: i64| -> i32 {
            if ts <= 0 {
                return i32::MIN;
            }
            let local = rtz.local_secs(ts);
            let day = local.div_euclid(86_400);
            match q.group_by {
                GroupBy::Day => day as i32,
                GroupBy::Hour => (local.rem_euclid(86_400) / 3600) as i32,
                GroupBy::Weekday => ((day + 3).rem_euclid(7) + 1) as i32,
                _ => {
                    let wd = ((day + 3).rem_euclid(7) + 1) as i32;
                    let hr = (local.rem_euclid(86_400) / 3600) as i32;
                    wd * 24 + hr
                }
            }
        };
        let mut by_num: HashMap<i32, Acc> = HashMap::new();
        for (si, (_, l)) in picked.enumerate() {
            if !l.overlaps(q.since, q.until) {
                continue;
            }
            let mut any = false;
            visit(&l, q, &mut turn_model, |ts, raw, step| {
                if matches(raw) {
                    any = true;
                    let a = by_num.entry(time_bucket(ts)).or_default();
                    a.session(si);
                    a.totals.record(step);
                }
            });
            all_sessions += u64::from(any);
        }
        by_num
            .into_iter()
            .map(|(b, mut a)| {
                let (k, label) = if b == i32::MIN {
                    (String::new(), "(unknown time)".into())
                } else {
                    match q.group_by {
                        GroupBy::Day => {
                            let d =
                                chrono::DateTime::from_timestamp(b as i64 * 86_400, 0).unwrap_or_default().naive_utc();
                            let k = format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day());
                            (k.clone(), k)
                        }
                        GroupBy::Hour => (format!("{b:02}"), format!("{b:02}:00")),
                        GroupBy::Weekday => (b.to_string(), WEEKDAYS[(b as usize).saturating_sub(1) % 7].into()),
                        _ => {
                            let wd = (b / 24) as u32;
                            let hr = (b % 24) as u32;
                            (
                                format!("{wd}-{hr:02}"),
                                format!("{} {hr:02}:00", WEEKDAYS[(wd as usize).saturating_sub(1) % 7]),
                            )
                        }
                    }
                };
                a.label = label.into();
                (k.into(), a)
            })
            .collect()
    };
    let sort = match q.sort {
        Sort::Auto if q.group_by.by_time() => Sort::Key,
        Sort::Auto => Sort::Cost,
        s => s,
    };
    let tokens = |a: &Acc| a.totals.input + a.totals.output + a.totals.cache_read + a.totals.cache_write;
    list.sort_by(|(ka, a), (kb, b)| {
        let ord = match sort {
            Sort::Key | Sort::Auto => std::cmp::Ordering::Equal,
            Sort::Cost => b.totals.cost.total_cmp(&a.totals.cost).then(tokens(b).cmp(&tokens(a))),
            Sort::Tokens => tokens(b).cmp(&tokens(a)),
            Sort::Steps => b.totals.steps.cmp(&a.totals.steps),
            Sort::Sessions => b.sessions.cmp(&a.sessions),
            Sort::Prompts => b.totals.prompts.cmp(&a.totals.prompts),
        };
        ord.then_with(|| ka.cmp(kb))
    });
    if let Some(n) = q.limit
        && list.len() > n
    {
        let count = list.len() - n;
        let mut other = Acc { label: format!("{count} more").into(), ..Default::default() };
        // IDs are dense input offsets. Only model/time buckets can overlap.
        let mut seen = Vec::new();
        for (_, a) in list.drain(n..) {
            other.totals += a.totals;
            if a.members.is_empty() {
                other.sessions += a.sessions;
                continue;
            }
            seen.resize(sessions.len(), false);
            for i in a.members {
                if !std::mem::replace(&mut seen[i], true) {
                    other.sessions += 1;
                }
            }
        }
        list.push((OTHER_KEY.into(), other));
    }
    let rows: Vec<UsageRow> = list.into_iter().map(|(k, a)| a.row(k)).collect();
    let mut totals =
        UsageRow { key: "total".into(), label: "total".into(), sessions: all_sessions, ..Default::default() };
    for r in &rows {
        totals.steps += r.steps;
        totals.prompts += r.prompts;
        totals.input += r.input;
        totals.output += r.output;
        totals.cache_read += r.cache_read;
        totals.cache_write += r.cache_write;
        totals.reasoning += r.reasoning;
        totals.unpriced_steps += r.unpriced_steps;
        if let Some(c) = r.cost_usd {
            totals.cost_usd = Some(totals.cost_usd.unwrap_or(0.0) + c);
        }
    }
    let (fetched_at, stale) = p.freshness(now);
    UsageReport {
        group_by: q.group_by.as_str().to_owned(),
        since: q.since,
        until: q.until,
        tz: q.tz.name(),
        under: dir_base.filter(|_| q.group_by == GroupBy::Dir).or_else(|| under.map(str::to_owned)),
        rows,
        totals,
        pricing: PricingBrief { fetched_at, stale },
        indexing: index.progress(),
    }
}

/// `since` / `until` values: `30m` `2h` `7d` `1w` ago, `YYYY-MM-DD` (midnight in `tz`) or
/// epoch milliseconds.
pub fn parse_time(v: &str, now: i64, tz: &Tz) -> Result<i64, String> {
    let v = v.trim();
    let bad = || format!("bad time {v:?}; use 30m, 2h, 7d, 1w, YYYY-MM-DD or epoch ms");
    if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        return v.parse().map_err(|_| bad());
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d") {
        let utc = d.and_hms_opt(0, 0, 0).ok_or_else(bad)?.and_utc().timestamp_millis();
        // The zone's offset near that midnight; exact except within hours of a DST switch.
        return Ok(utc - tz.offset_at(utc) as i64 * 1000);
    }
    let split = v.find(|c: char| !c.is_ascii_digit()).filter(|i| *i > 0).ok_or_else(bad)?;
    let n: i64 = v[..split].parse().map_err(|_| bad())?;
    let unit = match &v[split..] {
        "s" => 1_000,
        "m" | "min" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 604_800_000,
        _ => return Err(bad()),
    };
    Ok(now - n * unit)
}

/// `in:~/x` / `cwd:~/x` → the home-expanded path (search filters compare raw cwd text).
pub fn expand_home(q: &str, home: &str) -> String {
    q.split_whitespace()
        .map(|tok| {
            let (neg, body) = tok.strip_prefix('!').map_or(("", tok), |b| ("!", b));
            for k in ["in:", "cwd:"] {
                if let Some(rest) = body.strip_prefix(k)
                    && (rest == "~" || rest.starts_with("~/"))
                {
                    return format!("{neg}{k}{home}{}", &rest[1..]);
                }
            }
            tok.to_owned()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_parse_relative_dates_in_zone_and_epoch() {
        let now = 1_790_943_179_000;
        let utc = Tz::Fixed(0);
        assert_eq!(parse_time("2h", now, &utc), Ok(now - 7_200_000));
        assert_eq!(parse_time("1790000000000", now, &utc), Ok(1_790_000_000_000));
        assert_eq!(parse_time("2026-10-02", now, &utc), Ok(1_790_899_200_000));
        assert_eq!(parse_time("2026-10-02", now, &Tz::Fixed(8 * 3600)), Ok(1_790_899_200_000 - 8 * 3_600_000));
        assert!(parse_time("soon", now, &utc).is_err());
        assert!(parse_time("d", now, &utc).is_err());
    }

    #[test]
    fn dir_helpers() {
        assert_eq!(below("/w/repo/a/b", "/w/repo"), Some(vec!["a", "b"]));
        assert_eq!(below("/w/repo", "/w/repo"), Some(vec![]));
        assert_eq!(below("/w/repo2", "/w/repo"), None);
        assert_eq!(below("/x", "/"), Some(vec!["x"]));
        assert_eq!(common_root(["/w/a/b", "/w/a/c", "/w/a"].into_iter()).as_deref(), Some("/w/a"));
        assert_eq!(common_root(["/a", "/b"].into_iter()).as_deref(), Some("/"));
        assert_eq!(join("/w", &["a", "b"]), "/w/a/b");
        assert_eq!(join("/", &["a"]), "/a");
    }

    #[test]
    fn home_expansion_only_touches_cwd_filters() {
        assert_eq!(expand_home("h:claude in:~/work !cwd:~ ~/x", "/u"), "h:claude in:/u/work !cwd:/u ~/x");
    }
}

#[cfg(test)]
#[test]
fn turn_index_is_built_only_for_prompts_needing_a_model() {
    use crate::usage::{Names, Prompt};
    use crate::{Record, pricing::Pricing};
    use uniflo_schema::{Body, Event, Usage};

    let mut ledger = Ledger::priced(1);
    let event = Event {
        id: "one".into(),
        session: "test:session".into(),
        ts: 1,
        pos: None,
        partial: false,
        truncated: false,
        body: Body::Usage(Usage { model: Some("demo".into()), ..Default::default() }),
    };
    ledger.apply(&Record::Event(event), &mut Names::default(), &Pricing::new(None).current());
    assert_eq!(ledger.steps.len(), 1);
    let by_model = Query { group_by: GroupBy::Model, ..Default::default() };
    let mut turns = HashMap::new();
    visit(&ledger, &by_model, &mut turns, |_, _, _| {});
    assert_eq!(turns.capacity(), 0, "no prompts");
    ledger.prompts.push(Prompt { id: 1, ts: 1, turn: ledger.steps[0].turn });
    visit(&ledger, &Query::default(), &mut turns, |_, _, _| {});
    assert_eq!(turns.capacity(), 0, "model not used");
    visit(&ledger, &by_model, &mut turns, |_, _, _| {});
    assert_eq!(turns.len(), 1);
}

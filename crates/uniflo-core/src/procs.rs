//! Process probe for harnesses without a live registry: `ps` for start time + argv,
//! one batched `lsof` for working directories and open files. Results are memoized
//! briefly because the engine polls liveness every second.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::RwLock;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: u32,
    /// Process start, epoch ms.
    pub start_ms: i64,
    /// Display/predicate text from ps (or the Windows executable name).
    pub args: String,
    /// Kernel argument boundaries when available; empty keeps the legacy text fallback.
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Open files accepted by the cache's file filter (empty without one).
    pub files: Vec<PathBuf>,
}

impl Proc {
    /// Value following `flag`, using kernel argument boundaries when available.
    pub fn arg_after(&self, flag: &str) -> Option<&str> {
        if self.argv.is_empty() {
            value_after(self.args.split_whitespace(), flag)
        } else {
            value_after(self.argv.iter().map(String::as_str), flag)
        }
    }
}

fn value_after<'a>(mut args: impl Iterator<Item = &'a str>, flag: &str) -> Option<&'a str> {
    while let Some(arg) = args.next() {
        if arg == flag {
            return args.next();
        }
        if let Some(value) = arg.strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
            return Some(value);
        }
    }
    None
}

/// Memoized process listing filtered by an argv predicate.
pub struct ProcCache {
    ttl: Duration,
    keep: fn(&str) -> bool,
    files: Option<fn(&Path) -> bool>,
    last: Mutex<Option<(Instant, Vec<Proc>)>>,
    /// cwd and open files per pid from `lsof`, reused for [`INSPECT_TTL`] since the first.
    #[cfg_attr(windows, allow(dead_code))]
    inspected: Mutex<Option<(Instant, Inspected)>>,
}

/// How long `lsof` answers are reused for processes that keep running. Which processes run
/// still comes from the `ps` listing, and a new process is inspected at once; only a session
/// switch inside a running process waits this long. One `lsof` costs about as much CPU as a
/// `ps`, and each harness asked again every two or three seconds.
#[cfg(unix)]
const INSPECT_TTL: Duration = Duration::from_secs(10);

impl ProcCache {
    pub const fn new(ttl: Duration, keep: fn(&str) -> bool) -> Self {
        ProcCache { ttl, keep, files: None, last: Mutex::new(None), inspected: Mutex::new(None) }
    }

    /// Also collect open files matching `pred` (e.g. transcripts held open by the agent).
    pub const fn with_files(mut self, pred: fn(&Path) -> bool) -> Self {
        self.files = Some(pred);
        self
    }

    pub fn get(&self) -> Vec<Proc> {
        let mut g = self.last.lock().unwrap();
        if let Some((at, v)) = g.as_ref()
            && at.elapsed() < self.ttl
        {
            return v.clone();
        }
        #[cfg(unix)]
        let (at, v) = {
            let (at, mut procs) = shared(self.keep);
            self.attach(&mut procs);
            (at, procs)
        };
        #[cfg(windows)]
        let (at, v) = list_shared(self.keep, self.files);
        *g = Some((at, v.clone()));
        v
    }

    /// Fill cwd and open files, asking `lsof` only about processes it has not answered for
    /// within [`INSPECT_TTL`].
    #[cfg(unix)]
    fn attach(&self, procs: &mut [Proc]) {
        let mut g = self.inspected.lock().unwrap();
        if g.as_ref().is_none_or(|(at, _)| at.elapsed() >= INSPECT_TTL) {
            *g = Some((Instant::now(), HashMap::new()));
        }
        let Some((_, known)) = g.as_mut() else { return };
        let missing: Vec<u32> = procs.iter().map(|p| p.pid).filter(|p| !known.contains_key(p)).collect();
        if !missing.is_empty() {
            let mut fresh = inspect(&missing, self.files);
            for pid in missing {
                known.insert(pid, fresh.remove(&pid).unwrap_or_default());
            }
        }
        known.retain(|pid, _| procs.iter().any(|p| p.pid == *pid));
        for p in procs {
            if let Some((cwd, files)) = known.get(&p.pid) {
                p.cwd.clone_from(cwd);
                p.files.clone_from(files);
            }
        }
    }
}

/// How long one `ps` listing serves every probe. The engine probes each harness every second
/// and a full listing costs about 0.1 s of CPU (most of a second of wall time) with a few
/// thousand processes; separate listings per harness added up to several per second.
#[cfg(unix)]
const SHARED_PS_TTL: Duration = Duration::from_secs(3);

/// One `ps` line split once: pid, the start-time words, the command.
#[allow(dead_code)]
struct PsLine {
    pid: u32,
    stamp: String,
    args: String,
}

#[cfg(unix)]
type Listing = std::sync::Arc<Vec<PsLine>>;

#[cfg(unix)]
static SHARED_PS: RwLock<Option<(Instant, Listing)>> = RwLock::new(None);
#[cfg(unix)]
static SHARED_PS_REFRESHING: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static SHARED_PS_COLD_INIT: Mutex<()> = Mutex::new(());

#[cfg(unix)]
struct RefreshGuard;

#[cfg(unix)]
impl Drop for RefreshGuard {
    fn drop(&mut self) {
        SHARED_PS_REFRESHING.store(false, Ordering::Release);
    }
}

/// [`list`] over a `ps` listing shared across callers (at most [`SHARED_PS_TTL`] old), with
/// the time that listing was taken. Concurrent callers share the cached listing without
/// blocking on a global mutex while `ps` executes.
#[cfg(unix)]
pub fn list_shared(keep: fn(&str) -> bool, files: Option<fn(&Path) -> bool>) -> (Instant, Vec<Proc>) {
    let (at, mut procs) = shared(keep);
    with_inspect(&mut procs, files);
    (at, procs)
}

/// The shared listing's processes that satisfy `keep`, without cwd or open files.
#[cfg(unix)]
fn shared(keep: fn(&str) -> bool) -> (Instant, Vec<Proc>) {
    let cached = {
        let g = SHARED_PS.read().unwrap_or_else(|e| e.into_inner());
        g.as_ref().map(|(at, lines)| (*at, lines.clone()))
    };
    let (at, lines) = match cached {
        Some((at, lines)) if at.elapsed() < SHARED_PS_TTL => (at, lines),
        Some((at, lines)) => {
            // Single-flight refresh without holding SHARED_PS across `ps()`; concurrent callers
            // receive the last warm snapshot immediately instead of parking worker threads.
            if SHARED_PS_REFRESHING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                let _guard = RefreshGuard;
                let fresh_at = Instant::now();
                let fresh_lines: Listing = std::sync::Arc::new(ps().lines().filter_map(split_ps_line).collect());
                let mut w = SHARED_PS.write().unwrap_or_else(|e| e.into_inner());
                *w = Some((fresh_at, fresh_lines.clone()));
                (fresh_at, fresh_lines)
            } else {
                (at, lines)
            }
        }
        None => {
            // Cold start: serialize only the initial empty-cache fill so every caller gets data.
            let _cold = SHARED_PS_COLD_INIT.lock().unwrap_or_else(|e| e.into_inner());
            let recheck = {
                let g = SHARED_PS.read().unwrap_or_else(|e| e.into_inner());
                g.as_ref().map(|(at, lines)| (*at, lines.clone()))
            };
            if let Some(hit) = recheck {
                hit
            } else {
                let fresh_at = Instant::now();
                let fresh_lines: Listing = std::sync::Arc::new(ps().lines().filter_map(split_ps_line).collect());
                let mut w = SHARED_PS.write().unwrap_or_else(|e| e.into_inner());
                *w = Some((fresh_at, fresh_lines.clone()));
                (fresh_at, fresh_lines)
            }
        }
    };
    (at, pick(&lines, keep))
}

#[cfg(windows)]
pub fn list_shared(keep: fn(&str) -> bool, files: Option<fn(&Path) -> bool>) -> (Instant, Vec<Proc>) {
    (Instant::now(), list(keep, files))
}

#[cfg(unix)]
fn ps() -> String {
    match Command::new("ps").args(["-Aww", "-o", "pid=,lstart=,command="]).env("LC_ALL", "C").output() {
        Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
        Err(_) => String::new(),
    }
}

/// All processes whose command line satisfies `keep`, with cwd (and open files matching
/// `files`) resolved.
#[cfg(unix)]
pub fn list(keep: fn(&str) -> bool, files: Option<fn(&Path) -> bool>) -> Vec<Proc> {
    let lines: Vec<PsLine> = ps().lines().filter_map(split_ps_line).collect();
    let mut procs = pick(&lines, keep);
    with_inspect(&mut procs, files);
    procs
}

#[cfg(unix)]
fn pick(lines: &[PsLine], keep: fn(&str) -> bool) -> Vec<Proc> {
    #[allow(unused_mut)]
    let mut procs: Vec<Proc> = lines.iter().filter(|l| keep(&l.args)).filter_map(PsLine::to_proc).collect();
    #[cfg(target_os = "linux")]
    for p in &mut procs {
        if let Some(argv) = read_linux_cmdline(p.pid) {
            p.argv = argv;
        }
    }
    procs
}

#[cfg(unix)]
fn with_inspect(procs: &mut [Proc], files: Option<fn(&Path) -> bool>) {
    if procs.is_empty() {
        return;
    }
    let mut info = inspect(&procs.iter().map(|p| p.pid).collect::<Vec<_>>(), files);
    for p in procs {
        if let Some((cwd, files)) = info.remove(&p.pid) {
            p.cwd = cwd;
            p.files = files;
        }
    }
}

#[cfg(windows)]
fn raw_procs() -> Vec<(u32, String)> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };

    let mut procs = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return procs;
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            cntUsage: 0,
            th32ProcessID: 0,
            th32DefaultHeapID: 0,
            th32ModuleID: 0,
            cntThreads: 0,
            th32ParentProcessID: 0,
            pcPriClassBase: 0,
            dwFlags: 0,
            szExeFile: [0; 260],
        };

        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
                procs.push((entry.th32ProcessID, exe));
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
    }
    procs
}

#[cfg(windows)]
pub fn list(keep: fn(&str) -> bool, _files: Option<fn(&Path) -> bool>) -> Vec<Proc> {
    let now = crate::util::now_ms();
    let mut procs: Vec<Proc> = raw_procs()
        .into_iter()
        .filter_map(|(pid, args)| {
            keep(&args).then(|| Proc { pid, start_ms: now, args, argv: Vec::new(), cwd: None, files: Vec::new() })
        })
        .collect();
    // `lsof` has no Windows equivalent worth shelling out to; the CWD comes from the PEB.
    // Open-file mapping (minimax's precise pid pick, pi step 2) degrades to argv heuristics.
    for p in &mut procs {
        p.cwd = process_cwd(p.pid);
    }
    procs
}

#[cfg(windows)]
fn process_cwd(pid: u32) -> Option<PathBuf> {
    (pid == std::process::id()).then(|| std::env::current_dir().ok()).flatten()
}

/// `  123 Fri Oct  2 12:02:01 2026     /usr/bin/foo --bar`
#[cfg(test)]
fn parse_ps_line(line: &str) -> Option<Proc> {
    split_ps_line(line)?.to_proc()
}

#[allow(dead_code)]
fn split_ps_line(line: &str) -> Option<PsLine> {
    let mut it = line.split_whitespace();
    let pid: u32 = it.next()?.parse().ok()?;
    let parts: Vec<&str> = it.by_ref().take(5).collect();
    if parts.len() < 5 {
        return None;
    }
    let stamp = format!("{} {} {} {}", parts[1], parts[2], parts[3], parts[4]);
    let args = it.collect::<Vec<_>>().join(" ");
    Some(PsLine { pid, stamp, args })
}

#[allow(dead_code)]
impl PsLine {
    /// The start time is parsed only for the lines a probe keeps.
    fn to_proc(&self) -> Option<Proc> {
        let start = chrono::NaiveDateTime::parse_from_str(&self.stamp, "%b %d %H:%M:%S %Y").ok()?;
        let start_ms = chrono::TimeZone::from_local_datetime(&chrono::Local, &start).single()?.timestamp_millis();
        Some(Proc { pid: self.pid, start_ms, args: self.args.clone(), argv: Vec::new(), cwd: None, files: Vec::new() })
    }
}

/// Parse NUL-delimited command-line bytes (as from `/proc/<pid>/cmdline`).
///
/// Linux `/proc/<pid>/cmdline` represents argv as NUL-terminated strings.
/// Preserves empty arguments while stripping the trailing NUL terminator.
#[cfg(any(target_os = "linux", test))]
fn parse_cmdline(bytes: &[u8]) -> Vec<String> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let trimmed = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    if trimmed.is_empty() {
        return vec![String::new()];
    }
    trimmed.split(|&b| b == 0).map(|slice| String::from_utf8_lossy(slice).into_owned()).collect()
}

#[cfg(target_os = "linux")]
fn read_linux_cmdline(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv = parse_cmdline(&bytes);
    (!argv.is_empty()).then_some(argv)
}

#[allow(dead_code)]
type Inspected = HashMap<u32, (Option<PathBuf>, Vec<PathBuf>)>;

#[cfg(unix)]
fn inspect(pids: &[u32], files: Option<fn(&Path) -> bool>) -> Inspected {
    #[cfg(target_os = "linux")]
    {
        pids.iter()
            .map(|p| {
                let cwd = std::fs::read_link(format!("/proc/{p}/cwd")).ok();
                let open = files
                    .and_then(|pred| {
                        let rd = std::fs::read_dir(format!("/proc/{p}/fd")).ok()?;
                        Some(
                            rd.flatten()
                                .filter_map(|e| std::fs::read_link(e.path()).ok())
                                .filter(|f| pred(f))
                                .collect(),
                        )
                    })
                    .unwrap_or_default();
                (*p, (cwd, open))
            })
            .collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let list = pids.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
        // Numbered descriptors only: skipping txt/mem mappings keeps lsof fast.
        // `-O -b -w -n -P` skips kernel-blocking FS calls, DNS lookups, and port-name resolution.
        let fds = if files.is_some() { "cwd,0-65535" } else { "cwd" };
        let args = ["-O", "-b", "-w", "-n", "-P", "-a", "-d", fds, "-Ffn", "-p", &list];
        let out =
            Command::new("lsof").args(args).output().or_else(|_| Command::new("/usr/sbin/lsof").args(args).output());
        let Ok(out) = out else {
            return HashMap::new();
        };
        parse_lsof(&String::from_utf8_lossy(&out.stdout), files)
    }
}

/// `lsof -Ffn` field output: `p<pid>`, then per descriptor `f<fd>` and `n<name>`.
#[allow(dead_code)]
fn parse_lsof(out: &str, files: Option<fn(&Path) -> bool>) -> Inspected {
    let mut map: Inspected = HashMap::new();
    let (mut pid, mut fd) = (None::<u32>, String::new());
    for l in out.lines() {
        match l.split_at_checked(1) {
            Some(("p", v)) => pid = v.parse().ok(),
            Some(("f", v)) => fd = v.to_owned(),
            Some(("n", name)) => {
                let Some(pid) = pid else { continue };
                let slot = map.entry(pid).or_default();
                if fd == "cwd" {
                    slot.0 = Some(PathBuf::from(name));
                } else if files.is_some_and(|pred| pred(Path::new(name))) {
                    slot.1.push(PathBuf::from(name));
                }
            }
            _ => {}
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ps_lines() {
        let p = parse_ps_line("  4242 Fri Oct  2 12:02:01 2026     bun /x/bin/omp --resume /s/a.jsonl").unwrap();
        assert_eq!(p.pid, 4242);
        assert!(p.start_ms > 1_790_000_000_000);
        assert_eq!(p.args, "bun /x/bin/omp --resume /s/a.jsonl");
        assert_eq!(p.arg_after("--resume"), Some("/s/a.jsonl"));
        assert_eq!(parse_ps_line("garbage"), None);
    }

    #[test]
    #[cfg(unix)]
    fn finds_this_test_process_with_cwd() {
        fn me(args: &str) -> bool {
            args.contains("uniflo_core") || args.contains("procs::")
        }
        let found = list(me, None);
        let mine = found.iter().find(|p| p.pid == std::process::id()).expect("own process listed");
        assert_eq!(mine.cwd.as_deref(), std::env::current_dir().ok().as_deref());
        assert!((crate::util::now_ms() - mine.start_ms) < 600_000);
    }

    #[test]
    #[cfg(unix)]
    fn shared_listing_serves_repeated_probes() {
        fn me(args: &str) -> bool {
            args.contains("uniflo_core") || args.contains("procs::")
        }
        let (at, found) = list_shared(me, None);
        assert!(found.iter().any(|p| p.pid == std::process::id()));
        if at.elapsed() < SHARED_PS_TTL / 2 {
            let (again, _) = list_shared(me, None);
            assert_eq!(again, at, "a probe within the TTL reuses the listing");
        }
    }

    #[test]
    #[cfg(unix)]
    fn cache_reuses_lsof_answers_for_running_processes() {
        fn me(args: &str) -> bool {
            args.contains("uniflo_core") || args.contains("procs::")
        }
        fn marker(p: &Path) -> bool {
            p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("uniflo-procs-memo"))
        }
        let dir = tempfile::tempdir().unwrap();
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
        let files = |v: Vec<Proc>| {
            let mine = v.into_iter().find(|p| p.pid == std::process::id()).expect("own process listed");
            mine.files.iter().map(|f| canon(f)).collect::<Vec<_>>()
        };
        let a = dir.path().join("uniflo-procs-memo-a.jsonl");
        let _a = std::fs::File::create(&a).unwrap();
        let cache = ProcCache::new(Duration::ZERO, me).with_files(marker);
        assert_eq!(files(cache.get()), vec![canon(&a)]);
        let b = dir.path().join("uniflo-procs-memo-b.jsonl");
        let _b = std::fs::File::create(&b).unwrap();
        // Listed again (zero TTL), but the running process's lsof answer is reused.
        assert_eq!(files(cache.get()), vec![canon(&a)]);
    }

    #[test]
    #[cfg(windows)]
    fn finds_this_test_process_on_windows() {
        fn all(_: &str) -> bool {
            true
        }
        let found = list(all, None);
        let mine = found.iter().find(|p| p.pid == std::process::id()).expect("current test process listed");
        // PEB read: harness session mapping depends on this being Some.
        assert_eq!(mine.cwd.as_deref(), std::env::current_dir().ok().as_deref());
    }

    #[test]
    #[cfg(unix)]
    fn open_files_of_this_process() {
        fn me(args: &str) -> bool {
            args.contains("uniflo_core") || args.contains("procs::")
        }
        fn marker(p: &Path) -> bool {
            p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("uniflo-procs-probe"))
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("uniflo-procs-probe.jsonl");
        let _held = std::fs::File::create(&path).unwrap();
        let found = list(me, Some(marker));
        let mine = found.iter().find(|p| p.pid == std::process::id()).expect("own process listed");
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
        assert_eq!(mine.files.iter().map(|f| canon(f)).collect::<Vec<_>>(), vec![canon(&path)]);
    }

    #[test]
    fn parses_lsof_fields() {
        fn jsonl(p: &Path) -> bool {
            p.extension().is_some_and(|e| e == "jsonl")
        }
        let out = "p10\nfcwd\nn/work/a\nf3\nn/s/x.jsonl\nf4\nn/s/y.log\np11\nfcwd\nn/work/b\n";
        let m = parse_lsof(out, Some(jsonl));
        assert_eq!(m[&10], (Some(PathBuf::from("/work/a")), vec![PathBuf::from("/s/x.jsonl")]));
        assert_eq!(m[&11], (Some(PathBuf::from("/work/b")), vec![]));
        assert!(parse_lsof(out, None)[&10].1.is_empty());
    }

    #[test]
    fn arg_after_variants() {
        let p = Proc {
            pid: 100,
            start_ms: 1000,
            args: "omp --resume /tmp/work space/session.jsonl --model=gpt4".into(),
            argv: vec![
                "omp".into(),
                "--resume".into(),
                "/tmp/work space/session.jsonl".into(),
                "--model=gpt4".into(),
                "--empty-eq=".into(),
                "--empty-plain".into(),
                "".into(),
                "--trailing".into(),
            ],
            cwd: None,
            files: vec![],
        };
        assert_eq!(p.arg_after("--resume"), Some("/tmp/work space/session.jsonl"));
        assert_eq!(p.arg_after("--model"), Some("gpt4"));
        assert_eq!(p.arg_after("--empty-eq"), Some(""));
        assert_eq!(p.arg_after("--empty-plain"), Some(""));
        assert_eq!(p.arg_after("--missing"), None);
        assert_eq!(p.arg_after("--trailing"), None);
        assert_eq!(p.arg_after("--res"), None);

        let p_fallback = Proc {
            pid: 101,
            start_ms: 1000,
            args: "omp --resume /tmp/simple.jsonl --other=val".into(),
            argv: vec![],
            cwd: None,
            files: vec![],
        };
        assert_eq!(p_fallback.arg_after("--resume"), Some("/tmp/simple.jsonl"));
        assert_eq!(p_fallback.arg_after("--other"), Some("val"));
        assert_eq!(p_fallback.arg_after("--missing"), None);
    }

    #[test]
    fn parses_proc_cmdline_nul_boundaries() {
        let bytes = b"bun\0/bin/omp\0--resume\0/tmp/work space/session.jsonl\0--flag=with space\0";
        let argv = parse_cmdline(bytes);
        assert_eq!(argv, vec!["bun", "/bin/omp", "--resume", "/tmp/work space/session.jsonl", "--flag=with space"]);

        let empty_args = b"cmd\0\0--opt\0\0";
        assert_eq!(parse_cmdline(empty_args), vec!["cmd", "", "--opt", ""]);

        assert_eq!(parse_cmdline(b"\0"), vec![""]);
        assert_eq!(parse_cmdline(b"foo\0bar"), vec!["foo", "bar"]);
        assert_eq!(parse_cmdline(b""), Vec::<String>::new());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn linux_discovers_child_with_spaced_resume_arg() {
        let space_val = "/tmp/uniflo test space/session.jsonl";
        let child = std::process::Command::new("sh")
            .args(["-c", "read -r line", "sh", "--resume", space_val, &format!("--resume-eq={space_val}")])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("spawn synthetic child");
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut guard = KillOnDrop(child);
        let pid = guard.0.id();

        std::thread::sleep(Duration::from_millis(50));

        fn matches_test_proc(args: &str) -> bool {
            args.contains("uniflo test space")
        }
        let found = list(matches_test_proc, None);
        let child_proc = found.iter().find(|p| p.pid == pid).expect("child process discovered by list");

        assert_eq!(child_proc.arg_after("--resume"), Some(space_val));
        assert_eq!(child_proc.arg_after("--resume-eq"), Some(space_val));
        assert_eq!(child_proc.arg_after("--missing-flag"), None);

        let _ = guard.0.kill();
        let _ = guard.0.wait();
    }
}

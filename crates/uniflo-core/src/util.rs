//! Small helpers shared by adapters: timestamps, text extraction, home paths.

use serde_json::Value;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Stage one complete replacement next to its destination. A timer and a manual
/// save can overlap even within one process. Never truncate another writer's file.
pub(crate) fn replace_file(
    path: &std::path::Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::fs::{self, OpenOptions};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);

    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::{Foundation::GENERIC_WRITE, Storage::FileSystem::DELETE};
        options.access_mode(GENERIC_WRITE | DELETE);
    }
    let (tmp, mut file) = loop {
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(".uniflo.{}.{seq}.tmp", std::process::id()));
        if tmp == path {
            continue;
        }
        match options.open(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = write(&mut file).and_then(|()| {
        #[cfg(windows)]
        if rename_open_file(&file, path)? {
            return Ok(());
        }
        drop(file);
        fs::rename(&tmp, path)
    });
    result.inspect_err(|_| {
        let _ = fs::remove_file(tmp);
    })
}

/// MoveFileExW can leave a name pending deletion while a reader holds the old
/// snapshot. Request POSIX replacement first so new opens see the new file at once.
/// Fall back to std::fs::rename on systems without FileRenameInfoEx.
#[cfg(windows)]
fn rename_open_file(file: &std::fs::File, path: &std::path::Path) -> std::io::Result<bool> {
    use std::io::{Error, ErrorKind};
    use std::mem::{offset_of, size_of};
    use std::os::windows::{ffi::OsStrExt, io::AsRawHandle};
    use windows_sys::Win32::Foundation::{ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED};
    use windows_sys::Win32::Storage::FileSystem::{FILE_RENAME_INFO, FileRenameInfoEx, SetFileInformationByHandle};
    use windows_sys::Win32::System::WindowsProgramming::{
        FILE_RENAME_FLAG_POSIX_SEMANTICS, FILE_RENAME_FLAG_REPLACE_IF_EXISTS,
    };

    let name: Vec<u16> = std::path::absolute(path)?.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let bytes = std::mem::size_of_val(name.as_slice());
    let offset = offset_of!(FILE_RENAME_INFO, FileName);
    let size =
        u32::try_from((offset + bytes).max(size_of::<FILE_RENAME_INFO>())).map_err(|_| ErrorKind::InvalidInput)?;
    // The header contains a HANDLE. Use pointer-aligned, zeroed storage, including
    // the null root handle and the variable-length UTF-16 tail counted in bytes.
    let mut storage = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: storage covers the header and every code unit, and remains alive
    // along with the file handle for the entire synchronous system call.
    let ok = unsafe {
        (*info).Anonymous.Flags = FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS;
        (*info).FileNameLength = bytes as u32;
        name.as_ptr().copy_to_nonoverlapping(storage.as_mut_ptr().cast::<u8>().add(offset).cast(), name.len());
        SetFileInformationByHandle(file.as_raw_handle(), FileRenameInfoEx, info.cast(), size)
    };
    if ok != 0 {
        return Ok(true);
    }
    let error = Error::last_os_error();
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_INVALID_FUNCTION | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED) => Ok(false),
        _ => Err(error),
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

pub fn home() -> PathBuf {
    std::env::var_os("UNIFLO_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// `var` as a path, ignored under `UNIFLO_HOME` unless the path sits inside it.
pub fn env_dir(var: &str) -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os(var).filter(|v| !v.is_empty())?);
    let sandboxed = std::env::var_os("UNIFLO_HOME").is_some_and(|v| !v.is_empty());
    (!sandboxed || p.starts_with(home())).then_some(p)
}

/// Parse an RFC 3339 string, or a unix number in seconds / milliseconds, to epoch ms.
pub fn ts(v: &Value) -> Option<i64> {
    match v {
        Value::String(s) => ts_str(s),
        Value::Number(n) => {
            let f = n.as_f64()?;
            Some(if f > 1e11 { f as i64 } else { (f * 1000.0) as i64 })
        }
        _ => None,
    }
}

pub fn ts_str(s: &str) -> Option<i64> {
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(d.timestamp_millis());
    }
    // Naive "YYYY-MM-DD HH:MM:SS(.fff)" is treated as UTC.
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f").ok().map(|d| d.and_utc().timestamp_millis())
}

pub fn file_mtime_ms(md: &std::fs::Metadata) -> i64 {
    md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as i64)
}

pub fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

pub fn string_of(v: &Value, key: &str) -> Option<String> {
    str_of(v, key).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Concatenate the text of a message `content` that is either a string or an array of
/// blocks (`{type:"text",text}` / `{text}` / plain strings). Non-text blocks become `[type]`.
pub fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                append_text_block(&mut out, item);
            }
            out
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Append one array element, omitting empty blocks and separating visible ones
/// by newlines. Objects outside arrays still use the JSON fallback in `text_of`.
pub fn append_text_block(out: &mut String, item: &Value) {
    let owned;
    let piece = match item {
        Value::String(s) => s.as_str(),
        Value::Object(o) => {
            if let Some(t) = o.get("text").and_then(Value::as_str) {
                t
            } else if let Some(t) = o.get("content") {
                owned = text_of(t);
                &owned
            } else if let Some(t) = o.get("type").and_then(Value::as_str) {
                owned = format!("[{t}]");
                &owned
            } else {
                return;
            }
        }
        _ => return,
    };
    if !piece.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(piece);
    }
}

/// JSON-encoded tool arguments arrive as strings in several harnesses; decode when possible.
pub fn json_arg(v: &Value) -> Value {
    match v {
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| v.clone()),
        Value::Null => Value::Object(Default::default()),
        _ => v.clone(),
    }
}

/// One-line preview: collapse whitespace, cut to `max` chars.
pub fn preview(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(max.min(s.len()));
    let mut n = 0;
    let mut space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if space {
            out.push(' ');
            n += 1;
            space = false;
        }
        if n >= max {
            out.push('…');
            break;
        }
        out.push(ch);
        n += 1;
    }
    out
}

/// Whether a process id is alive.
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: kill with signal 0 performs only the permission/existence check.
        let r = unsafe { libc::kill(pid as libc::pid_t, 0) };
        r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = unsafe { GetExitCodeProcess(handle, &mut code) };
        unsafe { CloseHandle(handle) };
        ok != 0 && code == 259 // 259 is STILL_ACTIVE
    }
}

/// Keeps this process's stdin / stdout / stderr out of processes it spawns from now on.
///
/// Windows spawns with `bInheritHandles`, so a detached child would also inherit these handles;
/// when they are a caller's pipes, the caller waits for EOF until that child exits.
#[cfg(windows)]
pub fn stdio_not_inheritable() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: only the inherit flag of a handle this process owns changes; a missing std
        // handle comes back null or invalid and SetHandleInformation rejects it.
        unsafe { SetHandleInformation(GetStdHandle(id), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Hand the pages of freed heap blocks back to the OS. The allocator keeps them for reuse, so
/// after a burst (the initial index, a ledger build, a cache save) a long-running process would
/// otherwise stay at its peak footprint. Takes tens of milliseconds; call it after bursts, not
/// on a hot path.
pub fn trim_heap() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        // SAFETY: a null zone means every malloc zone; a zero goal releases as much as possible.
        unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: glibc's trim only returns free memory; live allocations are untouched.
        unsafe { libc::malloc_trim(0) };
    }
}

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x08000000;

/// Creates a `std::process::Command` that runs silently without popping up a console window on Windows.
#[allow(unused_mut)]
pub fn silent_cmd(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

#[cfg(test)]
#[test]
fn failed_outer_write_preserves_the_inner_commit() {
    use std::io::{Error, Write};
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("cache");
    let result = replace_file(&dest, |outer| {
        outer.write_all(b"unfinished")?;
        replace_file(&dest, |inner| inner.write_all(b"committed"))?;
        outer.write_all(b"partial")?;
        Err(Error::other("injected write failure"))
    });
    assert_eq!(result.unwrap_err().to_string(), "injected write failure");
    assert_eq!(std::fs::read(dest).unwrap(), b"committed");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timestamps() {
        assert_eq!(ts(&json!("2026-10-02T12:00:00.123Z")), Some(1790942400123));
        assert_eq!(ts(&json!("2026-10-02T20:00:00+08:00")), Some(1790942400000));
        assert_eq!(ts(&json!(1790942400123i64)), Some(1790942400123));
        assert_eq!(ts(&json!(1790942400.5)), Some(1790942400500));
        assert_eq!(ts(&json!("2026-10-02 12:00:00")), Some(1790942400000));
        assert_eq!(ts(&json!("nope")), None);
    }

    #[test]
    fn text_extraction() {
        assert_eq!(text_of(&json!("a")), "a");
        assert_eq!(text_of(&json!([{"type":"text","text":"a"},{"type":"image"},"b",{"text":""}])), "a\n[image]\nb");
        assert_eq!(text_of(&json!([{"type":"tool_result","content":[{"type":"text","text":"x"}]}])), "x");
    }

    #[test]
    fn previews() {
        assert_eq!(preview("  hello \n\n world  ", 50), "hello world");
        assert_eq!(preview("abcdef", 3), "abc…");
        assert_eq!(preview("你好世界", 2), "你好…");
    }

    #[test]
    fn json_args() {
        assert_eq!(json_arg(&json!("{\"a\":1}")), json!({"a":1}));
        assert_eq!(json_arg(&json!("plain")), json!("plain"));
    }

    #[test]
    fn own_pid_is_alive() {
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(0));
    }
}

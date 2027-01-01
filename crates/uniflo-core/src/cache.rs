//! On-disk index cache: cursors + session snapshots, so a restart only reads new bytes.

use crate::adapter::Cursor;
use crate::status::StatusTracker;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uniflo_schema::Session;

#[derive(Debug, Serialize, Deserialize)]
pub struct CacheFile {
    pub tag: String,
    pub sources: Vec<CachedSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedSource {
    pub harness: String,
    pub path: PathBuf,
    pub cursor: Cursor,
    pub sessions: Vec<CachedSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedSession {
    pub session: Session,
    pub tracker: StatusTracker,
    pub title_rank: u8,
}

/// Uniflo's cache directory; see [`crate::paths::cache_dir`] (`UNIFLO_HOME` / `UNIFLO_CACHE_DIR`).
pub fn dir() -> PathBuf {
    crate::paths::cache_dir()
}

pub fn default_path() -> PathBuf {
    dir().join("index-v1.json")
}

/// Load a cache written with the same `tag`; anything else is ignored (decoders changed).
pub fn load(path: &Path, tag: &str) -> HashMap<PathBuf, CachedSource> {
    let Ok(bytes) = std::fs::read(path) else { return HashMap::new() };
    match serde_json::from_slice::<CacheFile>(&bytes) {
        Ok(f) if f.tag == tag => f.sources.into_iter().map(|s| (s.path.clone(), s)).collect(),
        _ => HashMap::new(),
    }
}

/// Atomic write (temp file + rename).
pub fn save(path: &Path, file: &CacheFile) -> Result<()> {
    save_json(path, file)
}

// Write-only view of the existing v1 format. Do not deep-copy all session
// strings, or retain the entire encoded index while replacing the old file.
#[derive(Serialize)]
pub(crate) struct Snapshot<'a> {
    pub tag: &'a str,
    pub sources: Vec<SnapshotSource>,
}

#[derive(Serialize)]
pub(crate) struct SnapshotSource {
    pub harness: &'static str,
    pub path: PathBuf,
    pub cursor: Cursor,
    pub sessions: Vec<SnapshotSession>,
}

#[derive(Serialize)]
pub(crate) struct SnapshotSession {
    #[serde(serialize_with = "without_pid")]
    pub session: Arc<Session>,
    pub tracker: StatusTracker,
    pub title_rank: u8,
}

fn without_pid<S: serde::Serializer>(session: &Session, serializer: S) -> Result<S::Ok, S::Error> {
    if session.pid.is_none() {
        session.serialize(serializer)
    } else {
        Session { pid: None, ..session.clone() }.serialize(serializer)
    }
}

pub(crate) fn save_json(path: &Path, value: &impl Serialize) -> Result<()> {
    crate::util::replace_file(path, |out| {
        let mut writer = BufWriter::with_capacity(128 * 1024, out);
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()
    })
    .with_context(|| format!("save {}", path.display()))
}

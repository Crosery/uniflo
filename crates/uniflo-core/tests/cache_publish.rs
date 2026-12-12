//! A daemon tick and an explicit snapshot may save the same cache in the same process.
use std::fs;
use std::path::Path;
use std::sync::Barrier;
use uniflo_core::cache::{self, CacheFile};
use uniflo_core::usage::{UsageIndex, store};

fn save(path: &Path, tag: &str, ledger: bool) -> anyhow::Result<()> {
    if ledger {
        store::save(path, tag, &UsageIndex::default())
    } else {
        cache::save(path, &CacheFile { tag: tag.to_owned(), sources: vec![] })
    }
}

fn check_staging(ledger: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(if ledger { "usage-v1.json" } else { "index-v1.json" });
    // Freeze writer A immediately before its rename. Writer B must never take its file.
    let pid = std::process::id();
    let staged = if ledger {
        path.with_file_name(format!(".usage-v1.json.tmp.{pid}"))
    } else {
        path.with_extension(format!("tmp.{pid}"))
    };
    fs::write(&staged, b"another writer").unwrap();
    save(&path, "committed", ledger).unwrap();
    assert_eq!(fs::read(&staged).expect("another writer lost its staging file"), b"another writer");
    assert_eq!(fs::read(&path).unwrap(), br#"{"tag":"committed","sources":[]}"#);
    fs::rename(staged, path).unwrap();
}

#[test]
fn index_save_cannot_steal_an_in_flight_snapshot() {
    check_staging(false);
}

#[test]
fn ledger_save_cannot_steal_an_in_flight_snapshot() {
    check_staging(true);
}

#[test]
fn failed_replacements_leave_no_staging_files() {
    for ledger in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("occupied");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("keep"), b"prior").unwrap();
        assert!(save(&dest, "new", ledger).is_err());
        assert_eq!(fs::read(dest.join("keep")).unwrap(), b"prior");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn simultaneous_saves_only_publish_complete_snapshots() {
    const WRITERS: usize = 16;
    const ROUNDS: usize = 16;
    let barrier = Barrier::new(WRITERS);
    for ledger in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("nested/cache.json");
        let tags: Vec<_> = (1..=WRITERS).map(|i| format!("{i}:{}", "x".repeat(i * 1024))).collect();
        let outputs: Vec<_> = tags.iter().map(|tag| format!(r#"{{"tag":"{tag}","sources":[]}}"#)).collect();
        std::thread::scope(|scope| {
            for tag in &tags {
                let (dest, barrier, outputs) = (&dest, &barrier, &outputs);
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..ROUNDS {
                        save(dest, tag, ledger).unwrap();
                        let visible = fs::read_to_string(dest).unwrap();
                        assert!(outputs.contains(&visible), "partial or interleaved cache");
                    }
                });
            }
        });
        assert_eq!(fs::read_dir(dest.parent().unwrap()).unwrap().count(), 1);
    }
}

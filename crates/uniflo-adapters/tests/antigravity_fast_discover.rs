#![cfg(feature = "antigravity")]

//! Regression & performance test for Antigravity targeted discovery (`LineDecoder::discover`).
//!
//! Previously, `JsonlAdapter::discover()` fell back to a generic depth-4 recursive walk over
//! `~/.gemini/antigravity-cli/brain`, scanning hundreds of thousands of `.system_generated/steps/*`
//! subdirectories on every 30-second rescan and pinning a CPU core.

use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uniflo_adapters::antigravity::Antigravity;
use uniflo_core::procs::ProcCache;
use uniflo_core::{Adapter, JsonlAdapter};

#[test]
fn antigravity_discover_skips_step_subtrees_and_finds_only_canonical_transcripts() {
    let dir = tempfile::tempdir().unwrap();
    let brain_a = dir.path().join("antigravity-cli/brain");
    let brain_b = dir.path().join("antigravity/brain");
    fs::create_dir_all(&brain_a).unwrap();
    fs::create_dir_all(&brain_b).unwrap();

    let mut expected = Vec::new();
    for i in 0..12 {
        let conv = brain_a.join(format!("conv-{i}"));
        let logs = conv.join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        let tx = logs.join("transcript.jsonl");
        fs::write(&tx, "{}\n").unwrap();
        expected.push(tx);

        // Populate thousands of `.system_generated/steps/<k>` directories that previously
        // dominated recursive `walk()` runtime.
        let steps_root = conv.join(".system_generated/steps");
        for step in 0..200 {
            let step_dir = steps_root.join(format!("{step}"));
            fs::create_dir_all(&step_dir).unwrap();
            if step == 0 {
                // Ensure a stray transcript.jsonl inside steps/ or non-canonical dirs is ignored.
                let bogus_logs = step_dir.join("logs");
                fs::create_dir_all(&bogus_logs).unwrap();
                fs::write(bogus_logs.join("transcript.jsonl"), "{}\n").unwrap();
            }
        }
    }

    let conv_b = brain_b.join("ide-conv-1");
    let logs_b = conv_b.join(".system_generated/logs");
    fs::create_dir_all(&logs_b).unwrap();
    let tx_b = logs_b.join("transcript.jsonl");
    fs::write(&tx_b, "{}\n").unwrap();
    expected.push(tx_b);

    // Conversation directory without a transcript.jsonl must be ignored cleanly.
    fs::create_dir_all(brain_a.join("empty-conv/.system_generated/steps/1")).unwrap();
    // Plain file sitting directly under brain/ must be ignored cleanly.
    fs::write(brain_a.join("README.txt"), "ignore me").unwrap();

    let adapter = JsonlAdapter::new(Antigravity::new(vec![brain_a, brain_b], None));

    let t0 = Instant::now();
    let mut found = adapter.discover();
    let elapsed = t0.elapsed();

    found.sort();
    expected.sort();
    assert_eq!(found, expected);
    assert!(
        elapsed < Duration::from_secs(1),
        "targeted discover should skip 2,400+ step dirs in single-digit ms, took {elapsed:?}"
    );
}

#[test]
fn proc_cache_concurrent_shared_reads_do_not_deadlock() {
    fn keep_nothing(_args: &str) -> bool {
        false
    }
    let cache = Arc::new(ProcCache::new(Duration::from_secs(3), keep_nothing));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let c = cache.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..10 {
                let list = c.get();
                assert!(list.is_empty());
            }
        }));
    }
    for h in handles {
        h.join().expect("worker thread must not panic");
    }
}

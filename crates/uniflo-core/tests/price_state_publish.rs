use uniflo_core::pricing::{Pricing, sync};

#[test]
fn replacing_sync_state_surfaces_failure_without_replacing_prices() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(sync::STATE_FILE);
    let pricing = Pricing::new(Some(dir.path().to_owned()));
    for (stamp, error) in [(1, None), (2, Some("source unavailable")), (3, None)] {
        let state =
            sync::SyncState { last_attempt: Some(stamp), error: error.map(str::to_owned), ..Default::default() };
        let bytes = serde_json::to_vec_pretty(&state).unwrap();
        sync::write_atomic(&path, &bytes).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(sync::load_state(dir.path()), state);
        pricing.reload();
        let status = pricing.status(stamp);
        assert_eq!(status.last_attempt, Some(stamp));
        assert_eq!(status.error.as_deref(), error);
    }
}

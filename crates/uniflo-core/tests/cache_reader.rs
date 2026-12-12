//! Keep an old file open across replacements, including on Windows.
use std::io::Read;
use uniflo_core::cache::{self, CacheFile};

#[test]
fn existing_reader_keeps_its_version_while_fresh_opens_see_the_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("缓存 with spaces.json");
    let save = |tag: &str| cache::save(&path, &CacheFile { tag: tag.into(), sources: vec![] }).unwrap();
    save("first");
    let mut previous = std::fs::File::open(&path).unwrap();
    for tag in ["next", "last"] {
        save(tag);
        let fresh: CacheFile = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(fresh.tag, tag);
    }
    let mut data = Vec::new();
    previous.read_to_end(&mut data).unwrap();
    assert_eq!(serde_json::from_slice::<CacheFile>(&data).unwrap().tag, "first");
}

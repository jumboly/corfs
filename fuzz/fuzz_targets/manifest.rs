#![no_main]
//! The collection manifest parser (a hand-written JSON parser, spec/collection.md §3)
//! over untrusted bytes: it must return a manifest or an error, never panic, loop or
//! allocate without bound. A manifest that parses is opened as a remote collection
//! whose archives all fail to open, and looked up and listed along the paths of its
//! rows, which exercises the routing (the rows' own directories need no archive).
use corfs::Archive;
use corfs::collection::Manifest;
use corfs::remote::RemoteOptions;
use corfs_fuzz::MemSource;
use libfuzzer_sys::fuzz_target;
use std::ops::ControlFlow;

fuzz_target!(|data: &[u8]| {
    let Ok(m) = Manifest::parse(data) else {
        return;
    };
    let a = Archive::open_collection_remote(
        data,
        |_| -> corfs::Result<MemSource> { Ok(MemSource(Vec::new())) },
        RemoteOptions::for_collection(),
    )
    .expect("a manifest that parses opens");
    for r in &m.rows {
        let mut p = r.path.clone();
        for q in [p.clone(), format!("{p}/x"), p.to_ascii_uppercase()] {
            let _ = (a.stat(&q), a.get(&q), a.stored_path(&q), a.read_dir(&q));
            let _ = a.list(&q, None, Some(("a", corfs::Kind::Dir)), |_, _| {
                ControlFlow::<()>::Continue(())
            });
        }
        while let Some((parent, _)) = p.rsplit_once('/') {
            p = parent.to_owned();
            assert!(matches!(a.stat(&p), Ok(Some(corfs::Stat::Dir))), "{p:?}");
        }
    }
});

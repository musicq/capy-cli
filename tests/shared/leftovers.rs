//! What a test has to clear away because it ended capy with SIGKILL: such a process can't do it itself. For the tests
//! that run the real binary.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, Instant};

/// Remove the folders that commands of the threads in this CAPY_HOME had for temporary files, and then `dir`, which has
/// everything else of the test in it. Call it when the processes are gone
pub fn clear(home: &Path, dir: &Path) {
    let names = ["threads", "run"].map(|name| home.join(name));
    let entries = names.iter().flat_map(fs::read_dir).flatten().flatten();
    let ids: BTreeSet<String> = entries
        .filter_map(|entry| {
            let path = entry.path();
            let id = path.file_stem()?.to_str()?;
            uuid::Uuid::parse_str(id).ok()?;
            Some(id.to_string())
        })
        .collect();
    for id in ids {
        // As src/sandbox.rs names it, after the random end of the id: no other thread has the same
        let _ = fs::remove_dir_all(format!("/tmp/capy-t-{}", &id[id.len() - 10..]));
    }
    // What a killed process had started can still write a file while the folder is removed. TempDir tries only once
    let start = Instant::now();
    while let Err(e) = fs::remove_dir_all(dir)
        && e.kind() != ErrorKind::NotFound
        && start.elapsed() < Duration::from_secs(10)
    {
        std::thread::sleep(Duration::from_millis(10));
    }
}

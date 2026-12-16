//! With `CheckingAllocator` installed, a log call whose argument allocates in `Display` is
//! marked and counted, and a clean one is not.
//!
//! Run with `cargo test --features check-alloc`. Its own test binary, since it installs the
//! global allocator and the logger.

#![cfg(feature = "check-alloc")]

use std::fmt;
use std::fs;

use dont_stop_me_now::{Builder, CheckingAllocator, FileOptions, allocating_log_calls};

#[global_allocator]
static ALLOCATOR: CheckingAllocator = CheckingAllocator::system();

/// Builds a `String` in `Display`, like many error types do.
struct Allocates(u32);

impl fmt::Display for Allocates {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let text = format!("code {}", self.0);
        f.write_str(&text)
    }
}

#[test]
fn marks_the_log_calls_that_allocate() {
    let dir = std::env::temp_dir().join(format!("dont-stop-me-now-check-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("test.log");
    let handle = Builder::new(log::LevelFilter::Info)
        .file(FileOptions::new(&path))
        .start()
        .unwrap();

    log::warn!("clean {}", 1u32);
    log::warn!("dirty {}", Allocates(5));
    log::warn!("clean {}", 2u32);

    handle.flush();
    drop(handle);
    let text = fs::read_to_string(&path).unwrap();
    fs::remove_dir_all(&dir).unwrap();

    assert_eq!(allocating_log_calls(), 1);
    let marked: Vec<&str> = text
        .lines()
        .filter(|l| l.ends_with("[allocated while formatting]"))
        .collect();
    assert_eq!(marked.len(), 1, "{text}");
    assert!(marked[0].contains("dirty code 5"), "{text}");
}

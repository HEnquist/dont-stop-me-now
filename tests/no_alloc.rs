//! Logs from a thread with a counting allocator armed and checks that it never allocated or
//! freed memory:
//! ordinary lines, a line too long for a slot, lines for filtered modules, and a flood that
//! fills the queue.
//! Then flushes through `log::logger()` and checks that the lines and the report of the dropped
//! ones reached the file.
//!
//! This is its own test binary, since it installs the global allocator and the logger.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs;
use std::time::Duration;

use dont_stop_me_now::{Builder, FileOptions};

struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn count() {
    // `try_with`, since the allocator also runs while thread-locals are torn down.
    if ARMED.try_with(Cell::get).unwrap_or(false) {
        let _ = ALLOCATIONS.try_with(|a| a.set(a.get() + 1));
    }
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count();
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const QUEUE_LEN: usize = 16;
const FLOOD: usize = 10_000;

#[test]
fn logging_never_allocates() {
    let dir = std::env::temp_dir().join(format!("dont-stop-me-now-noalloc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let path = dir.join("test.log");
    let handle = Builder::new(log::LevelFilter::Trace)
        .module_level("noisy", log::LevelFilter::Warn)
        .module_level("noisy::loud", log::LevelFilter::Off)
        .file(FileOptions::new(&path))
        .queue_len(QUEUE_LEN)
        // Slow enough that the flood fills the queue.
        .poll_interval(Duration::from_millis(50))
        .start()
        .unwrap();

    let name = String::from("cable A");
    let long = "ä".repeat(1000);
    let allocations = std::thread::spawn(move || {
        ARMED.with(|a| a.set(true));
        // A control: one allocation and one free must be counted, or the test proves nothing.
        drop(std::hint::black_box(Box::new(1u64)));
        assert_eq!(ALLOCATIONS.with(Cell::get), 2, "the counter doesn't count");
        ALLOCATIONS.with(|a| a.set(0));
        log::warn!("{name}: ran dry, {} frames, {:.3} ms", 480u32, 10.0f64);
        log::info!("{}", long.as_str());
        log::info!(target: "noisy::sub", "filtered by noisy");
        log::warn!(target: "noisy::sub", "kept by noisy");
        log::error!(target: "noisy::loud", "filtered by noisy::loud");
        log::info!(target: "noisyneighbour", "outside noisy");
        std::thread::sleep(Duration::from_millis(200));
        for i in 0..FLOOD {
            log::debug!("flood {i}");
        }
        ARMED.with(|a| a.set(false));
        ALLOCATIONS.with(Cell::get)
    })
    .join()
    .unwrap();

    // Through the `log` crate, as code without the handle would. Everything must be in the
    // file before the handle is dropped.
    log::logger().flush();
    let text = fs::read_to_string(&path).unwrap();
    drop(handle);
    // The writer has stopped, so this must return rather than wait for it.
    log::logger().flush();
    fs::remove_dir_all(&dir).unwrap();

    assert_eq!(allocations, 0, "the logging thread allocated or freed");
    assert!(
        text.contains("cable A: ran dry, 480 frames, 10.000 ms"),
        "{text}"
    );
    assert!(text.contains("ää [cut off]"), "{text}");
    assert!(!text.contains("filtered by"), "{text}");
    assert!(text.contains("kept by noisy"), "{text}");
    assert!(text.contains("outside noisy"), "{text}");
    assert!(text.contains("flood 0"), "{text}");
    assert!(
        text.contains("log lines were dropped because the queue was full"),
        "{text}"
    );
}

//! Logging from a simulated audio callback.
//!
//! An audio thread produces a block of 480 frames every 10 ms and logs from inside its loop,
//! while the main thread changes the level and finally shuts everything down.
//!
//! ```text
//! cargo run --example audio_thread
//! cargo run --example audio_thread --features check-alloc
//! ```
//!
//! With `check-alloc`, the one log call whose argument allocates ends in
//! `[allocated while formatting]`.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use dont_stop_me_now::{Builder, Format, TimeFormat};
use log::LevelFilter;

#[cfg(feature = "check-alloc")]
#[global_allocator]
static ALLOCATOR: dont_stop_me_now::CheckingAllocator =
    dont_stop_me_now::CheckingAllocator::system();

const SAMPLE_RATE: f32 = 48000.0;
const FRAMES: usize = 480;
const PERIOD: Duration = Duration::from_millis(10);

/// The signal processing, with a level of its own in the logger.
mod engine {
    use std::f32::consts::TAU;

    pub struct Sine {
        phase: f32,
        step: f32,
    }

    impl Sine {
        pub fn new(freq: f32, sample_rate: f32) -> Self {
            Sine {
                phase: 0.0,
                step: TAU * freq / sample_rate,
            }
        }

        /// Fills a block and returns its peak level.
        pub fn process(&mut self, block: &mut [f32]) -> f32 {
            let mut peak = 0.0f32;
            for sample in block.iter_mut() {
                *sample = 0.5 * self.phase.sin();
                self.phase = (self.phase + self.step) % TAU;
                peak = peak.max(sample.abs());
            }
            peak
        }
    }

    /// Logs the peak level once a second. Debug, so it only shows because of the module
    /// filter set up in `main`.
    pub fn report(block_nbr: u64, peak: f32) {
        if block_nbr.is_multiple_of(100) {
            log::debug!("peak level {:.1} dBFS", 20.0 * peak.log10());
        }
    }
}

/// The audio callback loop. Nothing in here allocates, locks or waits, apart from the sleep
/// that stands in for waiting on the device.
fn audio_thread(running: Arc<AtomicBool>) {
    // Allocated before the loop starts, like everything a real-time thread uses.
    let mut block = vec![0.0f32; FRAMES];
    let mut sine = engine::Sine::new(440.0, SAMPLE_RATE);
    let mut block_nbr = 0u64;
    let mut deadline = Instant::now();

    log::info!("audio thread running, {FRAMES} frames per block");
    while running.load(Ordering::Relaxed) {
        deadline += PERIOD;
        thread::sleep(deadline.saturating_duration_since(Instant::now()));

        let started = Instant::now();
        let peak = sine.process(&mut block);
        block_nbr += 1;
        engine::report(block_nbr, peak);

        // A device error, faked here. Log the plain error code, not an `io::Error`, which
        // allocates when it is formatted.
        if block_nbr == 150 {
            log::warn!("device reported an xrun, error code {}", 32);
        }

        // Rejected by the level check unless the level is trace. A rejected call takes no
        // buffer and formats nothing.
        log::trace!(
            "block {block_nbr} processed in {} us",
            started.elapsed().as_micros()
        );
    }
    log::info!("audio thread stopped after {block_nbr} blocks");
}

fn main() {
    let log = Builder::new(LevelFilter::Info)
        .module_level("audio_thread::engine", LevelFilter::Debug)
        .format(Format {
            time: TimeFormat::SinceStart,
            level: true,
            module_path: true,
            // The source location helps to find a call marked by `check-alloc`.
            location: cfg!(feature = "check-alloc"),
        })
        // Few buffers, to show what happens when the queue is full. The default is 1024.
        .buffer_count(16)
        .start()
        .expect("can't start the logger");

    let running = Arc::new(AtomicBool::new(true));
    let audio = {
        let running = Arc::clone(&running);
        thread::Builder::new()
            .name("audio".into())
            .spawn(move || audio_thread(running))
            .expect("can't start the audio thread")
    };

    // The level can change while the audio thread is logging. The engine module keeps its own.
    thread::sleep(Duration::from_millis(500));
    log.set_level(LevelFilter::Trace);
    thread::sleep(Duration::from_millis(35));
    log.set_level(LevelFilter::Info);
    thread::sleep(Duration::from_millis(1500));

    running.store(false, Ordering::Relaxed);
    audio.join().expect("the audio thread panicked");

    // More lines at once than the queue holds. The ones that don't fit are dropped, and the
    // writer reports how many.
    for i in 0..30 {
        log::info!("burst line {i}");
    }
    // Waits until the burst is written, so the queue has room again. It blocks, so never call
    // it on the audio thread.
    log.flush();

    // Formatting an `io::Error` from the operating system allocates its message text. Fine on
    // this thread, but `check-alloc` marks it, since it would not be fine on the audio thread.
    log::warn!("device error: {}", io::Error::from_raw_os_error(32));

    // Dropping the handle writes out what is queued and stops the writer thread.
    drop(log);
}

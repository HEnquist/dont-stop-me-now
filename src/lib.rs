#![doc = include_str!("../README.md")]

#[cfg(feature = "check-alloc")]
mod check;
mod file;
mod format;

#[cfg(feature = "check-alloc")]
pub use check::{CheckingAllocator, allocating_log_calls};

use std::fmt;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, SystemTime};

use crossbeam_queue::ArrayQueue;
use log::{Level, LevelFilter};

pub use file::FileOptions;
pub use format::{Format, LocalTime, TimeFormat, UtcTime};

use file::RotatingFile;

/// The longest message a log line carries, in bytes, unless [`Builder::message_capacity`] says
/// otherwise. A longer one is cut off and marked.
pub const DEFAULT_MESSAGE_CAPACITY: usize = 400;

/// The number of lines the queue holds unless [`Builder::queue_len`] says otherwise.
pub const DEFAULT_QUEUE_LEN: usize = 1024;

/// How often the writer thread looks at the queue unless [`Builder::poll_interval`] says
/// otherwise.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// A log line as the format function sees it, on the writer thread.
#[derive(Debug, Clone, Copy)]
pub struct Line<'a> {
    /// When the log call was made.
    pub time: SystemTime,
    pub level: Level,
    pub module_path: Option<&'static str>,
    pub file: Option<&'static str>,
    pub line: Option<u32>,
    /// The formatted message, at most [`Builder::message_capacity`] bytes.
    pub message: &'a str,
    /// Whether the message was cut off. The writer marks this after the format function ran.
    pub truncated: bool,
    /// Whether formatting the message allocated. Only found with the `check-alloc` feature
    /// and `CheckingAllocator` as the global allocator. The writer marks this after the format
    /// function ran.
    pub allocated: bool,
}

/// Writes a line, without the line ending, which the writer adds. For a format that
/// [`Format`] can't express.
pub type FormatFn = fn(&mut dyn Write, &Line) -> io::Result<()>;

#[derive(Clone, Copy)]
enum LineFormat {
    Parts(Format),
    Custom(FormatFn),
}

/// What went wrong at start.
#[derive(Debug)]
pub enum Error {
    /// The log file could not be opened.
    Io(io::Error),
    /// Another logger is already installed in this process.
    AlreadySet,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "can't open the log file: {e}"),
            Error::AlreadySet => write!(f, "a logger is already installed"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::AlreadySet => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

enum Output {
    Stderr,
    File(FileOptions),
}

/// Sets up the logger. [`Builder::start`] installs it as the logger of the `log` crate.
pub struct Builder {
    level: LevelFilter,
    modules: Vec<(String, LevelFilter)>,
    output: Output,
    format: LineFormat,
    queue_len: usize,
    message_capacity: usize,
    poll_interval: Duration,
}

impl Builder {
    /// A logger on stderr at the given level, with the default [`Format`].
    pub fn new(level: LevelFilter) -> Self {
        Builder {
            level,
            modules: Vec::new(),
            output: Output::Stderr,
            format: LineFormat::Parts(Format::default()),
            queue_len: DEFAULT_QUEUE_LEN,
            message_capacity: DEFAULT_MESSAGE_CAPACITY,
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }

    /// A level of its own for a module and the modules below it, in place of the level given
    /// to [`Builder::new`].
    ///
    /// It applies to the log calls whose target is `module`, or starts with `module` followed
    /// by `::`. The target is the module path of the log call, unless the call gives another.
    /// When several modules match, the longest one wins.
    /// Giving the same module again replaces its level.
    pub fn module_level(mut self, module: &str, level: LevelFilter) -> Self {
        self.modules.retain(|(m, _)| m != module);
        self.modules.push((module.to_owned(), level));
        self
    }

    /// Log to stderr, the default.
    pub fn stderr(mut self) -> Self {
        self.output = Output::Stderr;
        self
    }

    /// Log to a file.
    pub fn file(mut self, options: FileOptions) -> Self {
        self.output = Output::File(options);
        self
    }

    /// Which parts a line has.
    pub fn format(mut self, format: Format) -> Self {
        self.format = LineFormat::Parts(format);
        self
    }

    /// A format function of one's own, in place of [`Builder::format`].
    pub fn format_fn(mut self, format: FormatFn) -> Self {
        self.format = LineFormat::Custom(format);
        self
    }

    /// The number of lines the queue holds, at least 1.
    /// Each takes the message capacity plus about 100 bytes.
    pub fn queue_len(mut self, len: usize) -> Self {
        self.queue_len = len.max(1);
        self
    }

    /// The longest message a line carries, in bytes, at least 4.
    /// A longer one is cut off at a character boundary and marked.
    pub fn message_capacity(mut self, bytes: usize) -> Self {
        self.message_capacity = bytes.max(4);
        self
    }

    /// How often the writer thread looks at the queue.
    pub fn poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Opens the output, starts the writer thread and installs the logger.
    /// The logger runs until the returned [`Handle`] is dropped.
    pub fn start(self) -> Result<Handle, Error> {
        let sink = match self.output {
            Output::Stderr => Sink::Stderr(io::stderr()),
            Output::File(options) => Sink::File(RotatingFile::open(options)?),
        };
        // Every buffer is either in the pool, in a log call, in the queue or with the writer,
        // and the queue has room for all of them, so a push to either never fails.
        let free = ArrayQueue::new(self.queue_len);
        for _ in 0..self.queue_len {
            let _ = free.push(vec![0; self.message_capacity].into_boxed_slice());
        }
        let shared = Arc::new(Shared {
            filter: Filter::new(self.level, self.modules),
            free,
            queue: ArrayQueue::new(self.queue_len),
            dropped: AtomicU64::new(0),
            running: AtomicBool::new(true),
            writer: OnceLock::new(),
            flush_requested: AtomicU64::new(0),
            flush_state: Mutex::new(FlushState::default()),
            flushed: Condvar::new(),
        });
        log::set_boxed_logger(Box::new(Logger {
            shared: Arc::clone(&shared),
        }))
        .map_err(|_| Error::AlreadySet)?;
        log::set_max_level(shared.filter.max_level(self.level));
        let writer = Writer {
            shared: Arc::clone(&shared),
            sink,
            format: self.format,
            start: SystemTime::now(),
            buffer: Vec::with_capacity(2 * self.message_capacity),
        };
        let poll_interval = self.poll_interval;
        let thread = std::thread::Builder::new()
            .name("dont-stop-me-now".into())
            .spawn(move || writer.run(poll_interval))?;
        let _ = shared.writer.set(thread.thread().clone());
        Ok(Handle {
            shared,
            thread: Some(thread),
        })
    }
}

/// The running logger. Dropping it writes out what is queued and stops the writer thread.
/// Log calls after that are dropped.
pub struct Handle {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    /// Changes the level given to [`Builder::new`].
    /// The modules given to [`Builder::module_level`] keep their own.
    pub fn set_level(&self, level: LevelFilter) {
        let filter = &self.shared.filter;
        filter.level.store(level as usize, Ordering::Relaxed);
        log::set_max_level(filter.max_level(level));
    }

    /// Waits until every line logged before this call is written and flushed.
    /// Blocks, so call it from a thread that may wait.
    /// `log::logger().flush()` does the same, for code that doesn't hold the handle.
    pub fn flush(&self) {
        self.shared.flush();
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Decides which log calls get through. Read on the threads that log, so it only does atomic
/// loads and string comparisons.
struct Filter {
    /// The level outside the module filters, as `LevelFilter as usize`.
    level: AtomicUsize,
    /// The module filters, longest first. Fixed at start.
    modules: Box<[(Box<str>, LevelFilter)]>,
}

impl Filter {
    fn new(level: LevelFilter, modules: Vec<(String, LevelFilter)>) -> Self {
        let mut modules: Vec<(Box<str>, LevelFilter)> = modules
            .into_iter()
            .map(|(module, level)| (module.into_boxed_str(), level))
            .collect();
        // Longest first, so that the first match is the most specific one.
        modules.sort_by_key(|(module, _)| std::cmp::Reverse(module.len()));
        Filter {
            level: AtomicUsize::new(level as usize),
            modules: modules.into_boxed_slice(),
        }
    }

    fn level_for(&self, target: &str) -> LevelFilter {
        for (module, level) in &self.modules {
            if in_module(target, module) {
                return *level;
            }
        }
        match self.level.load(Ordering::Relaxed) {
            0 => LevelFilter::Off,
            1 => LevelFilter::Error,
            2 => LevelFilter::Warn,
            3 => LevelFilter::Info,
            4 => LevelFilter::Debug,
            _ => LevelFilter::Trace,
        }
    }

    /// The most verbose level of all, for `log::set_max_level`.
    /// The `log` crate skips a call above it before the logger sees it.
    fn max_level(&self, level: LevelFilter) -> LevelFilter {
        self.modules.iter().map(|(_, l)| *l).fold(level, Ord::max)
    }
}

/// Whether `target` is `module` or a module below it.
fn in_module(target: &str, module: &str) -> bool {
    target
        .strip_prefix(module)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
}

struct Shared {
    filter: Filter,
    /// The message buffers not in use, all allocated at start.
    free: ArrayQueue<Box<[u8]>>,
    queue: ArrayQueue<Slot>,
    dropped: AtomicU64,
    running: AtomicBool,
    /// The writer thread, to wake it for a flush. Set right after it is spawned.
    writer: OnceLock<Thread>,
    flush_requested: AtomicU64,
    flush_state: Mutex<FlushState>,
    flushed: Condvar,
}

impl Shared {
    /// Waits until every line logged before the call is written and flushed, or until the
    /// writer has stopped.
    fn flush(&self) {
        let Some(writer) = self.writer.get() else {
            return;
        };
        // The writer can't wait for itself, for example from a format function.
        if writer.id() == std::thread::current().id() {
            return;
        }
        let target = self.flush_requested.fetch_add(1, Ordering::AcqRel) + 1;
        writer.unpark();
        let mut state = self.flush_state.lock().unwrap_or_else(|e| e.into_inner());
        while state.done < target && !state.stopped {
            state = self.flushed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[derive(Default)]
struct FlushState {
    /// The last flush request the writer has completed.
    done: u64,
    /// Set when the writer thread ends, so that a flush doesn't wait for it forever.
    stopped: bool,
}

/// Marks the writer as stopped when it ends, also by a panic.
struct StopGuard(Arc<Shared>);

impl Drop for StopGuard {
    fn drop(&mut self) {
        let mut state = self.0.flush_state.lock().unwrap_or_else(|e| e.into_inner());
        state.stopped = true;
        self.0.flushed.notify_all();
    }
}

/// A log line on its way through the queue.
struct Slot {
    time: SystemTime,
    level: Level,
    module_path: Option<&'static str>,
    file: Option<&'static str>,
    line: Option<u32>,
    len: usize,
    truncated: bool,
    allocated: bool,
    /// A buffer from the pool, which goes back there once the line is written.
    text: Box<[u8]>,
}

impl Slot {
    fn as_line(&self) -> Line<'_> {
        // The text is copied in whole characters, so it is valid UTF-8.
        let message = std::str::from_utf8(&self.text[..self.len]).unwrap_or("");
        Line {
            time: self.time,
            level: self.level,
            module_path: self.module_path,
            file: self.file,
            line: self.line,
            message,
            truncated: self.truncated,
            allocated: self.allocated,
        }
    }
}

/// Formats into a fixed buffer, cutting off at the last character that fits.
struct SlotWriter<'a> {
    buffer: &'a mut [u8],
    len: usize,
    truncated: bool,
}

impl fmt::Write for SlotWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = self.buffer.len() - self.len;
        let mut take = s.len().min(room);
        while !s.is_char_boundary(take) {
            take -= 1;
        }
        self.buffer[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
        self.len += take;
        if take < s.len() {
            self.truncated = true;
            // Stops the formatting, nothing more fits.
            return Err(fmt::Error);
        }
        Ok(())
    }
}

/// The logger installed in the `log` crate. Runs on the threads that log.
struct Logger {
    shared: Arc<Shared>,
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= self.shared.filter.level_for(metadata.target())
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) || !self.shared.running.load(Ordering::Relaxed) {
            return;
        }
        // No free buffer means the queue is full.
        let Some(mut text) = self.shared.free.pop() else {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let time = SystemTime::now();
        let mut writer = SlotWriter {
            buffer: &mut text,
            len: 0,
            truncated: false,
        };
        // An error means the message was cut off, or a Display impl failed. Either way the
        // buffer holds what was written.
        #[cfg(feature = "check-alloc")]
        let allocated = check::check(|| {
            let _ = fmt::write(&mut writer, *record.args());
        });
        #[cfg(not(feature = "check-alloc"))]
        let allocated = {
            let _ = fmt::write(&mut writer, *record.args());
            false
        };
        let (len, truncated) = (writer.len, writer.truncated);
        let slot = Slot {
            time,
            level: record.level(),
            module_path: record.module_path_static(),
            file: record.file_static(),
            line: record.line(),
            len,
            truncated,
            allocated,
            text,
        };
        if let Err(slot) = self.shared.queue.push(slot) {
            // Can't happen, the queue has room for every buffer. Should it anyway, the buffer
            // is leaked rather than freed here.
            std::mem::forget(slot);
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Waits like [`Handle::flush`]. The `log` macros never call this, only code that asks to.
    fn flush(&self) {
        self.shared.flush();
    }
}

enum Sink {
    Stderr(io::Stderr),
    File(RotatingFile),
}

impl Sink {
    fn write_line(&mut self, bytes: &[u8], time: SystemTime) -> io::Result<()> {
        match self {
            Sink::Stderr(stderr) => stderr.write_all(bytes),
            Sink::File(file) => file.write_line(bytes, time),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Sink::Stderr(stderr) => stderr.flush(),
            Sink::File(file) => file.flush(),
        }
    }
}

/// The writer thread.
struct Writer {
    shared: Arc<Shared>,
    sink: Sink,
    format: LineFormat,
    start: SystemTime,
    buffer: Vec<u8>,
}

impl Writer {
    fn run(mut self, poll_interval: Duration) {
        let _stop_guard = StopGuard(Arc::clone(&self.shared));
        loop {
            // Read before emptying the queue, so that every line logged before a stop or a
            // flush request is written before it is acknowledged.
            let stopping = !self.shared.running.load(Ordering::Acquire);
            let flush_target = self.shared.flush_requested.load(Ordering::Acquire);
            let mut wrote = false;
            while let Some(slot) = self.shared.queue.pop() {
                self.write(&slot.as_line());
                let _ = self.shared.free.push(slot.text);
                wrote = true;
            }
            let dropped = self.shared.dropped.swap(0, Ordering::Relaxed);
            if dropped > 0 {
                let message =
                    format!("{dropped} log lines were dropped because the queue was full");
                self.write(&Line {
                    time: SystemTime::now(),
                    level: Level::Warn,
                    module_path: Some(module_path!()),
                    file: None,
                    line: None,
                    message: &message,
                    truncated: false,
                    allocated: false,
                });
                wrote = true;
            }
            if wrote {
                report(self.sink.flush());
            }
            let mut state = self
                .shared
                .flush_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if state.done < flush_target {
                state.done = flush_target;
                self.shared.flushed.notify_all();
            }
            drop(state);
            if stopping {
                return;
            }
            std::thread::park_timeout(poll_interval);
        }
    }

    fn write(&mut self, line: &Line) {
        self.buffer.clear();
        report(match self.format {
            LineFormat::Parts(format) => format.write(&mut self.buffer, line, self.start),
            LineFormat::Custom(format) => format(&mut self.buffer, line),
        });
        if line.truncated {
            self.buffer.extend_from_slice(b" [cut off]");
        }
        if line.allocated {
            self.buffer
                .extend_from_slice(b" [allocated while formatting]");
        }
        self.buffer.push(b'\n');
        report(self.sink.write_line(&self.buffer, line.time));
    }
}

/// A failure of the writer itself has nowhere to go but stderr.
fn report(result: io::Result<()>) {
    if let Err(e) = result {
        eprintln!("dont-stop-me-now: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    const CAPACITY: usize = DEFAULT_MESSAGE_CAPACITY;

    fn format_into(args: fmt::Arguments) -> (String, bool) {
        let mut buffer = [0; CAPACITY];
        let mut writer = SlotWriter {
            buffer: &mut buffer,
            len: 0,
            truncated: false,
        };
        let _ = writer.write_fmt(args);
        let (len, truncated) = (writer.len, writer.truncated);
        (
            String::from_utf8(buffer[..len].to_vec()).unwrap(),
            truncated,
        )
    }

    #[test]
    fn short_message_fits() {
        let (text, truncated) = format_into(format_args!("ran dry, {} frames", 480));
        assert_eq!(text, "ran dry, 480 frames");
        assert!(!truncated);
    }

    #[test]
    fn long_message_is_cut_at_a_character() {
        // 'å' is two bytes, and the leading 'x' puts every boundary on an odd offset, so the
        // cut must back off by one byte to avoid splitting a character.
        let long = "å".repeat(CAPACITY);
        let (text, truncated) = format_into(format_args!("x{long}"));
        assert!(truncated);
        assert_eq!(text.len(), CAPACITY - 1);
        assert!(text.starts_with('x'));
    }

    #[test]
    fn small_buffer() {
        let mut buffer = [0; 5];
        let mut writer = SlotWriter {
            buffer: &mut buffer,
            len: 0,
            truncated: false,
        };
        let _ = writer.write_str("abcd€");
        // '€' is three bytes and doesn't fit after "abcd".
        assert_eq!((writer.len, writer.truncated), (4, true));
        assert_eq!(&buffer[..4], b"abcd");
    }

    #[test]
    fn message_of_exactly_the_capacity_is_whole() {
        let exact = "a".repeat(CAPACITY);
        let (text, truncated) = format_into(format_args!("{exact}"));
        assert_eq!(text, exact);
        assert!(!truncated);
    }

    #[test]
    fn module_boundaries() {
        assert!(in_module("tungstenite", "tungstenite"));
        assert!(in_module("tungstenite::protocol", "tungstenite"));
        assert!(!in_module("tungstenite_extra", "tungstenite"));
        assert!(!in_module("tung", "tungstenite"));
        assert!(!in_module("app::tungstenite", "tungstenite"));
    }

    #[test]
    fn longest_module_wins() {
        // Given shortest first, to check that the order doesn't matter.
        let filter = Filter::new(
            LevelFilter::Info,
            vec![
                ("app".into(), LevelFilter::Warn),
                ("app::device".into(), LevelFilter::Trace),
            ],
        );
        assert_eq!(filter.level_for("other"), LevelFilter::Info);
        assert_eq!(filter.level_for("app"), LevelFilter::Warn);
        assert_eq!(filter.level_for("app::config"), LevelFilter::Warn);
        assert_eq!(filter.level_for("app::device"), LevelFilter::Trace);
        assert_eq!(filter.level_for("app::device::wasapi"), LevelFilter::Trace);
        assert_eq!(filter.max_level(LevelFilter::Info), LevelFilter::Trace);
    }

    #[test]
    fn level_round_trips_through_the_atomic() {
        let filter = Filter::new(LevelFilter::Off, Vec::new());
        for level in LevelFilter::iter() {
            filter.level.store(level as usize, Ordering::Relaxed);
            assert_eq!(filter.level_for("any"), level);
        }
    }
}

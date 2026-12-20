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

/// The number of message buffers unless [`Builder::buffer_count`] says otherwise.
pub const DEFAULT_BUFFER_COUNT: usize = 1024;

/// The size of each message buffer, in bytes, unless [`Builder::buffer_size`] says otherwise.
pub const DEFAULT_BUFFER_SIZE: usize = 256;

/// The longest message a log line carries, in bytes, unless [`Builder::max_message_len`] says
/// otherwise. A longer one is cut off and marked.
pub const DEFAULT_MAX_MESSAGE_LEN: usize = 4096;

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
    /// The formatted message, at most [`Builder::max_message_len`] bytes.
    pub message: &'a str,
    /// Whether the message was cut off. The built-in format marks this with `[cut off]`, a
    /// format function marks it its own way, if at all.
    pub truncated: bool,
    /// Whether formatting the message allocated. Only found with the `check-alloc` feature
    /// and `CheckingAllocator` as the global allocator. The built-in format marks this with
    /// `[allocated while formatting]`, a format function marks it its own way, if at all.
    pub allocated: bool,
}

/// Writes a line, without the line ending, which the writer adds. For a format that
/// [`Format`] can't express.
///
/// The writer adds no `[cut off]` or `[allocated while formatting]` marks after it, since they
/// would break a format such as JSON. The function finds them in [`Line::truncated`] and
/// [`Line::allocated`].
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
    buffer_count: usize,
    buffer_size: usize,
    max_message_len: usize,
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
            buffer_count: DEFAULT_BUFFER_COUNT,
            buffer_size: DEFAULT_BUFFER_SIZE,
            max_message_len: DEFAULT_MAX_MESSAGE_LEN,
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
    /// See `examples/custom_format.rs` for JSON, logfmt and log4j-like lines.
    pub fn format_fn(mut self, format: FormatFn) -> Self {
        self.format = LineFormat::Custom(format);
        self
    }

    /// The number of message buffers, at least 1, all allocated at start.
    /// A line takes one buffer, or several when its message is longer than
    /// [`Builder::buffer_size`], so this is also the most lines the queue holds.
    /// Each buffer takes its size plus about 150 bytes.
    pub fn buffer_count(mut self, count: usize) -> Self {
        self.buffer_count = count.max(1);
        self
    }

    /// The size of each message buffer, in bytes, at least 4.
    /// A message that doesn't fit in one continues in more buffers from the pool.
    pub fn buffer_size(mut self, bytes: usize) -> Self {
        self.buffer_size = bytes.max(4);
        self
    }

    /// The longest message a line carries, in bytes, at least 4.
    /// A longer one is cut off at a character boundary and marked.
    /// The cap keeps a single long message from taking every buffer in the pool.
    pub fn max_message_len(mut self, bytes: usize) -> Self {
        self.max_message_len = bytes.max(4);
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
        // Every buffer is either in the pool, in a log call, in the queue or with the writer.
        // A line in the queue holds at least one, so the queue has room for every line and a
        // push to either never fails.
        let free = ArrayQueue::new(self.buffer_count);
        for _ in 0..self.buffer_count {
            let _ = free.push(Buffer::new(self.buffer_size));
        }
        let shared = Arc::new(Shared {
            filter: Filter::new(self.level, self.modules),
            max_message_len: self.max_message_len,
            free,
            queue: ArrayQueue::new(self.buffer_count),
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
            message: Vec::new(),
            text: Vec::new(),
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
    max_message_len: usize,
    /// The message buffers not in use, all allocated at start.
    free: ArrayQueue<Box<Buffer>>,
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

/// A message buffer. A message longer than one buffer continues in more, linked through
/// `next`. All are allocated at start, and linking or unlinking one only moves a pointer.
struct Buffer {
    data: Box<[u8]>,
    /// The buffer filled before this one. The chain runs from the last buffer to the first.
    next: Option<Box<Buffer>>,
}

impl Buffer {
    fn new(size: usize) -> Box<Buffer> {
        Box::new(Buffer {
            data: vec![0; size].into_boxed_slice(),
            next: None,
        })
    }
}

/// A log line on its way through the queue.
struct Slot {
    time: SystemTime,
    level: Level,
    module_path: Option<&'static str>,
    file: Option<&'static str>,
    line: Option<u32>,
    /// The length of the whole message, over all its buffers.
    len: usize,
    truncated: bool,
    allocated: bool,
    /// The message, in buffers from the pool, starting from the last one. All go back to the
    /// pool once the line is written.
    chain: Box<Buffer>,
}

/// Copies a message out of its chain of buffers into `out`, and hands the buffers back to the
/// pool. Runs on the writer thread.
fn join_chain(last: Box<Buffer>, len: usize, out: &mut Vec<u8>, free: &ArrayQueue<Box<Buffer>>) {
    // Reverse the chain, so that it runs from the first buffer to the last.
    let mut rest = Some(last);
    let mut first = None;
    while let Some(mut buffer) = rest {
        rest = std::mem::replace(&mut buffer.next, first);
        first = Some(buffer);
    }
    // Every buffer but the last one is full.
    out.clear();
    let mut left = len;
    while let Some(mut buffer) = first {
        first = buffer.next.take();
        let n = left.min(buffer.data.len());
        out.extend_from_slice(&buffer.data[..n]);
        left -= n;
        let _ = free.push(buffer);
    }
}

/// Formats into buffers from the pool, taking a new one each time the current one is full.
/// Cuts off at the last character that fits when the message reaches its maximum length, or
/// when the pool runs out of buffers.
struct SlotWriter<'a> {
    free: &'a ArrayQueue<Box<Buffer>>,
    /// The buffer being filled. Its `next` holds the full ones.
    current: Box<Buffer>,
    /// The bytes in `current`.
    used: usize,
    /// The bytes in the whole message.
    len: usize,
    max_len: usize,
    truncated: bool,
}

impl<'a> SlotWriter<'a> {
    fn new(free: &'a ArrayQueue<Box<Buffer>>, first: Box<Buffer>, max_len: usize) -> Self {
        SlotWriter {
            free,
            current: first,
            used: 0,
            len: 0,
            max_len,
            truncated: false,
        }
    }
}

impl fmt::Write for SlotWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut take = s.len().min(self.max_len - self.len);
        while !s.is_char_boundary(take) {
            take -= 1;
        }
        let mut copied = 0;
        while copied < take {
            if self.used == self.current.data.len() {
                let Some(buffer) = self.free.pop() else {
                    // The pool is empty. A buffer only splits a character between itself and
                    // the next one, so backing off to a character boundary of `s` takes at
                    // most 3 bytes, which all lie in the current buffer.
                    let mut keep = copied;
                    while !s.is_char_boundary(keep) {
                        keep -= 1;
                    }
                    self.used -= copied - keep;
                    self.len -= copied - keep;
                    take = keep;
                    break;
                };
                let full = std::mem::replace(&mut self.current, buffer);
                self.current.next = Some(full);
                self.used = 0;
            }
            let n = (take - copied).min(self.current.data.len() - self.used);
            self.current.data[self.used..self.used + n]
                .copy_from_slice(&s.as_bytes()[copied..copied + n]);
            self.used += n;
            self.len += n;
            copied += n;
        }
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
        let Some(first) = self.shared.free.pop() else {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let time = SystemTime::now();
        let mut writer = SlotWriter::new(&self.shared.free, first, self.shared.max_message_len);
        // An error means the message was cut off, or a Display impl failed. Either way the
        // buffers hold what was written.
        #[cfg(feature = "check-alloc")]
        let allocated = check::check(|| {
            let _ = fmt::write(&mut writer, *record.args());
        });
        #[cfg(not(feature = "check-alloc"))]
        let allocated = {
            let _ = fmt::write(&mut writer, *record.args());
            false
        };
        let SlotWriter {
            current: chain,
            len,
            truncated,
            ..
        } = writer;
        let slot = Slot {
            time,
            level: record.level(),
            module_path: record.module_path_static(),
            file: record.file_static(),
            line: record.line(),
            len,
            truncated,
            allocated,
            chain,
        };
        if let Err(slot) = self.shared.queue.push(slot) {
            // Can't happen, the queue has room for every buffer, and a line holds at least one.
            // Should it anyway, the buffers are leaked rather than freed here.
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
    /// The message of the line being written, joined from its buffers.
    message: Vec<u8>,
    /// The text of the line being written.
    text: Vec<u8>,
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
                self.write_slot(slot);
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

    fn write_slot(&mut self, slot: Slot) {
        let mut message = std::mem::take(&mut self.message);
        join_chain(slot.chain, slot.len, &mut message, &self.shared.free);
        // The text is cut in whole characters, so it is valid UTF-8.
        self.write(&Line {
            time: slot.time,
            level: slot.level,
            module_path: slot.module_path,
            file: slot.file,
            line: slot.line,
            message: std::str::from_utf8(&message).unwrap_or(""),
            truncated: slot.truncated,
            allocated: slot.allocated,
        });
        self.message = message;
    }

    fn write(&mut self, line: &Line) {
        self.text.clear();
        match self.format {
            LineFormat::Parts(format) => {
                report(format.write(&mut self.text, line, self.start));
                if line.truncated {
                    self.text.extend_from_slice(b" [cut off]");
                }
                if line.allocated {
                    self.text
                        .extend_from_slice(b" [allocated while formatting]");
                }
            }
            // A format function marks these its own way.
            LineFormat::Custom(format) => report(format(&mut self.text, line)),
        }
        self.text.push(b'\n');
        report(self.sink.write_line(&self.text, line.time));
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

    struct Formatted {
        text: String,
        truncated: bool,
        /// The buffers the message took.
        buffers: usize,
    }

    /// Formats like a log call, with a pool of `pool` buffers of `size` bytes, then joins the
    /// message like the writer and checks that every buffer is back in the pool.
    fn format_into(args: fmt::Arguments, size: usize, pool: usize, max_len: usize) -> Formatted {
        let free = ArrayQueue::new(pool);
        for _ in 0..pool {
            let _ = free.push(Buffer::new(size));
        }
        let first = free.pop().unwrap();
        let mut writer = SlotWriter::new(&free, first, max_len);
        let _ = writer.write_fmt(args);
        let (len, truncated) = (writer.len, writer.truncated);
        let buffers = pool - free.len();
        let mut out = Vec::new();
        join_chain(writer.current, len, &mut out, &free);
        assert_eq!(free.len(), pool, "buffers missing from the pool");
        assert!((0..pool).all(|_| free.pop().unwrap().next.is_none()));
        Formatted {
            text: String::from_utf8(out).unwrap(),
            truncated,
            buffers,
        }
    }

    #[test]
    fn short_message_fits() {
        let f = format_into(format_args!("ran dry, {} frames", 480), 256, 4, 4096);
        assert_eq!(f.text, "ran dry, 480 frames");
        assert!(!f.truncated);
        assert_eq!(f.buffers, 1);
    }

    #[test]
    fn long_message_spans_buffers() {
        // 'å' is two bytes, and the leading 'x' puts every buffer boundary inside a character.
        let long = "å".repeat(100);
        let f = format_into(format_args!("x{long} {}", 42), 16, 32, 4096);
        assert_eq!(f.text, format!("x{long} 42"));
        assert!(!f.truncated);
        // 1 + 200 + 3 bytes in buffers of 16.
        assert_eq!(f.buffers, 13);
    }

    #[test]
    fn long_message_is_cut_at_a_character() {
        // The maximum length is even and the leading 'x' makes it fall inside an 'å', so the
        // cut must back off by one byte.
        let long = "å".repeat(100);
        let f = format_into(format_args!("x{long}"), 16, 32, 100);
        assert!(f.truncated);
        assert_eq!(f.text.len(), 99);
        assert!(f.text.starts_with('x'));
        assert_eq!(f.buffers, 7);
    }

    #[test]
    fn empty_pool_cuts_at_a_character() {
        // 3 buffers of 16 hold 48 bytes, which ends inside the 24th 'å'.
        let long = "å".repeat(100);
        let f = format_into(format_args!("x{long}"), 16, 3, 4096);
        assert!(f.truncated);
        assert_eq!(f.text, format!("x{}", "å".repeat(23)));
        assert_eq!(f.buffers, 3);
    }

    #[test]
    fn empty_pool_backs_off_a_split_character() {
        // "abc" leaves room for one byte of '€', and the rest would need a second buffer.
        let f = format_into(format_args!("abc{}", "€d"), 4, 1, 4096);
        assert!(f.truncated);
        assert_eq!(f.text, "abc");
    }

    #[test]
    fn small_buffer() {
        // '€' is three bytes, split over the first and the second buffer.
        let f = format_into(format_args!("abc€d"), 4, 2, 4096);
        assert_eq!(f.text, "abc€d");
        assert!(!f.truncated);
        assert_eq!(f.buffers, 2);
    }

    #[test]
    fn message_of_exactly_the_max_len_is_whole() {
        let exact = "a".repeat(64);
        let f = format_into(format_args!("{exact}"), 16, 8, 64);
        assert_eq!(f.text, exact);
        assert!(!f.truncated);
        // Exactly 4 buffers, no fifth one taken for nothing.
        assert_eq!(f.buffers, 4);
    }

    #[test]
    fn message_of_exactly_one_buffer_takes_one() {
        let f = format_into(format_args!("{}{}", "abcd", ""), 4, 2, 4096);
        assert_eq!(f.text, "abcd");
        assert_eq!(f.buffers, 1);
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

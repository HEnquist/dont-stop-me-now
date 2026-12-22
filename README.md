# Don't stop me now

*...'cause I'm having a good time.*

A logger for the [`log`](https://crates.io/crates/log) crate that never allocates or blocks on the thread that logs.
It is made for audio callbacks and other real-time threads, which have a deadline for every cycle, often only a few milliseconds away.
On an audio thread, a missed deadline is a dropout you can hear.
A log call can miss the deadline in two ways:

- Waiting for I/O.
  An ordinary logger writes each line to the console or a file before the log call returns.
  The write is a system call, and it is usually quick, but it can take milliseconds when the console is slow or the disk is busy.
  Many loggers also take a lock around the output, so one thread can end up waiting for another thread's write.
- Allocating.
  All threads share the allocator, and it may take a lock or ask the operating system for more memory.
  It is usually fast, but there is no upper limit on how long one call can take.

Loggers that call themselves asynchronous or non-blocking usually solve only the first problem.
They hand the writing to another thread, but the log call still formats the message into a new `String` before sending it through a channel, and that allocates.
Some also wait when the channel is full.
This logger does neither, see [How it never stops](#how-it-never-stops).
The one part no logger controls is the formatting of the arguments.
Their `Display` and `Debug` implementations run on the thread that logs, and if they allocate or take a lock, so does the log call, see [If `Display` or `Debug` allocates](#if-display-or-debug-allocates-you-are-not-having-a-good-time).

## Scope

*I'm a racing car...*

Like a racing car, this logger only has what it must have.
There are no colours, no structured key-value fields, no mini-language for the layout of a line, and only one output at a time.
A line format of one's own, such as JSON, is possible with `Builder::format_fn`, see [Format](#format).
Everything on the logging thread has to fit the rule of never allocating or blocking, and a small crate keeps that easy to check.
Pick it for the non-allocating, non-blocking behaviour, not for the feature list.

## How it never stops

*The show must go on...* (Wrong song? No, we are doing a Queen medley.)

A log call does five things on the thread that logs:

- It checks the level, which is an atomic load, plus a few string comparisons when there are [module filters](#filtering).
- It takes a free buffer from a pool.
  The buffers are allocated once at start, 256 bytes each by default.
- It takes a timestamp with `SystemTime::now()`, which on Windows, Linux and macOS usually reads a clock in user space without a syscall.
- It formats the message into the buffer.
  A message that doesn't fit continues in more buffers from the pool, linked into a chain.
- It pushes the buffer, or the chain, with the timestamp, the level and the location of the call, into a bounded lock-free queue.

Moving a buffer between the pool and the queue, or linking it into a chain, passes ownership of an existing allocation, so it neither allocates nor frees anything.

A message is cut off at a character boundary and marked `[cut off]` when it reaches the maximum message length, 4 kB by default.
The limit keeps one long message, such as a large `{:?}`, from taking every buffer and leaving none for the next log call.
A message is also cut off when the pool runs out of buffers partway through it.

A writer thread looks at the queue every 20 ms by default.
It copies each message out of its buffers and hands them back to the pool.
It builds each line around the finished message, with the timestamp turned into text, the level and the module path, and writes it to stderr or a file.
All the work that may allocate or wait happens there: the time zone lookup, the layout of the line, the file I/O and the rotation.

Only the message itself is formatted on the thread that logs.
Its arguments borrow the caller's values, which are gone once the log call returns, so it can't be formatted later.
Everything else in the line is kept as raw values until the writer gets to it.

When the queue is full, the pool is empty, and the line is dropped and counted.
The writer then logs how many lines were dropped.
Dropping is the price of never stopping.
The alternatives are to wait for room, which blocks, or to grow the queue, which allocates.
Make the pool large enough for the bursts the application produces, with `Builder::buffer_count`.

## If `Display` or `Debug` allocates, you are not having a good time

The message is formatted on the thread that logs, with `Display` for `{}` and `Debug` for `{:?}`.
There is no way around this.
The arguments are borrowed from the caller and gone once the log call returns, so formatting them later would mean first copying each one into an owned value on the heap, which allocates, and which most types don't support anyway.
Whatever the `Display` or `Debug` implementation of an argument does, it does on that thread, and no logger can stop it.
__If an argument allocates or takes a lock while formatting, the log call allocates or blocks, and the guarantee is gone.__

- Integers, floats, `bool`, `char`, `&str` and `String` format without allocating, in both `Display` and `Debug`, and so does a type whose implementations only write those.
- `format!`, `to_string()` and `String` concatenation in the arguments allocate before the logger is even called.
- Many error types allocate in `Display` or `Debug`.
  An `io::Error` from the operating system looks up its message text into a new `String`, for example.
- A type that takes a lock in `Display` or `Debug`, such as one that reads a `Mutex`, blocks.

On a thread that must not allocate, log the plain values, such as an error code, and turn them into text somewhere else.

## Finding the log calls that stop you

There is no need to read the `Display` or `Debug` implementations of every argument.
The `check-alloc` feature finds the offending log calls while the program runs.
It adds `CheckingAllocator`, a global allocator that passes every call on to the system allocator.
The logger arms it while it formats a message, and a line whose formatting allocated or freed memory ends in `[allocated while formatting]`.

Enable the feature:

```toml
[dependencies]
dont-stop-me-now = { version = "0.1", features = ["check-alloc"] }
```

Install the allocator in debug builds, in `main.rs`:

```rust ignore
#[cfg(debug_assertions)]
#[global_allocator]
static ALLOCATOR: dont_stop_me_now::CheckingAllocator =
    dont_stop_me_now::CheckingAllocator::system();
```

Then:

1. Turn on `location` in the `Format`, so that each line names the source file and line of its log call.
2. Run the program at `trace` level, and make it go through the paths that matter, including the error paths.
3. Search the log for `[allocated while formatting]`.

In a test, `allocating_log_calls()` returns the number of such calls so far, so a test can check that it stays 0.

Without the allocator installed, the feature finds nothing and costs a few thread-local reads and writes per log call.
Without the feature, it costs nothing.

The check has limits:

- It only sees the log calls that actually run.
  A warning that only fires on a rare error is checked only when that error happens.
- It only sees the formatting of the message.
  An argument like `x.to_string()` or `format!(...)` is evaluated by the caller before the logger runs, so its allocation isn't seen.
- It doesn't see locks.

For the parts of a real-time thread outside the log calls, use the [`assert_no_alloc`](https://crates.io/crates/assert_no_alloc) crate.
It aborts or warns on any allocation inside a block of code, such as a whole audio callback, which also catches the `to_string()` case.
Both can be used together, since `CheckingAllocator::new` takes the allocator to pass the calls on to:

```rust ignore
#[cfg(debug_assertions)]
#[global_allocator]
static ALLOCATOR: dont_stop_me_now::CheckingAllocator<assert_no_alloc::AllocDisabler> =
    dont_stop_me_now::CheckingAllocator::new(assert_no_alloc::AllocDisabler);
```

The log calls themselves never allocate or free, so a log call inside an `assert_no_alloc` block is fine as long as its arguments are.

## Usage, or how to make a supersonic man outta you

```rust no_run
use dont_stop_me_now::{Builder, FileOptions, Format, TimeFormat};

let log = Builder::new(log::LevelFilter::Info)
    .file(
        FileOptions::new("logs/app.log")
            .rotate_size(16 << 20)
            .rotate_daily(true)
            .keep(7),
    )
    .format(Format {
        time: TimeFormat::Local,
        level: true,
        module_path: false,
        location: false,
    })
    .start()
    .unwrap();

log::info!("started");
log.set_level(log::LevelFilter::Debug);
log.flush();
// Dropping the handle writes out what is queued and stops the writer thread.
drop(log);
```

`examples/audio_thread.rs` logs from a simulated audio callback, with a module filter, a level change at runtime, a full queue, and a log call that `check-alloc` marks.
Run it with `cargo run --example audio_thread`, and add `--features check-alloc` to see the mark.

`Builder::start` installs the logger in the `log` crate, so it can be called once per process.
It returns a `Handle`, and the logger runs until the handle is dropped.
Log calls after that are dropped.

`Handle::flush` waits until every line logged before the call is written.
It blocks, so call it from a thread that may wait, for example before the process exits.
`log::logger().flush()` does the same, for code that doesn't hold the handle.
The `log` macros never call it.

`std::process::exit` doesn't run destructors, so the handle isn't dropped and the lines still in the queue are lost.
Flush before calling it.

Four settings size the buffers and set the timing:

| Setting | Default | Effect |
|---------|---------|--------|
| `Builder::buffer_count` | 1024 | Buffers in the pool. A line takes one, or more when its message is longer than a buffer. |
| `Builder::buffer_size` | 256 bytes | The size of each buffer. |
| `Builder::max_message_len` | 4096 bytes | The longest message a line carries before it is cut off. |
| `Builder::poll_interval` | 20 ms | How often the writer looks at the queue, and so how late a line can reach the output. |

The pool and the queue take about `buffer_count × (buffer_size + 150)` bytes, so about 400 kB with the defaults.
A buffer size that fits the usual message keeps most lines to one buffer, and so the most lines in the queue.

## Filtering

`Builder::new` takes the level for all log calls.
`Builder::module_level` gives a module, and the modules below it, a level of its own:

```rust no_run
use log::LevelFilter;

let log = dont_stop_me_now::Builder::new(LevelFilter::Debug)
    .module_level("tungstenite", LevelFilter::Warn)
    .module_level("app::device", LevelFilter::Trace)
    .start()
    .unwrap();
```

A module filter matches the *target* of a log call, which is its module path unless the call gives another with `target:`.
`tungstenite` matches `tungstenite` and `tungstenite::protocol`, but not `tungstenite_extra`.
When several filters match, the longest one wins.

The filters are fixed once the logger has started.
`Handle::set_level` changes the level for everything outside them.

The `log` crate skips a log call above `log::max_level()` before the logger sees it, and the logger sets that to the most verbose of all its levels.
A call that gets past that check but not past its module filter costs a few string comparisons on the thread that logs.
It is rejected before it takes a buffer or formats anything.
Without module filters, the check is a single atomic load.

## Output

The output is stderr by default, or a file with `Builder::file`.
A file is appended to, unless `FileOptions::append(false)` starts it over.
A missing folder is created.

A file can be rotated by size, by local day, or both:

- `rotate_size(bytes)` rotates before a line would take the file past that size.
- `rotate_daily(true)` rotates at the first line of a new local day.
- `keep(n)` keeps the `n` newest rotated files and deletes older ones.
  Without it, all are kept.

A rotation renames the file to `<stem>_<local time>.<extension>` in the same folder, for example `app_2026-12-16_14-03-27.log`, and starts a new file under the original name.

## Format

`Builder::format` takes a `Format`, which picks the parts of a line.
They always appear in this order:

| Part | Field | Example |
|------|-------|---------|
| Time | `time` | `2026-12-16 14:03:27.123456` |
| Level | `level` | `WARN ` |
| Module path | `module_path` | `[app::device]` |
| Source location | `location` | `<src/device.rs:42>` |
| Message | always | `ran dry` |

The time is one of these `TimeFormat` values:

| Value | Example |
|-------|---------|
| `None` | no time |
| `Local` | `2026-12-16 14:03:27.123456` |
| `Utc` | `2026-12-16T13:03:27.123456Z` |
| `SinceStart` | `   12.345`, seconds since the logger started |

The default is local time, level and module path.
A line without a source file, such as the writer's own warning about dropped lines, has no location part.

For a format that `Format` can't express, `Builder::format_fn` takes a function that writes the line.
It runs on the writer thread, so it may allocate.
`LocalTime` and `UtcTime` print a timestamp the same way the built-in format does.
The writer adds no `[cut off]` or `[allocated while formatting]` marks after a format function, since they would break a format such as JSON.
The function finds them in `Line::truncated` and `Line::allocated`, and marks them its own way.

`examples/custom_format.rs` has format functions for lines similar to those of other logging tools: JSON, logfmt, and the classic log4j pattern.
It also has one that colours the level with ANSI escape codes, for a terminal.
Run it with `cargo run --example custom_format -- json`, or with `logfmt`, `log4j` or `color`.

## Limitations

- The pop from the pool and the push to the queue are lock-free, not wait-free.
  When several threads log at the same moment, one may retry its compare-and-swap, but none waits for another.
- Lines are written in the order they entered the queue.
  Lines from different threads can therefore be slightly out of order by their timestamps.
- A line reaches the output up to one poll interval after the log call.

## Proof that there's no stopping it

*Is this the real life? Is this just fantasy?* (Medley, remember?)

`tests/no_alloc.rs` installs a counting global allocator and logs from a thread with it armed.
It logs ordinary lines, a line that spans several buffers, a line longer than the maximum message length, a line that empties the pool, and a flood that fills the queue, and checks that the thread neither allocated nor freed anything.
`tests/check_alloc.rs` checks that `check-alloc` marks a log call whose argument allocates in `Display`, and only that one.

## Contributing

Bug fixes and small changes can go straight to a pull request.
For anything larger, open an issue first and wait for a reply from the maintainer before writing the code.
A larger pull request without that discussion is closed.
See the [contribution guidelines](https://github.com/HEnquist/dont-stop-me-now/blob/master/CONTRIBUTING.md).

## Licence

Licensed under either of:

- Apache License, Version 2.0, see the `LICENSE-APACHE` file,
- MIT license, see the `LICENSE-MIT` file,

at your option.

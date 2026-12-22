# AGENTS.md for dont-stop-me-now

A logger for the [`log`](https://crates.io/crates/log) crate that never allocates or blocks on
the thread that logs. Made for audio callbacks and other real-time threads.

## The one rule

**A log call must not allocate, take a lock, or wait.** Everything else is secondary. If a
change would break that on the logging thread, it does not belong in this crate. The crate is
deliberately simple for this reason, so do not add features that need allocation or locking on
the logging path.

## Scope

- Read [CONTRIBUTING.md](CONTRIBUTING.md) first.
- Keep the diff as small as the change allows, and do only what the issue or PR is about.
- Reuse existing code instead of adding a parallel version of it.
  Do not reformat lines the change does not otherwise touch.
- A larger change needs an issue with a reply from the maintainer before any code is written.
  If there is none, stop and tell your user, since a larger PR without it is closed.
- Before finishing, go through the diff and ask for each part:
  why is it here, does it belong in this change, could it be smaller?
  Repeat until cutting more would remove something of real value.
- Doc comments and code comments follow the style and length of the docs around them.
  Link to the docs of the operating system or an upstream library instead of restating them.
  No caveats for cases that do not occur in practice.
  No comments that repeat what the code says.
- Keep issue text and PR descriptions short:
  what is wrong or what changed, with a minimal repro or the key numbers.
  Leave out background that does not change the fix, and any project or study backstory.
  Have your user check any finding before it goes into an issue.
  Only make claims that can be checked from the issue or PR itself.

## Architecture

```
logging thread                          writer thread ("dont-stop-me-now")
─────────────                           ───────────────────────────────────
level check (atomic + module filters)   park_timeout(poll_interval)
pop buffer from pool (lock-free)        pop queue → join chain into message
SystemTime::now()                       push buffers back to pool
fmt::write, more buffers as needed      format line → write sink
push slot to queue (lock-free)          report dropped-line count
                                        handle flush requests
                                        rotation, timezone, file I/O
```

- `src/lib.rs`: `Builder`, `Handle`, `Logger` (the `log::Log` impl, runs on logging threads),
  `Writer` (runs on the writer thread), `Shared` (the `ArrayQueue` pool + queue), `Filter`
  (default level + module filters), `Buffer` (a message buffer with a `next` link),
  `SlotWriter` (`fmt::Write` that fills a chain of buffers from the pool), `join_chain` (writer
  side, copies the chain into one message and returns the buffers).
- `src/file.rs`: `FileOptions`, `RotatingFile`. Writer-thread only, may allocate freely.
- `src/format.rs`: `Format`, `TimeFormat`, `LocalTime`, `UtcTime`. Writer-thread only.
- `src/check.rs`: `check-alloc` feature. `CheckingAllocator`, a `GlobalAlloc` wrapper that flags
  allocations made while a message is being formatted.

Key invariants in `lib.rs`:

- All buffers are allocated once in `Builder::start` and moved between pool and queue by
  ownership. They are never allocated or freed on the logging path. A message longer than one
  buffer takes more from the pool and links them through `next`, which only moves a `Box`.
- The chain runs from the last buffer to the first, so linking needs no tail pointer. Every
  buffer but the last is full, so the slot's total `len` is enough to join it.
- The queue is sized to hold every buffer, and a slot holds at least one, so a push never fails.
  If the pool is empty at the start of a line, the line is dropped and counted (`dropped`
  counter, reported by the writer as a WARN line). If it runs out partway, the line is cut off.
- `max_message_len` caps the buffers one message can take, so one huge message can't drain the
  pool.
- Only the message is formatted on the logging thread, because the arguments borrow the caller's
  values. Everything else (time text, layout, I/O) happens on the writer thread.
- Module filters are fixed in `Builder::start` and only read afterwards, so filtering needs no
  lock. Only the default level can change at runtime, through an atomic. `log::max_level()` is
  kept at the most verbose of all levels, or the `log` macros skip calls before the filter runs.
  Filtering happens in `enabled()`, before a buffer is taken, so rejected calls cost no buffer
  and no formatting.
- `Handle::flush` and `Log::flush` both go through `Shared::flush`, which waits on the
  `flush_state` condvar. The writer's `StopGuard` sets `stopped` when the thread ends, also by a
  panic, so a flush never waits for a writer that is gone.
- `SlotWriter` truncates at a character boundary and returns `Err(fmt::Error)` to stop formatting.
  A character may be split between two buffers, since only the joined message must be UTF-8.

## Build and test

MSRV is Rust 1.88, edition 2024. CI runs on Linux, Windows, macOS (see `.github/workflows/ci.yml`).

```bash
cargo test                              # unit + integration tests
cargo test --all-features               # includes check-alloc tests
cargo test --release --all-features
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --all-features -- -D warnings
cargo doc --no-deps --all-features       # with RUSTDOCFLAGS="-D warnings"
cargo publish --dry-run
```

Tests live in `tests/no_alloc.rs` (installs a counting global allocator, proves the logging thread
never allocates) and `tests/check_alloc.rs` (feature-gated, proves `check-alloc` marks allocating
`Display` impls). Both are separate binaries because they install a global allocator and the
logger, and each can only be done once per process.

## Conventions

- README.md is the crate docs (`#![doc = include_str!("../README.md")]` in `lib.rs`), so keep
  them in sync when the public API changes.
- Public items have doc comments; doc build denies warnings.
- Error handling: writer-side I/O errors go to `eprintln!` via `report()`; `Builder::start`
  returns `Error` (`Io` / `AlreadySet`).
- No `unwrap()` on the logging path.
- The logging path has no mutex. The `Mutex` in `Handle::flush` and the writer recovers from
  poisoning with `unwrap_or_else(|e| e.into_inner())`.
- The crate name in prose and thread name is `dont-stop-me-now`.

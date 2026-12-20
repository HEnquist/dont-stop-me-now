//! Format functions of one's own, for lines like those of other logging tools.
//!
//! - `json`: one JSON object per line.
//! - `logfmt`: `key=value` pairs.
//! - `log4j`: similar to the classic log4j pattern `%d %-5p %c - %m`.
//! - `color`: like the built-in format, with the level in colour.
//!
//! ```text
//! cargo run --example custom_format -- json
//! cargo run --example custom_format -- logfmt
//! cargo run --example custom_format -- log4j
//! cargo run --example custom_format -- color
//! ```
//!
//! A format function runs on the writer thread, so it may allocate. The writer adds no
//! `[cut off]` or `[allocated while formatting]` marks after it, so each function here marks
//! those in its own way.

use std::io::{self, Write};

use dont_stop_me_now::{Builder, FormatFn, Line, LocalTime, UtcTime};
use log::{Level, LevelFilter};
use serde::Serialize;

/// A line as JSON. Empty fields and flags that are false are left out.
#[derive(Serialize)]
struct JsonLine<'a> {
    time: String,
    level: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    module: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u32>,
    message: &'a str,
    #[serde(skip_serializing_if = "is_false")]
    truncated: bool,
    #[serde(skip_serializing_if = "is_false")]
    allocated: bool,
}

fn is_false(b: &bool) -> bool {
    !b
}

/// `{"time":"2026-12-16T13:03:27.123456Z","level":"WARN","module":"app::device",...}`
fn json(w: &mut dyn Write, line: &Line) -> io::Result<()> {
    let json_line = JsonLine {
        time: UtcTime(line.time).to_string(),
        level: line.level.as_str(),
        module: line.module_path,
        file: line.file,
        line: line.line,
        message: line.message,
        truncated: line.truncated,
        allocated: line.allocated,
    };
    serde_json::to_writer(w, &json_line)?;
    Ok(())
}

/// `time=2026-12-16T13:03:27.123456Z level=WARN module=app::device ... msg="ran dry"`
fn logfmt(w: &mut dyn Write, line: &Line) -> io::Result<()> {
    write!(w, "time={} level={}", UtcTime(line.time), line.level)?;
    if let Some(module) = line.module_path {
        w.write_all(b" module=")?;
        write_logfmt_value(w, module)?;
    }
    if let Some(file) = line.file {
        w.write_all(b" file=")?;
        write_logfmt_value(w, file)?;
    }
    if let Some(nbr) = line.line {
        write!(w, " line={nbr}")?;
    }
    w.write_all(b" msg=")?;
    write_logfmt_value(w, line.message)?;
    if line.truncated {
        w.write_all(b" truncated=true")?;
    }
    if line.allocated {
        w.write_all(b" allocated=true")?;
    }
    Ok(())
}

/// Writes a logfmt value, in quotes when it is empty or holds a space, a control character,
/// `=` or `"`. Quotes, backslashes and control characters are escaped, so that a line is
/// always one record.
fn write_logfmt_value(w: &mut dyn Write, s: &str) -> io::Result<()> {
    let needs_quotes = s.is_empty() || s.bytes().any(|b| b <= b' ' || b == b'=' || b == b'"');
    if !needs_quotes {
        return w.write_all(s.as_bytes());
    }
    w.write_all(b"\"")?;
    // Byte by byte is fine, since all bytes of a multi-byte UTF-8 character are 0x80 or above
    // and pass through as they are.
    for &b in s.as_bytes() {
        match b {
            b'"' => w.write_all(b"\\\"")?,
            b'\\' => w.write_all(b"\\\\")?,
            b'\n' => w.write_all(b"\\n")?,
            b'\r' => w.write_all(b"\\r")?,
            b'\t' => w.write_all(b"\\t")?,
            0..0x20 => write!(w, "\\u{b:04x}")?,
            _ => w.write_all(&[b])?,
        }
    }
    w.write_all(b"\"")
}

/// `2026-12-16 14:03:27.123456 WARN  app::device - ran dry`
fn log4j(w: &mut dyn Write, line: &Line) -> io::Result<()> {
    write!(w, "{} {:<5} ", LocalTime(line.time), line.level)?;
    if let Some(module) = line.module_path {
        write!(w, "{module} - ")?;
    }
    w.write_all(line.message.as_bytes())?;
    if line.truncated {
        w.write_all(b" [cut off]")?;
    }
    if line.allocated {
        w.write_all(b" [allocated while formatting]")?;
    }
    Ok(())
}

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";

/// `2026-12-16 14:03:27.123456 WARN  app::device ran dry`, with ANSI escape codes that colour
/// the level and dim the time and the module path.
///
/// The codes only make sense on a terminal. In a file they show up as text, so a program would
/// pick this format only when `std::io::IsTerminal::is_terminal(&io::stderr())` is true.
///
/// The colours work in Linux and macOS terminals, and in Windows Terminal.
/// The older Windows console needs more work.
fn color(w: &mut dyn Write, line: &Line) -> io::Result<()> {
    let level_color = match line.level {
        Level::Error => RED,
        Level::Warn => "\x1b[33m",
        Level::Info => "\x1b[32m",
        Level::Debug => "\x1b[34m",
        Level::Trace => "\x1b[36m",
    };
    write!(w, "{DIM}{}{RESET} ", LocalTime(line.time))?;
    write!(w, "{level_color}{:<5}{RESET} ", line.level)?;
    if let Some(module) = line.module_path {
        write!(w, "{DIM}{module}{RESET} ")?;
    }
    w.write_all(line.message.as_bytes())?;
    if line.truncated {
        write!(w, " {RED}[cut off]{RESET}")?;
    }
    if line.allocated {
        write!(w, " {RED}[allocated while formatting]{RESET}")?;
    }
    Ok(())
}

fn main() {
    let name = std::env::args().nth(1).unwrap_or_else(|| "json".into());
    let format: FormatFn = match name.as_str() {
        "json" => json,
        "logfmt" => logfmt,
        "log4j" => log4j,
        "color" => color,
        other => {
            eprintln!("unknown format {other:?}, pick json, logfmt, log4j or color");
            std::process::exit(1);
        }
    };

    let log = Builder::new(LevelFilter::Debug)
        .format_fn(format)
        // Short, to show a message that is cut off.
        .max_message_len(64)
        .start()
        .expect("can't start the logger");

    log::info!("started");
    log::debug!("{} frames per block", 480);
    log::warn!("device \"hw:0\" said:\n\tbuffer underrun");
    log::error!("a long message that doesn't fit: {}", "x".repeat(100));
    drop(log);
}

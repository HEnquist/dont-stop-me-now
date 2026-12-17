//! The line format. This runs on the writer thread, where allocating is harmless.

use std::fmt;
use std::io::{self, Write};
use std::time::SystemTime;

use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::Line;

/// How a line begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeFormat {
    /// No time.
    None,
    /// Local time with microseconds, `2026-12-16 14:03:27.123456`.
    Local,
    /// UTC with microseconds, `2026-12-16T13:03:27.123456Z`.
    Utc,
    /// Seconds since the logger started, `   12.345`.
    SinceStart,
}

/// The parts of a line, in this order: time, level, `[module path]`, `<file:line>`, message.
///
/// The default is local time, level, module path and message:
/// `2026-12-16 14:03:27.123456 WARN  [app::device] the message`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub time: TimeFormat,
    pub level: bool,
    pub module_path: bool,
    /// The source file and line of the log call. Left out for a line without a file, such as
    /// the writer's own warning about dropped lines.
    pub location: bool,
}

impl Default for Format {
    fn default() -> Self {
        Format {
            time: TimeFormat::Local,
            level: true,
            module_path: true,
            location: false,
        }
    }
}

impl Format {
    /// Writes a line, without the line ending. `start` is when the logger started.
    pub fn write(&self, w: &mut dyn Write, line: &Line, start: SystemTime) -> io::Result<()> {
        match self.time {
            TimeFormat::None => {}
            TimeFormat::Local => write!(w, "{} ", LocalTime(line.time))?,
            TimeFormat::Utc => write!(w, "{} ", UtcTime(line.time))?,
            TimeFormat::SinceStart => {
                let elapsed = line.time.duration_since(start).unwrap_or_default();
                write!(w, "{:9.3} ", elapsed.as_secs_f64())?
            }
        }
        if self.level {
            write!(w, "{:<5} ", line.level)?;
        }
        if self.module_path {
            write!(w, "[{}] ", line.module_path.unwrap_or("?"))?;
        }
        if self.location {
            match (line.file, line.line) {
                (Some(file), Some(nbr)) => write!(w, "<{file}:{nbr}> ")?,
                (Some(file), None) => write!(w, "<{file}> ")?,
                (None, _) => {}
            }
        }
        w.write_all(line.message.as_bytes())
    }
}

/// A time printed as local time with microseconds, `2026-12-16 14:03:27.123456`.
/// For a format function of one's own.
pub struct LocalTime(pub SystemTime);

impl fmt::Display for LocalTime {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match Timestamp::try_from(self.0) {
            Ok(timestamp) => {
                let zoned = timestamp.to_zoned_datetime(TimeZone::system());
                write!(f, "{}", zoned.strftime("%Y-%m-%d %H:%M:%S%.6f"))
            }
            Err(_) => f.write_str("????-??-?? ??:??:??.??????"),
        }
    }
}

/// A time printed as UTC with microseconds, `2026-12-16T13:03:27.123456Z`.
pub struct UtcTime(pub SystemTime);

impl fmt::Display for UtcTime {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match Timestamp::try_from(self.0) {
            Ok(timestamp) => write!(f, "{}", timestamp.strftime("%Y-%m-%dT%H:%M:%S%.6fZ")),
            Err(_) => f.write_str("????-??-??T??:??:??.??????Z"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::Level;
    use std::time::Duration;

    fn render(format: Format, line: &Line, start: SystemTime) -> String {
        let mut out = Vec::new();
        format.write(&mut out, line, start).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn line(time: SystemTime) -> Line<'static> {
        Line {
            time,
            level: Level::Warn,
            module_path: Some("app::device"),
            file: Some("src/device.rs"),
            line: Some(42),
            message: "ran dry",
            truncated: false,
            allocated: false,
        }
    }

    #[test]
    fn all_parts() {
        let start = SystemTime::UNIX_EPOCH;
        let format = Format {
            time: TimeFormat::Utc,
            level: true,
            module_path: true,
            location: true,
        };
        let time = start + Duration::from_micros(1_500_000);
        assert_eq!(
            render(format, &line(time), start),
            "1970-01-01T00:00:01.500000Z WARN  [app::device] <src/device.rs:42> ran dry"
        );
    }

    #[test]
    fn since_start_and_level_only() {
        let start = SystemTime::now();
        let format = Format {
            time: TimeFormat::SinceStart,
            level: true,
            module_path: false,
            location: false,
        };
        let time = start + Duration::from_millis(12_345);
        assert_eq!(
            render(format, &line(time), start),
            "   12.345 WARN  ran dry"
        );
    }

    #[test]
    fn message_only() {
        let format = Format {
            time: TimeFormat::None,
            level: false,
            module_path: false,
            location: false,
        };
        let now = SystemTime::now();
        assert_eq!(render(format, &line(now), now), "ran dry");
    }

    #[test]
    fn missing_location_parts() {
        let format = Format {
            time: TimeFormat::None,
            level: false,
            module_path: false,
            location: true,
        };
        let now = SystemTime::now();
        let no_line = Line {
            line: None,
            ..line(now)
        };
        assert_eq!(render(format, &no_line, now), "<src/device.rs> ran dry");
        let no_file = Line {
            file: None,
            line: None,
            ..line(now)
        };
        assert_eq!(render(format, &no_file, now), "ran dry");
    }
}

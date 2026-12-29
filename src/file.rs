//! The log file, with rotation by size and by day. Runs on the writer thread.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

/// Where and how to write the log file.
///
/// A rotation renames the file to `<stem>_<local time>.<extension>` next to it, for example
/// `app_2026-12-16_14-03-27.log`, and starts a new one under the original name.
#[derive(Debug, Clone)]
pub struct FileOptions {
    path: PathBuf,
    append: bool,
    max_size: Option<u64>,
    daily: bool,
    keep: Option<usize>,
}

impl FileOptions {
    /// The file at `path`, appended to, with no rotation. A missing folder is created.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        FileOptions {
            path: path.into(),
            append: true,
            max_size: None,
            daily: false,
            keep: None,
        }
    }

    /// Append to an existing file, the default, or start it over.
    pub fn append(mut self, append: bool) -> Self {
        self.append = append;
        self
    }

    /// Rotate before a line would take the file past this many bytes.
    pub fn rotate_size(mut self, bytes: u64) -> Self {
        self.max_size = Some(bytes);
        self
    }

    /// Rotate at the first line of a new local day.
    pub fn rotate_daily(mut self, daily: bool) -> Self {
        self.daily = daily;
        self
    }

    /// Keep this many rotated files and delete older ones. Without it, all are kept.
    pub fn keep(mut self, files: usize) -> Self {
        self.keep = Some(files);
        self
    }
}

pub(crate) struct RotatingFile {
    options: FileOptions,
    file: Option<BufWriter<File>>,
    size: u64,
    /// The local day of the lines in the file.
    date: Date,
}

impl RotatingFile {
    pub(crate) fn open(options: FileOptions) -> io::Result<Self> {
        fs::create_dir_all(folder(&options.path))?;
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .append(options.append)
            .truncate(!options.append)
            .open(&options.path)?;
        let metadata = file.metadata()?;
        let size = metadata.len();
        let date = if size > 0 {
            local_date(metadata.modified()?)
        } else {
            ZonedDateTime::now().date()
        };
        Ok(RotatingFile {
            options,
            file: Some(BufWriter::new(file)),
            size,
            date,
        })
    }

    pub(crate) fn write_line(&mut self, bytes: &[u8], time: SystemTime) -> io::Result<()> {
        let mut rotation = Ok(());
        // Lines from different threads can arrive slightly out of order, so only a later day
        // counts as a new one.
        let date = local_date(time);
        if self.options.daily && date > self.date {
            rotation = self.rotate(date);
        } else if let Some(max) = self.options.max_size
            && self.size > 0
            && self.size + bytes.len() as u64 > max
        {
            rotation = self.rotate(self.date);
        }
        let file = match &mut self.file {
            Some(file) => file,
            None => self
                .file
                .insert(BufWriter::new(reopen(&self.options.path)?)),
        };
        file.write_all(bytes)?;
        self.size += bytes.len() as u64;
        rotation
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        match &mut self.file {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }

    /// Renames the file and starts a new one. When the rename fails, logging goes on in the
    /// old file and the error is returned.
    fn rotate(&mut self, date: Date) -> io::Result<()> {
        let mut rotated = self.archives()?;
        let now = ZonedDateTime::now().datetime();
        let next = rotated_path(&self.options.path, &rotated, now)?;
        if let Some(mut file) = self.file.take() {
            file.flush()?;
        }
        let renamed = fs::rename(&self.options.path, &next.path);
        let file = if renamed.is_ok() {
            File::create(&self.options.path)?
        } else {
            reopen(&self.options.path)?
        };
        self.size = file.metadata()?.len();
        self.file = Some(BufWriter::new(file));
        self.date = date;
        renamed?;
        // 本轮新归档排在队末。重命名会移动链接本身，链接不占保留名额。
        if self.options.keep.is_some() && fs::symlink_metadata(&next.path)?.is_file() {
            rotated.push(next);
        }
        self.clean_up(rotated)
    }

    fn archives(&self) -> io::Result<Vec<Archive>> {
        let mut rotated = Vec::new();
        if self.options.keep.is_none() {
            return Ok(rotated);
        }
        let path = &self.options.path;
        for entry in fs::read_dir(folder(path))? {
            let entry = entry?;
            let candidate = entry.path();
            if let Some((time, counter)) = archive_key(path, &candidate)
                && entry.file_type()?.is_file()
            {
                rotated.push(Archive {
                    time,
                    counter,
                    path: candidate,
                });
            }
        }
        rotated.sort_unstable_by(|a, b| a.time.cmp(&b.time).then(a.counter.cmp(&b.counter)));
        Ok(rotated)
    }

    /// Deletes the oldest rotated files beyond `keep`.
    fn clean_up(&self, rotated: Vec<Archive>) -> io::Result<()> {
        let Some(keep) = self.options.keep else {
            return Ok(());
        };
        let excess = rotated.len().saturating_sub(keep);
        for archive in &rotated[..excess] {
            fs::remove_file(&archive.path)?;
        }
        Ok(())
    }
}

const ARCHIVE_TIME: &str = "%Y-%m-%d_%H-%M-%S";

struct Archive {
    time: String,
    counter: u64,
    path: PathBuf,
}

fn archive_key(path: &Path, candidate: &Path) -> Option<(String, u64)> {
    if candidate.extension() != path.extension() {
        return None;
    }
    let rest = candidate
        .file_stem()?
        .as_encoded_bytes()
        .strip_prefix(path.file_stem()?.as_encoded_bytes())?
        .strip_prefix(b"_")?;
    let (time, suffix) = std::str::from_utf8(rest).ok()?.split_at_checked(19)?;
    let date = DateTime::strptime(ARCHIVE_TIME, time).ok()?;
    // 排除解析器会自动修正的时间，例如第 60 秒。
    let canonical = date.strftime(ARCHIVE_TIME).to_string();
    if canonical != time {
        return None;
    }
    let counter = if suffix.is_empty() {
        0
    } else {
        let digits = suffix.strip_prefix('_')?;
        if !matches!(digits.as_bytes().first(), Some(b'1'..=b'9')) {
            return None;
        }
        digits.parse().ok()?
    };
    Some((canonical, counter))
}

fn rotated_path(path: &Path, rotated: &[Archive], now: DateTime) -> io::Result<Archive> {
    let time = now.strftime(ARCHIVE_TIME).to_string();
    // 同秒内从最大序号继续，避免填回已清理的空位。
    let mut last = rotated
        .iter()
        .rev()
        .find(|a| a.time == time)
        .map(|a| a.counter);
    loop {
        let mut name = path.file_stem().unwrap_or_default().to_os_string();
        name.push(format!("_{time}"));
        let mut counter = 0;
        if let Some(n) = last {
            counter = n
                .checked_add(1)
                .ok_or_else(|| io::Error::other("Log rotation counter overflow"))?;
            name.push(format!("_{counter}"));
        }
        if let Some(ext) = path.extension() {
            name.push(".");
            name.push(ext);
        }
        let candidate = folder(path).join(name);
        // 目录和悬空链接也占用名称，不能被重命名覆盖。
        match fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Archive {
                    time,
                    counter,
                    path: candidate,
                });
            }
            Err(e) => return Err(e),
            Ok(_) => last = Some(counter),
        }
    }
}

fn reopen(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

fn folder(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn local_date(time: SystemTime) -> Date {
    match Timestamp::try_from(time) {
        Ok(timestamp) => timestamp.to_zoned_datetime(TimeZone::system()).date(),
        Err(_) => ZonedDateTime::now().date(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("dont-stop-me-now-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn rotates_by_size_and_keeps_the_newest() {
        let dir = scratch("size");
        fs::write(dir.join("app_notes.txt"), "not a log").unwrap();
        let options = FileOptions::new(dir.join("app.log"))
            .rotate_size(100)
            .keep(2);
        let mut file = RotatingFile::open(options).unwrap();
        let line = [b'x'; 40];
        // 40 bytes a line and room for 100, so two lines a file: 10 lines make 4 rotated files
        // and a current one, and the 2 newest rotated ones are kept.
        for _ in 0..10 {
            file.write_line(&line, SystemTime::now()).unwrap();
        }
        file.flush().unwrap();
        let names = files_in(&dir);
        assert!(names.contains(&"app.log".to_string()));
        assert!(names.contains(&"app_notes.txt".to_string()));
        let rotated: Vec<_> = names
            .iter()
            .filter(|n| n.starts_with("app_2") && n.ends_with(".log"))
            .collect();
        assert_eq!(rotated.len(), 2, "{names:?}");
        assert_eq!(fs::metadata(dir.join("app.log")).unwrap().len(), 80);
        drop(file);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn same_second_rotations_keep_the_newest_archives() {
        // 归档名取自轮转时的本地时钟。只在写入跨秒时重做，内容断言失败不重试。
        for _ in 0..3 {
            let dir = scratch("same-second");
            let path = dir.join("app.log");
            let mut file =
                RotatingFile::open(FileOptions::new(&path).rotate_size(1).keep(5)).unwrap();
            let second = Timestamp::now().as_second();
            for id in 1..=8 {
                file.write_line(&[id], SystemTime::now()).unwrap();
            }
            let same_second = Timestamp::now().as_second() == second;
            file.flush().unwrap();
            drop(file);
            if !same_second {
                fs::remove_dir_all(dir).unwrap();
                continue;
            }
            let current = fs::read(path).unwrap();
            let mut archives: Vec<_> = files_in(&dir)
                .into_iter()
                .filter(|name| name != "app.log")
                .map(|name| fs::read(dir.join(name)).unwrap())
                .collect();
            fs::remove_dir_all(dir).unwrap();
            archives.sort();
            assert_eq!(current, [8]);
            assert_eq!(archives, [[3], [4], [5], [6], [7]]);
            return;
        }
        panic!("Could not complete seven rotations in a single second");
    }

    #[test]
    fn cleanup_orders_same_second_counters_numerically() {
        let dir = scratch("numeric-order");
        let file = RotatingFile::open(FileOptions::new(dir.join("app.log")).keep(2)).unwrap();
        let archive = |n| dir.join(format!("app_2026-12-16_14-03-27_{n}.log"));
        for id in 8..=10 {
            fs::write(archive(id), [id]).unwrap();
        }
        file.clean_up(file.archives().unwrap()).unwrap();
        drop(file);
        let kept: Vec<_> = (8..=10).filter(|&id| archive(id).exists()).collect();
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(kept, [9, 10]);
    }

    #[test]
    fn cleanup_ignores_unrelated_files_starting_with_a_digit() {
        let dir = scratch("unrelated");
        let file = RotatingFile::open(FileOptions::new(dir.join("app.log")).keep(0)).unwrap();
        fs::write(dir.join("app_2026_backup.log"), "keep").unwrap();
        fs::write(dir.join("app_2026-12-16_14-03-27.log"), "old").unwrap();
        file.clean_up(file.archives().unwrap()).unwrap();
        drop(file);
        let names = files_in(&dir);
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(names, ["app.log", "app_2026_backup.log"]);
    }

    #[test]
    fn matches_only_canonical_archive_names() {
        let path = Path::new("app.audit.log");
        let key = |name: &str| archive_key(path, Path::new(name));
        assert_eq!(key("app.audit_2024-02-29_23-59-59.log").unwrap().1, 0);
        assert_eq!(key("app.audit_2024-02-29_23-59-59_10.log").unwrap().1, 10);
        for name in [
            "app.audit_2025-02-29_23-59-59.log",
            "app.audit_2024-02-29_23-59-60.log",
            "app.audit_2024-2-29_23-59-59.log",
            "app.audit_2024-02-29_23-59-59_0.log",
            "app.audit_2024-02-29_23-59-59_01.log",
            "app.audit_2024-02-29_23-59-59_+1.log",
            "app.audit_2024-02-29_23-59-59_18446744073709551616.log",
            "app.audit_2024-02-29_23-59-59.bak.log",
            "app.audit_2024-02-29_23-59-59.txt",
            "app_2024-02-29_23-59-59.log",
        ] {
            assert!(key(name).is_none(), "{name}");
        }
    }

    #[test]
    fn resumes_after_the_largest_counter_without_wrapping() {
        let dir = scratch("counter");
        let path = dir.join("app");
        let now = jiff::civil::date(2026, 12, 16).at(14, 3, 27, 0);
        let archive = |n| dir.join(format!("app_2026-12-16_14-03-27_{n}"));
        fs::write(archive(10), "old").unwrap();
        let file = RotatingFile::open(FileOptions::new(&path).keep(2)).unwrap();
        let next = || rotated_path(&path, &file.archives().unwrap(), now);
        assert_eq!(next().unwrap().path, archive(11));
        fs::write(archive(u64::MAX), "last").unwrap();
        assert!(next().is_err());
        drop(file);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn links_do_not_count_towards_retention() {
        let dir = scratch("links");
        let path = dir.join("app.log");
        fs::write(dir.join("target"), "old").unwrap();
        std::os::unix::fs::symlink("target", &path).unwrap();
        let mut file = RotatingFile::open(FileOptions::new(&path).rotate_size(1).keep(0)).unwrap();
        file.write_line(b"x", SystemTime::now()).unwrap();
        drop(file);
        assert_eq!(fs::read(&path).unwrap(), b"x");
        assert_eq!(fs::read(dir.join("target")).unwrap(), b"old");
        assert!(
            fs::read_dir(&dir)
                .unwrap()
                .any(|entry| entry.unwrap().path().is_symlink())
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotates_on_a_new_day() {
        let dir = scratch("daily");
        let options = FileOptions::new(dir.join("app.log")).rotate_daily(true);
        let mut file = RotatingFile::open(options).unwrap();
        file.write_line(b"today\n", SystemTime::now()).unwrap();
        // Two days, since a day with a daylight saving change can be 25 hours long.
        let tomorrow = SystemTime::now() + std::time::Duration::from_secs(48 * 3600);
        file.write_line(b"tomorrow\n", tomorrow).unwrap();
        // A late line from the day before doesn't rotate back.
        file.write_line(b"late\n", SystemTime::now()).unwrap();
        file.flush().unwrap();
        assert_eq!(files_in(&dir).len(), 2);
        assert_eq!(
            fs::read_to_string(dir.join("app.log")).unwrap(),
            "tomorrow\nlate\n"
        );
        drop(file);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn appends_or_starts_over() {
        let dir = scratch("append");
        let path = dir.join("app.log");
        fs::write(&path, "old\n").unwrap();
        let mut file = RotatingFile::open(FileOptions::new(&path)).unwrap();
        file.write_line(b"new\n", SystemTime::now()).unwrap();
        file.flush().unwrap();
        drop(file);
        assert_eq!(fs::read_to_string(&path).unwrap(), "old\nnew\n");
        let mut file = RotatingFile::open(FileOptions::new(&path).append(false)).unwrap();
        file.write_line(b"fresh\n", SystemTime::now()).unwrap();
        file.flush().unwrap();
        drop(file);
        assert_eq!(fs::read_to_string(&path).unwrap(), "fresh\n");
        fs::remove_dir_all(&dir).unwrap();
    }
}

//! The log file, with rotation by size and by day. Runs on the writer thread.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use jiff::civil::Date;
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
        if let Some(mut file) = self.file.take() {
            file.flush()?;
        }
        let renamed = fs::rename(&self.options.path, rotated_path(&self.options.path));
        let file = if renamed.is_ok() {
            File::create(&self.options.path)?
        } else {
            reopen(&self.options.path)?
        };
        self.size = file.metadata()?.len();
        self.file = Some(BufWriter::new(file));
        self.date = date;
        renamed?;
        self.clean_up()
    }

    /// Deletes the oldest rotated files beyond `keep`.
    fn clean_up(&self) -> io::Result<()> {
        let Some(keep) = self.options.keep else {
            return Ok(());
        };
        let (stem, extension) = stem_and_extension(&self.options.path);
        let prefix = format!("{stem}_");
        let mut rotated: Vec<PathBuf> = fs::read_dir(folder(&self.options.path))?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    return false;
                };
                let Some(rest) = name.strip_prefix(&prefix) else {
                    return false;
                };
                // The timestamp starts with the year, which tells a rotated file apart from
                // another file whose name happens to share the stem.
                let dated = rest.starts_with(|c: char| c.is_ascii_digit());
                let (_, path_extension) = stem_and_extension(path);
                dated && path_extension == extension
            })
            .collect();
        // The timestamps sort by name, oldest first.
        rotated.sort();
        let excess = rotated.len().saturating_sub(keep);
        for path in &rotated[..excess] {
            fs::remove_file(path)?;
        }
        Ok(())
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

fn stem_and_extension(path: &Path) -> (String, String) {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    (stem, extension)
}

/// `<stem>_<local time>.<extension>` next to the file, with a counter added if that is taken.
fn rotated_path(path: &Path) -> PathBuf {
    let (stem, extension) = stem_and_extension(path);
    let time = ZonedDateTime::now()
        .strftime("%Y-%m-%d_%H-%M-%S")
        .to_string();
    let dot = if extension.is_empty() { "" } else { "." };
    let mut candidate = folder(path).join(format!("{stem}_{time}{dot}{extension}"));
    let mut counter = 1;
    while candidate.exists() {
        candidate = folder(path).join(format!("{stem}_{time}_{counter}{dot}{extension}"));
        counter += 1;
    }
    candidate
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
        file.clean_up().unwrap();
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
        file.clean_up().unwrap();
        drop(file);
        let names = files_in(&dir);
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(names, ["app.log", "app_2026_backup.log"]);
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

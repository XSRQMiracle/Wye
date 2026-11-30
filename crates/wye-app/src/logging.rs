//! File logging: `wye.log` plus up to four rotated predecessors (`wye.log.1` … `wye.log.4`),
//! each at most 1 MB. Writes go through a `tracing-appender` non-blocking worker so the
//! control and UI threads never wait for the disk. Real-time audio threads never log.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing_appender::non_blocking::WorkerGuard;

pub const LOG_FILE: &str = "wye.log";
const MAX_BYTES: u64 = 1024 * 1024;
/// Total number of files kept, including the active one.
const KEEP_FILES: usize = 5;

/// `~/Library/Logs/<app id>/` on macOS, `%LOCALAPPDATA%\<app id>\logs\` on Windows.
pub fn log_dir() -> PathBuf {
    let id = wye_core::settings::APP_ID;
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Logs").join(id));
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(|a| PathBuf::from(a).join(id).join("logs"));
    #[cfg(not(any(target_os = "macos", windows)))]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache").join(id));
    base.unwrap_or_else(|| std::env::temp_dir().join(id))
}

/// Size-limited log file that rotates `name` → `name.1` → … → `name.{keep-1}`.
pub struct RotatingFile {
    dir: PathBuf,
    name: String,
    max_bytes: u64,
    keep: usize,
    file: Option<File>,
    len: u64,
}

impl RotatingFile {
    pub fn new(dir: &Path, name: &str, max_bytes: u64, keep: usize) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut f = RotatingFile {
            dir: dir.to_path_buf(),
            name: name.to_string(),
            max_bytes,
            keep: keep.max(1),
            file: None,
            len: 0,
        };
        f.open()?;
        Ok(f)
    }

    fn path(&self, index: usize) -> PathBuf {
        if index == 0 {
            self.dir.join(&self.name)
        } else {
            self.dir.join(format!("{}.{index}", self.name))
        }
    }

    fn open(&mut self) -> io::Result<()> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path(0))?;
        self.len = file.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        let _ = std::fs::remove_file(self.path(self.keep - 1));
        for i in (0..self.keep - 1).rev() {
            let from = self.path(i);
            if from.exists() {
                std::fs::rename(&from, self.path(i + 1))?;
            }
        }
        self.open()
    }
}

impl Write for RotatingFile {
    fn write_fmt(&mut self, args: std::fmt::Arguments<'_>) -> io::Result<()> {
        self.write_all(args.to_string().as_bytes())
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.len > 0 && self.len + buf.len() as u64 > self.max_bytes {
            self.rotate()?;
        }
        if self.file.is_none() {
            self.open()?;
        }
        let file = self.file.as_mut().expect("log file open");
        let n = file.write(buf)?;
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.file.as_mut() {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

static GUARD: Mutex<Option<WorkerGuard>> = Mutex::new(None);

/// Installs the global subscriber (also forwards `log` records, e.g. from Tauri). Failing to
/// open the log file is not fatal: the app then runs without a log.
pub fn init() {
    let Ok(file) = RotatingFile::new(&log_dir(), LOG_FILE, MAX_BYTES, KEEP_FILES) else {
        return;
    };
    let (writer, guard) = tracing_appender::non_blocking(file);
    let ok = tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .try_init()
        .is_ok();
    if ok {
        *GUARD.lock().unwrap_or_else(|e| e.into_inner()) = Some(guard);
    }
}

/// Flushes pending log lines; call right before the process exits.
pub fn shutdown() {
    drop(GUARD.lock().unwrap_or_else(|e| e.into_inner()).take());
}

/// The last `n` lines across all retained logs, in chronological order.
pub fn tail(dir: &Path, n: usize) -> Vec<String> {
    let paths = std::iter::once(dir.join(LOG_FILE))
        .chain((1..KEEP_FILES).map(|i| dir.join(format!("{LOG_FILE}.{i}"))));
    let mut lines = Vec::new();
    for path in paths {
        if lines.len() == n {
            break;
        }
        if let Ok(log) = std::fs::read_to_string(path) {
            lines.extend(log.lines().rev().take(n - lines.len()).map(str::to_owned));
        }
    }
    lines.reverse();
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wye-app-log-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn rotates_and_keeps_a_bounded_number_of_files() {
        let dir = temp_dir("rotate");
        let mut f = RotatingFile::new(&dir, "t.log", 100, 3).unwrap();
        for i in 0..50 {
            writeln!(f, "line {i:03} ........").unwrap();
        }
        f.flush().unwrap();
        for i in 0..3 {
            let p = f.path(i);
            let len = std::fs::metadata(&p).unwrap().len();
            assert!(len <= 100, "{} is {len} bytes", p.display());
        }
        assert!(!f.path(3).exists());
        let last = std::fs::read_to_string(f.path(0)).unwrap();
        assert!(last.contains("line 049"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_spans_rotated_files() {
        let dir = temp_dir("tail");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{LOG_FILE}.2")), "y\nz\n").unwrap();
        std::fs::write(dir.join(format!("{LOG_FILE}.1")), "a\nb\nc\n").unwrap();
        std::fs::write(dir.join(LOG_FILE), "d\ne\n").unwrap();
        assert_eq!(tail(&dir, 3), vec!["c", "d", "e"]);
        assert_eq!(tail(&dir, 1), vec!["e"]);
        assert_eq!(tail(&dir, 6), vec!["z", "a", "b", "c", "d", "e"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! The log file, kept small: past `limit` bytes the file becomes `<name>.old.log` (replacing the one
//! before) and a new one starts, so at most about twice the limit stays on disk.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

/// 20 MB is a few months of normal logging
pub const LIMIT: u64 = 20 * 1024 * 1024;

pub struct RotatingLog {
    path: PathBuf,
    limit: u64,
    file: Option<File>,
    size: u64,
}

impl RotatingLog {
    pub fn open(path: &Path, limit: u64) -> std::io::Result<Self> {
        let mut log = RotatingLog { path: path.to_path_buf(), limit, file: None, size: 0 };
        log.reopen()?;
        if log.size > limit {
            log.rotate()?;
        }
        Ok(log)
    }

    fn reopen(&mut self) -> std::io::Result<()> {
        let f = OpenOptions::new().create(true).append(true).open(&self.path)?;
        self.size = f.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(f);
        Ok(())
    }

    /// The old file of this name: drime-od.log -> drime-od.old.log
    pub fn old_path(path: &Path) -> PathBuf {
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        path.with_file_name(format!("{stem}.old.log"))
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        self.file = None; // Windows renames only a file nobody has open
        let old = Self::old_path(&self.path);
        let _ = std::fs::remove_file(&old);
        if let Err(e) = std::fs::rename(&self.path, &old) {
            // someone else has it open: keep writing to it rather than lose the log
            self.reopen()?;
            return Err(e);
        }
        self.reopen()
    }
}

impl Write for RotatingLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.size > self.limit {
            let _ = self.rotate();
        }
        let f = match self.file.as_mut() {
            Some(f) => f,
            None => {
                self.reopen()?;
                self.file.as_mut().expect("just opened")
            }
        };
        let n = f.write(buf)?;
        self.size += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.as_mut().map_or(Ok(()), |f| f.flush())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_past_the_limit_and_keeps_one_old_file() {
        let dir = std::env::temp_dir().join(format!("od-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.log");
        std::fs::write(&p, vec![b'x'; 150]).unwrap();
        // already over the limit when opened: the old content moves aside right away
        let mut l = RotatingLog::open(&p, 100).unwrap();
        assert_eq!(std::fs::metadata(RotatingLog::old_path(&p)).unwrap().len(), 150);
        for _ in 0..12 {
            l.write_all(&[b'y'; 10]).unwrap();
        }
        l.flush().unwrap();
        drop(l);
        // 120 bytes written with a limit of 100: rotated once more, the new file holds the rest
        assert_eq!(std::fs::metadata(RotatingLog::old_path(&p)).unwrap().len(), 110);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 10);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

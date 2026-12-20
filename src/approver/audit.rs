//! Serialize a complete decision before the caller may act on it.
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) fn append(path: &Path, line: &str) -> io::Result<()> {
    persist(path, line).inspect_err(|_| {
        // A failed diagnostic must never turn a refusal into an approval.
        let _ = writeln!(io::stderr(), "approval audit failed; tool execution denied");
    })
}

fn persist(path: &Path, line: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if path.try_exists()? && !path.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    // Hold the advisory lock through short writes and sync across CLI and daemon.
    lock_record(&file)?;
    if file.metadata()?.len() != 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    write_record(&mut file, line)?;
    file.sync_data()
}

fn lock_record(file: &File) -> io::Result<()> {
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::Error(err)) => return Err(err),
            Err(TryLockError::WouldBlock) => {
                if start.elapsed() >= Duration::from_millis(250) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

fn write_record(writer: &mut impl Write, line: &str) -> io::Result<()> {
    writer.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ShortWriter {
        bytes: Vec<u8>,
        fail: Option<io::ErrorKind>,
    }

    impl Write for ShortWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if !self.bytes.is_empty() {
                if let Some(kind) = self.fail {
                    return Err(kind.into());
                }
            }
            let n = buf.len().min(3);
            self.bytes.extend_from_slice(&buf[..n]);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn short_writes_must_finish_the_record() {
        let mut writer = ShortWriter {
            bytes: Vec::new(),
            fail: None,
        };
        write_record(&mut writer, "decision=allow\n").unwrap();
        assert_eq!(writer.bytes, b"decision=allow\n");
    }

    #[test]
    fn full_disk_after_partial_append_is_an_error() {
        let mut writer = ShortWriter {
            bytes: Vec::new(),
            fail: Some(io::ErrorKind::StorageFull),
        };
        let err = write_record(&mut writer, "decision=allow\n").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(writer.bytes, b"dec");
    }
}

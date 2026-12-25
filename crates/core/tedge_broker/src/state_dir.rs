//! The directory the broker keeps its state in: one broker at a time, and only
//! files of a format it knows

use anyhow::bail;
use anyhow::Context;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use std::fs::File;
use std::fs::TryLockError;
use tracing::error;
use tracing::warn;

/// Goes up when an earlier version could not read the files any more, or would
/// misread them
const FORMAT: u32 = 1;
pub(crate) const FORMAT_FILE: &str = "format";
pub(crate) const LOCK_FILE: &str = "lock";

/// The state directory, locked until this is dropped or the process ends
#[derive(Debug)]
pub(crate) struct StateDir {
    _lock: Option<File>,
}

/// Creates the state directory if needed, and locks it: two brokers writing
/// the same files would damage them.
///
/// State of a later version, after a downgrade, is moved into a directory next
/// to the new state. A device that cannot connect any more would be worse than
/// one that starts without its queued messages.
pub(crate) fn open(dir: &Utf8Path) -> anyhow::Result<StateDir> {
    std::fs::create_dir_all(dir).with_context(|| format!("Cannot create {dir}"))?;
    let lock = lock(dir)?;
    let path = dir.join(FORMAT_FILE);
    let format = match std::fs::read(&path) {
        Ok(text) => {
            let text = String::from_utf8_lossy(&text);
            text.trim().parse().unwrap_or_else(|_| {
                warn!("Ignoring {path}, which is damaged");
                0
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) if crate::files::is_unreadable(&e) => {
            warn!("Ignoring {path}, which cannot be read: {e}");
            0
        }
        Err(e) => return Err(e).with_context(|| format!("Cannot read {path}")),
    };
    if format > FORMAT {
        let kept = set_aside(dir, format).with_context(|| {
            format!("Cannot move the state of a later version of the broker out of {dir}")
        })?;
        error!(
            "The state in {dir} was written by a later version of the broker. \
             Starting without it: it is kept in {kept}"
        );
    }
    if format != FORMAT {
        // A full disk is no reason not to start: state without a format is of
        // this version, and the next start writes it
        if let Err(e) = crate::files::write_atomically(&path, format!("{FORMAT}\n").as_bytes()) {
            warn!("Cannot write {path}: {e}");
        }
    }
    Ok(StateDir { _lock: lock })
}

const LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(20);

fn lock(dir: &Utf8Path) -> anyhow::Result<Option<File>> {
    let path = dir.join(LOCK_FILE);
    let mut options = File::options();
    let locked = crate::files::private(options.create(true).write(true).truncate(false))
        .open(&path)
        .map_err(TryLockError::Error)
        .and_then(|file| {
            // A program that the process of the previous broker was starting has the
            // file open too, for a moment
            for _ in 0..25 {
                match file.try_lock() {
                    Err(TryLockError::WouldBlock) => std::thread::sleep(LOCK_RETRY),
                    locked => return locked.map(|()| file),
                }
            }
            file.try_lock().map(|()| file)
        });
    match locked {
        Ok(file) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => {
            bail!("The state directory {dir} is in use by another broker")
        }
        // The disk is full, or it is a network file system without locks
        Err(TryLockError::Error(e)) => {
            warn!("Cannot lock {path}, make sure no other broker uses it: {e}");
            Ok(None)
        }
    }
}

fn set_aside(dir: &Utf8Path, format: u32) -> std::io::Result<Utf8PathBuf> {
    let prefix = format!("format-{format}");
    let target = (0..)
        .map(|n| match n {
            0 => dir.join(&prefix),
            n => dir.join(format!("{prefix}.{n}")),
        })
        .find(|path| !path.exists())
        .expect("one of them is free");
    std::fs::create_dir(&target)?;
    // The format last: if this stops halfway, the next start goes on with it
    let mut names = Vec::new();
    for entry in dir.read_dir_utf8()? {
        let name = entry?.file_name().to_owned();
        if name != LOCK_FILE && name != FORMAT_FILE && !name.starts_with("format-") {
            names.push(name);
        }
    }
    names.push(FORMAT_FILE.to_owned());
    for name in names {
        std::fs::rename(dir.join(&name), target.join(&name))?;
    }
    crate::files::sync_dir(&target)?;
    crate::files::sync_dir(dir)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> (tempfile::TempDir, Utf8PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(tmp.path()).unwrap().join("state");
        (tmp, dir)
    }

    #[test]
    fn only_one_broker_uses_a_state_directory() {
        let (_tmp, dir) = temp();
        let first = open(&dir).unwrap();
        let err = open(&dir).unwrap_err().to_string();
        assert!(err.contains("in use by another broker"), "{err}");
        drop(first);
        open(&dir).unwrap();
    }

    #[test]
    fn state_without_a_format_or_with_a_damaged_one_is_used() {
        for format in [None, Some(""), Some("x"), Some("1")] {
            let (_tmp, dir) = temp();
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("mqtt.dat"), "state").unwrap();
            if let Some(format) = format {
                std::fs::write(dir.join(FORMAT_FILE), format).unwrap();
            }
            open(&dir).unwrap();
            assert_eq!(std::fs::read(dir.join("mqtt.dat")).unwrap(), b"state");
            let format = std::fs::read_to_string(dir.join(FORMAT_FILE)).unwrap();
            assert_eq!(format.trim(), "1");
        }
    }

    #[test]
    fn a_format_that_cannot_be_read_as_text_is_damaged() {
        let (_tmp, dir) = temp();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(FORMAT_FILE), [0xff, 0xff]).unwrap();
        open(&dir).unwrap();
        assert_eq!(std::fs::read(dir.join(FORMAT_FILE)).unwrap(), b"1\n");
        if cfg!(windows) {
            return;
        }
        // Reading a directory fails, as reading a bad block of the flash does
        std::fs::remove_file(dir.join(FORMAT_FILE)).unwrap();
        std::fs::create_dir(dir.join(FORMAT_FILE)).unwrap();
        open(&dir).unwrap();
    }

    #[test]
    fn state_of_a_later_version_is_kept_aside() {
        let (_tmp, dir) = temp();
        for round in ["format-2", "format-2.1"] {
            std::fs::create_dir_all(dir.join("jetstream")).unwrap();
            std::fs::write(dir.join("jetstream/a"), round).unwrap();
            std::fs::write(dir.join(FORMAT_FILE), "2\n").unwrap();
            open(&dir).unwrap();
            assert!(!dir.join("jetstream").exists());
            let kept = dir.join(round);
            assert_eq!(
                std::fs::read_to_string(kept.join("jetstream/a")).unwrap(),
                round
            );
            assert_eq!(std::fs::read(kept.join(FORMAT_FILE)).unwrap(), b"2\n");
            assert_eq!(std::fs::read(dir.join(FORMAT_FILE)).unwrap(), b"1\n");
        }
    }
}

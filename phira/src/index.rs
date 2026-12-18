//! Ordered replacement of the app's single data.json. Reserve on the UI thread
//! before dispatching a snapshot. An older worker must never undo a newer save.
use anyhow::Result;
use std::{
    io::Write,
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};

pub(crate) static INDEX: Writer = Writer::new();

pub(crate) struct Writer {
    issued: AtomicU64,
    committed: Mutex<u64>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mode {
    // Existing gameplay and settings callers expect an immediate Result.
    Interactive,
    // Only during initialization or on blocking workers.
    Checkpoint,
}

impl Writer {
    pub(crate) const fn new() -> Self {
        Self {
            issued: AtomicU64::new(0),
            committed: Mutex::new(0),
        }
    }

    pub(crate) fn reserve(&self) -> u64 {
        self.issued.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(crate) fn replace(&self, root: &Path, revision: u64, bytes: &[u8], mode: Mode) -> Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(root)?;
        tmp.write_all(bytes)?;
        if mode == Mode::Checkpoint {
            tmp.as_file().sync_all()?;
        }
        let path = root.join("data.json");
        let mut retries = 0;
        loop {
            // Only the final rename is serialized. Never wait for sync_all or
            // a Windows sharing-violation retry while holding this mutex.
            let mut committed = self.committed.lock().unwrap();
            if revision <= *committed {
                return Ok(());
            }
            match tmp.persist(&path) {
                Ok(_) => {
                    *committed = revision;
                    break;
                }
                Err(e) if cfg!(windows) && mode == Mode::Checkpoint && retries < 3 && matches!(e.error.raw_os_error(), Some(5 | 32 | 33)) => {
                    drop(committed);
                    tmp = e.file;
                    retries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20 * retries));
                }
                Err(e) => return Err(e.error.into()),
            }
        }
        #[cfg(unix)]
        if mode == Mode::Checkpoint {
            // Some mounts reject directory fsync. The replacement already
            // happened, so do not report a failed write or retry the rename.
            if let Err(e) = std::fs::File::open(root).and_then(|dir| dir.sync_all()) {
                tracing::warn!(?e, "data.json replaced, directory sync could not be confirmed");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_worker_cannot_roll_back_a_newer_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let writer = Writer::new();
        let old = writer.reserve();
        let new = writer.reserve();
        writer.replace(dir.path(), new, b"new", Mode::Interactive)?;
        writer.replace(dir.path(), old, b"old", Mode::Checkpoint)?;
        assert_eq!(std::fs::read(dir.path().join("data.json"))?, b"new");
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn failed_replace_leaves_destination_and_cleans_temp() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("data.json");
        std::fs::create_dir(&dest)?;
        let writer = Writer::new();
        assert!(writer.replace(dir.path(), writer.reserve(), b"x", Mode::Checkpoint).is_err());
        assert!(dest.is_dir());
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }
}

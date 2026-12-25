//! The lock between cleanup and everything that uses the vault.
//!
//! A snapshot stores its ignored files first and creates its ref last. In between, nothing
//! names those files, and cleanup would take them for leftovers. So a snapshot holds this lock
//! shared from the first stored file until its ref exists, restore holds it shared while it
//! reads, and cleanup holds it alone. The operating system releases it if a process dies.

use crate::error::{Context, Result};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// Any number at a time: snapshot, restore.
    Shared,
    /// Only one, and nobody else: cleanup.
    Alone,
}

/// Takes the vault lock of one repository, waiting up to `patience`. `None` when it was still
/// taken by then. The lock is held until the returned file is dropped.
pub fn vault(state: &Path, hold: Hold, patience: Duration) -> Result<Option<File>> {
    let dir = state.join("lock");
    fs::create_dir_all(&dir).context(format!("cannot create {}", dir.display()))?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("vault.lock"))
        .context("cannot open the vault lock")?;
    let started = Instant::now();
    loop {
        let tried = match hold {
            Hold::Shared => file.try_lock_shared(),
            Hold::Alone => file.try_lock(),
        };
        match tried {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) if started.elapsed() < patience => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(e).context("cannot take the vault lock"),
        }
    }
}

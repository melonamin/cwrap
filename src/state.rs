//! Per-workspace runtime records and locks.

use std::fs::{self, File, TryLockError};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{Network, create_private_dir, write_private};

/// Profile choices made on the command line when a container was created.
/// They stay in effect until a rebuild changes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub profile: String,
    pub network: Option<Network>,
    pub ssh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub name: String,
    pub unix_time: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub path: PathBuf,
    /// Increases with every container, so replacements never reuse a name.
    pub generation: u64,
    pub container: Option<String>,
    pub volume: Option<String>,
    pub selection: Option<Selection>,
    pub last_operation: Option<Operation>,
}

pub struct StateDir {
    dir: PathBuf,
    id: String,
}

impl StateDir {
    pub fn new(dir: PathBuf, id: &str) -> Result<Self> {
        create_private_dir(&dir)?;
        Ok(Self {
            dir,
            id: id.to_string(),
        })
    }

    fn file(&self, suffix: &str) -> PathBuf {
        self.dir.join(format!("{}.{suffix}", self.id))
    }

    pub fn load(&self) -> Result<Record> {
        let path = self.file("json");
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("invalid state file {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Record::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub fn save(&self, record: &Record) -> Result<()> {
        write_private(&self.file("json"), &serde_json::to_vec_pretty(record)?)
    }

    pub fn remove(&self) -> Result<()> {
        match fs::remove_file(self.file("json")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// Serializes lifecycle operations. Released on drop or process exit.
    pub fn lock(&self) -> Result<File> {
        let file = open_lock(self.file("lock"))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                eprintln!("cwrap: waiting for another cwrap operation on this workspace");
                file.lock()?;
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        Ok(file)
    }

    /// Marks a guest session as active for as long as the returned file, or a
    /// process inheriting it, stays open.
    pub fn join_sessions(&self) -> Result<File> {
        let file = open_lock(self.file("sessions"))?;
        file.lock_shared()?;
        Ok(file)
    }

    /// Returns `None` while any session is active.
    pub fn exclude_sessions(&self) -> Result<Option<File>> {
        let file = open_lock(self.file("sessions"))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

fn open_lock(path: PathBuf) -> Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))
}

/// Lets `file`, and the lock it holds, survive `exec`.
pub fn keep_across_exec(file: &File) -> Result<()> {
    // SAFETY: the descriptor is valid while `file` is borrowed.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) } == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn sessions_block_exclusive_access() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateDir::new(dir.path().into(), "x").unwrap();
        let a = state.join_sessions().unwrap();
        let b = state.join_sessions().unwrap();
        assert!(state.exclude_sessions().unwrap().is_none());
        drop(a);
        assert!(state.exclude_sessions().unwrap().is_none());
        drop(b);
        // A child that another test is spawning holds a copy of every
        // descriptor until it executes, so the release can be delayed.
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.exclude_sessions().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the lock was not released");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn record_round_trips_and_can_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        let state = StateDir::new(dir.path().into(), "x").unwrap();
        assert_eq!(state.load().unwrap(), Record::default());
        let record = Record {
            generation: 3,
            container: Some("c-3".into()),
            selection: Some(Selection {
                profile: "agent".into(),
                network: Some(Network::HostOnly),
                ssh: true,
            }),
            ..Record::default()
        };
        state.save(&record).unwrap();
        assert_eq!(state.load().unwrap(), record);
        state.remove().unwrap();
        state.remove().unwrap();
        assert_eq!(state.load().unwrap(), Record::default());
    }
}

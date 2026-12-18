//! One P2Pool per P2Pool home. The owner (the node's service, the window or
//! the terminal) holds `owner.lock` for as long as it runs P2Pool, and
//! writes who it is to `owner.json`. Windows blocks reads of a locked file,
//! so the holder goes in that separate file.

use super::write_atomically;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};

/// Who runs P2Pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OwnerKind {
    Service,
    Window,
    Terminal,
}

/// The process that holds the lock, as `owner.json` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub kind: OwnerKind,
    pub pid: u32,
}

/// Why the lock was not taken.
#[derive(Debug, PartialEq, Eq)]
pub enum TakeError {
    /// Another handle holds it; the holder is known when `owner.json` reads.
    Busy(Option<Holder>),
    Io(String),
}

impl TakeError {
    pub fn message(&self) -> String {
        match self {
            Self::Busy(Some(Holder { kind, pid })) => match kind {
                OwnerKind::Service => format!(
                    "P2Pool is already running, started by the node's service (pid {pid})"
                ),
                OwnerKind::Window => format!(
                    "P2Pool is already running, started by the Pickaxe window (pid {pid})"
                ),
                OwnerKind::Terminal => format!(
                    "P2Pool is already running, started by `pickaxe p2pool run` in a terminal (pid {pid})"
                ),
            },
            Self::Busy(None) => "P2Pool is already running, started by another Pickaxe".to_string(),
            Self::Io(error) => format!("cannot take the P2Pool owner lock: {error}"),
        }
    }
}

/// The lock. Dropping it removes `owner.json` and then unlocks.
#[derive(Debug)]
pub struct OwnerLock {
    json: PathBuf,
    file: Option<File>,
}

impl Drop for OwnerLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.json);
        // Unlocked explicitly: closing alone does not release the lock
        // while a child forked meanwhile by another thread still holds
        // the open file until it execs.
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
        }
    }
}

fn open(home: &Path) -> Result<File, TakeError> {
    std::fs::create_dir_all(home)
        .map_err(|error| TakeError::Io(format!("{}: {error}", home.display())))?;
    let path = home.join("owner.lock");
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| TakeError::Io(format!("{}: {error}", path.display())))
}

fn holder(home: &Path) -> Option<Holder> {
    serde_json::from_slice(&std::fs::read(home.join("owner.json")).ok()?).ok()
}

/// Takes the lock for `kind`, or says who has it.
pub fn take(home: &Path, kind: OwnerKind) -> Result<OwnerLock, TakeError> {
    let file = open(home)?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => TakeError::Busy(holder(home)),
        std::fs::TryLockError::Error(error) => TakeError::Io(error.to_string()),
    })?;
    let json = home.join("owner.json");
    let text = serde_json::to_string(&Holder {
        kind,
        pid: std::process::id(),
    })
    .map_err(|error| TakeError::Io(error.to_string()))?;
    write_atomically(&json, text.as_bytes()).map_err(TakeError::Io)?;
    Ok(OwnerLock {
        json,
        file: Some(file),
    })
}

/// `Some` when another handle holds the lock (with the holder, when known).
/// It never keeps the lock.
pub fn busy(home: &Path) -> Option<Option<Holder>> {
    let file = open(home).ok()?;
    match file.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => Some(holder(home)),
        // Taken only to look: released at once, as the owner lock is.
        Ok(()) => {
            let _ = file.unlock();
            None
        }
        Err(_) => None,
    }
}

static PROCESS_KIND: AtomicU8 = AtomicU8::new(2);

/// What this process is, for the lock `OwnNode` takes. The window and the
/// service set it at their start; the default is `Terminal`.
pub fn set_process_kind(kind: OwnerKind) {
    PROCESS_KIND.store(kind as u8, Ordering::SeqCst);
}

pub fn process_kind() -> OwnerKind {
    match PROCESS_KIND.load(Ordering::SeqCst) {
        0 => OwnerKind::Service,
        1 => OwnerKind::Window,
        _ => OwnerKind::Terminal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p2pool::test_dir;

    #[test]
    fn a_second_take_in_the_same_home_is_busy_and_names_the_holder() {
        let home = test_dir("owner-busy");
        let _first = take(&home, OwnerKind::Service).unwrap();
        assert_eq!(
            take(&home, OwnerKind::Window).unwrap_err(),
            TakeError::Busy(Some(Holder {
                kind: OwnerKind::Service,
                pid: std::process::id()
            }))
        );
        assert_eq!(
            busy(&home),
            Some(Some(Holder {
                kind: OwnerKind::Service,
                pid: std::process::id()
            }))
        );
        drop(_first);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_lock_is_free_again_once_dropped() {
        let home = test_dir("owner-free");
        assert_eq!(busy(&home), None);
        drop(take(&home, OwnerKind::Terminal).unwrap());
        assert_eq!(busy(&home), None);
        assert!(!home.join("owner.json").exists());
        let again = take(&home, OwnerKind::Window).unwrap();
        drop(again);
        std::fs::remove_dir_all(&home).unwrap();
    }

    // What: a second handle on the lock's open file stays open when the
    // lock drops, as in a child another thread forked until it execs.
    // Why: closing alone leaves the flock held; the lock must unlock.
    // Look here if: busy() says another Pickaxe runs after the drop.
    #[test]
    fn a_handle_held_elsewhere_does_not_keep_the_dropped_lock() {
        let home = test_dir("owner-copy");
        let lock = take(&home, OwnerKind::Terminal).unwrap();
        let held = lock.file.as_ref().unwrap().try_clone().unwrap();
        drop(lock);
        assert_eq!(busy(&home), None);
        drop(take(&home, OwnerKind::Window).unwrap());
        drop(held);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_busy_message_says_the_nodes_service_runs_it() {
        let message = TakeError::Busy(Some(Holder {
            kind: OwnerKind::Service,
            pid: 42,
        }))
        .message();
        assert!(message.contains("already running"), "{message}");
        assert!(message.contains("service"), "{message}");
        assert!(message.contains("42"), "{message}");
        let unknown = TakeError::Busy(None).message();
        assert!(unknown.contains("already running") && !unknown.contains("pid"));
    }

    #[test]
    fn a_missing_or_broken_owner_file_leaves_the_holder_unknown() {
        let home = test_dir("owner-unknown");
        let lock = take(&home, OwnerKind::Service).unwrap();
        std::fs::write(home.join("owner.json"), b"not json").unwrap();
        assert_eq!(busy(&home), Some(None));
        std::fs::remove_file(home.join("owner.json")).unwrap();
        assert_eq!(busy(&home), Some(None));
        drop(lock);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_process_kind_defaults_to_terminal_and_can_be_set() {
        assert_eq!(process_kind(), OwnerKind::Terminal);
        set_process_kind(OwnerKind::Window);
        assert_eq!(process_kind(), OwnerKind::Window);
        set_process_kind(OwnerKind::Terminal);
    }
}

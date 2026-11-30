//! Scratch directories for the blob store.
//!
//! Both sides need a blob store on disk for the duration of one transfer and
//! never after it. The store outlives neither side's process, so the directory
//! is created up front and removed by [`ScratchDir`]'s `Drop` — which is why
//! nothing in this program calls `std::process::exit` on a path that matters.
//!
//! A run that is killed outright never gets to its `Drop`. Each directory
//! therefore holds a lock file that its owner keeps locked, so that the next
//! run in the same place can tell a leftover from a neighbour and remove it.

use std::{
    fs::{File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use iroh_blobs::Hash;
use rand::RngExt;

const SEND_PREFIX: &str = ".ahole-send-";
const RECV_PREFIX: &str = ".ahole-recv-";

/// The file inside a scratch directory that its owner keeps locked. The
/// operating system drops the lock when the process dies, however it dies, so
/// a directory whose lock can be taken belongs to nobody any more.
const LOCK_FILE: &str = "lock";

/// A directory that is removed when this value is dropped.
#[derive(Debug)]
pub struct ScratchDir {
    path: PathBuf,
    /// Held for as long as the directory is in use; see [`LOCK_FILE`].
    lock: Option<File>,
}

/// Whether anyone is still using a scratch directory.
#[derive(Debug, PartialEq, Eq)]
enum Liveness {
    /// Its lock is held: a run is using it right now.
    Live,
    /// It has a lock file and nobody holds it: left behind by a run that was
    /// killed before it could clean up.
    Stale,
    /// No lock file, or no way to ask. Not ours to judge, so not ours to
    /// delete.
    Unknown,
}

fn liveness(dir: &Path) -> Liveness {
    let Ok(lock) = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join(LOCK_FILE))
    else {
        return Liveness::Unknown;
    };
    // The lock goes again when `lock` is dropped at the end of this function.
    match lock.try_lock() {
        Ok(()) => Liveness::Stale,
        Err(TryLockError::WouldBlock) => Liveness::Live,
        Err(TryLockError::Error(_)) => Liveness::Unknown,
    }
}

impl ScratchDir {
    /// Creates `path` and takes its lock. A directory already there is
    /// replaced if a killed run left it behind, and refused otherwise.
    pub fn create(path: PathBuf) -> Result<Self> {
        // Twice, because a concurrent [`sweep`] can mistake a directory for a
        // stale one in the instant between its lock file appearing and the
        // lock being taken. Losing that race once is the worst case.
        for _ in 0..2 {
            if path.exists() {
                match liveness(&path) {
                    Liveness::Stale => std::fs::remove_dir_all(&path).with_context(|| {
                        format!("removing stale scratch directory {}", path.display())
                    })?,
                    Liveness::Live => anyhow::bail!(
                        "scratch directory {} is in use by another ahole run",
                        path.display()
                    ),
                    Liveness::Unknown => anyhow::bail!(
                        "scratch directory {} already exists and is not recognisably \
                         ours — delete it if no ahole run is using it",
                        path.display()
                    ),
                }
            }
            std::fs::create_dir_all(&path)
                .with_context(|| format!("creating scratch directory {}", path.display()))?;
            let lock_path = path.join(LOCK_FILE);
            let Ok(lock) = File::create(&lock_path) else {
                continue;
            };
            match lock.try_lock() {
                // A filesystem without locks: carry on without one. Nobody
                // else can take it either, so nobody will call this stale.
                Ok(()) | Err(TryLockError::Error(_)) => {}
                Err(TryLockError::WouldBlock) => continue,
            }
            if lock_path.exists() {
                return Ok(Self {
                    path,
                    lock: Some(lock),
                });
            }
        }
        anyhow::bail!(
            "could not set up scratch directory {}: something else keeps removing it",
            path.display()
        )
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        // Closed first: an open file cannot be deleted everywhere.
        drop(self.lock.take());
        match std::fs::remove_dir_all(&self.path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => eprintln!("warning: could not remove {}: {err}", self.path.display()),
        }
    }
}

/// Removes the scratch directories in `dir` that killed runs left behind.
///
/// Best effort, and careful: only directories with our names, and of those
/// only the ones whose lock file is there and unheld.
pub fn sweep(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with(SEND_PREFIX) || name.starts_with(RECV_PREFIX)) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() && liveness(&path) == Liveness::Stale {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Where the sender's store goes: beside the file being sent.
///
/// `ImportMode::TryReference` leaves the payload where it is, so what lands
/// here is small: the hash trees, and any file tiny enough to be inlined.
pub fn send_dir(beside: &Path) -> PathBuf {
    beside.join(format!("{SEND_PREFIX}{:016x}", rand::rng().random::<u64>()))
}

/// The receiver's store, inside the target directory: being on the same
/// filesystem is what lets a finished download be renamed into place.
pub fn recv_dir(target: &Path, hash: &Hash) -> PathBuf {
    target.join(format!("{RECV_PREFIX}{}", hash.to_hex()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_dir_cleans_up_after_itself() {
        let parent = tempfile::tempdir().unwrap();
        let path = send_dir(parent.path());
        {
            let scratch = ScratchDir::create(path.clone()).unwrap();
            assert!(scratch.path().is_dir());
            std::fs::write(scratch.path().join("blob"), b"data").unwrap();
        }
        assert!(
            !path.exists(),
            "the directory should be gone with its contents"
        );
    }

    #[test]
    fn a_directory_that_is_not_ours_is_refused_and_kept() {
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join(format!("{SEND_PREFIX}taken"));
        std::fs::create_dir(&path).unwrap();
        assert!(ScratchDir::create(path.clone()).is_err());
        sweep(parent.path());
        assert!(path.is_dir(), "no lock file, so it must be left alone");
    }

    #[test]
    fn a_directory_in_use_is_refused_and_kept() {
        let parent = tempfile::tempdir().unwrap();
        let path = recv_dir(parent.path(), &Hash::new(b"x"));
        let _running = ScratchDir::create(path.clone()).unwrap();
        assert!(ScratchDir::create(path.clone()).is_err());
        sweep(parent.path());
        assert!(
            path.is_dir(),
            "its lock is held, so it must survive a sweep"
        );
    }

    /// What a killed run leaves: the directory and its lock file, unheld.
    fn leftover(path: &Path) {
        std::fs::create_dir(path).unwrap();
        std::fs::write(path.join(LOCK_FILE), b"").unwrap();
        std::fs::write(path.join("blob"), b"half a download").unwrap();
    }

    #[test]
    fn a_leftover_directory_is_taken_over() {
        let parent = tempfile::tempdir().unwrap();
        let path = recv_dir(parent.path(), &Hash::new(b"x"));
        leftover(&path);
        let scratch = ScratchDir::create(path.clone()).unwrap();
        assert!(
            !scratch.path().join("blob").exists(),
            "what the dead run left must not leak into the new one"
        );
    }

    #[test]
    fn a_sweep_removes_only_leftovers() {
        let parent = tempfile::tempdir().unwrap();
        let stale_send = send_dir(parent.path());
        let stale_recv = recv_dir(parent.path(), &Hash::new(b"y"));
        leftover(&stale_send);
        leftover(&stale_recv);
        let bystander = parent.path().join("holiday");
        leftover(&bystander);

        sweep(parent.path());
        assert!(!stale_send.exists());
        assert!(!stale_recv.exists());
        assert!(bystander.is_dir(), "not one of our names");
    }
}

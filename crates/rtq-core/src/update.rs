//! The record that rtq is being updated. While it stands, tasks are kept but
//! nothing starts the background process, so that its program can be replaced.
//!
//! An update by hand is several commands, so no process is there to hold a lock
//! for all of it: the record is a file, and it runs out if it is forgotten.

use std::fs::File;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::formats;
use crate::store::Store;

/// How long after rtq stopped an update is taken to be given up.
const FORGOTTEN_AFTER: Duration = Duration::from_secs(60 * 60);
/// What refuses a start during an update says.
pub(crate) const NOT_STARTED: &str = "rtq is being updated, so it is not started; `rtq start \
                                      --end-update` starts it once the update is done, or if it \
                                      was given up";

#[derive(Serialize, Deserialize)]
pub(crate) struct Record {
    /// When the update asked rtq to stop, or when rtq then ended, if later.
    since_ms: u64,
}

/// Records that rtq is being updated, from `now_ms`.
pub(crate) fn record(store: &Store, now_ms: u64) -> Result<()> {
    let record = Record { since_ms: now_ms };
    let bytes = formats::encode(&formats::UPDATE, &record)?;
    crate::store::write_replace(&store.update_file(), &bytes)
}

pub(crate) fn remove(store: &Store) -> Result<()> {
    match std::fs::remove_file(store.update_file()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).context("cannot remove the record of the update")
        }
        _ => Ok(()),
    }
}

fn since(store: &Store) -> Option<u64> {
    let path = store.update_file();
    let bytes = std::fs::read(&path).ok()?;
    let record: Record = formats::decode(&formats::UPDATE, &path, &bytes).ok()?;
    Some(record.since_ms)
}

/// Whether an update is recorded, however old.
pub(crate) fn recorded(store: &Store) -> bool {
    since(store).is_some()
}

/// Whether an update is recorded and not yet taken to be given up. A time far
/// ahead, left by a clock that was set back, is not believed either.
pub(crate) fn recent(store: &Store, now_ms: u64) -> bool {
    since(store)
        .is_some_and(|since| u128::from(since.abs_diff(now_ms)) < FORGOTTEN_AFTER.as_millis())
}

/// Held by a command for as long as it runs: it runs the program file that an
/// update replaces.
pub(crate) fn in_use(store: &Store) -> Result<File> {
    let file = File::create(store.in_use_lock())?;
    file.lock_shared()?;
    Ok(file)
}

/// Waits until no command holds `in_use`. `false` if one still does after
/// `limit`.
pub(crate) fn wait_unused(store: &Store, limit: Duration) -> Result<bool> {
    let file = File::create(store.in_use_lock())?;
    let deadline = Instant::now() + limit;
    loop {
        if file.try_lock().is_ok() {
            return Ok(true);
        }
        if deadline.checked_duration_since(Instant::now()).is_none() {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Folder;

    fn store(folder: &Folder) -> Store {
        Store {
            home: folder.path().to_path_buf(),
        }
    }

    #[test]
    fn a_forgotten_update_runs_out() {
        let folder = Folder::new();
        let store = store(&folder);
        let now = 10 * 3_600_000;
        assert!(!recorded(&store) && !recent(&store, now));
        record(&store, now).unwrap();
        assert!(recorded(&store) && recent(&store, now));
        assert!(recent(&store, now + 3_599_999));
        assert!(!recent(&store, now + 3_600_000));
        assert!(!recent(&store, now - 3_600_000));
        assert!(recorded(&store));
        remove(&store).unwrap();
        assert!(!recorded(&store));
        // Removing what is not there is no error.
        remove(&store).unwrap();
    }

    #[test]
    fn a_record_that_cannot_be_removed_is_an_error() {
        let folder = Folder::new();
        let store = store(&folder);
        std::fs::create_dir(store.update_file()).unwrap();
        assert!(remove(&store).is_err());
    }

    #[test]
    fn a_command_that_ends_in_time_is_waited_for() {
        let folder = Folder::new();
        let store = store(&folder);
        let held = in_use(&store).unwrap();
        let ends = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(held);
        });
        assert!(wait_unused(&store, Duration::from_secs(20)).unwrap());
        ends.join().unwrap();
    }

    #[test]
    fn commands_are_waited_for() {
        let folder = Folder::new();
        let store = store(&folder);
        assert!(wait_unused(&store, Duration::ZERO).unwrap());
        let held = (in_use(&store).unwrap(), in_use(&store).unwrap());
        assert!(!wait_unused(&store, Duration::from_millis(100)).unwrap());
        drop(held);
        assert!(wait_unused(&store, Duration::ZERO).unwrap());
    }
}

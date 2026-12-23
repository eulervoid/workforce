//! The free space of the disks that checks write to. A command that fails for lack of space says so
//! only in its own words, and the space may be back by the time it ends, as it removes what it
//! wrote, so the space is measured while it runs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use bytesize::ByteSize;

/// A disk with less than this free is full: a build or a test suite fails with some space left, as
/// the file it could not write is larger than that.
const FULL_BELOW: u64 = 512 * 1024 * 1024;

/// A small disk, such as a `/tmp` in memory, is full with less than this part of it free.
const FULL_BELOW_PART: u64 = 20;

/// How often the space is measured while a command runs.
const MEASURE_EVERY: Duration = Duration::from_secs(1);

/// Where commands in the sandbox keep their temporary files, whatever `TMPDIR` says.
const SANDBOX_TEMPORARY: &str = "/tmp";

/// A disk that is full: what was free on it when it was measured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FullDisk {
    /// A directory on it.
    pub directory: PathBuf,
    pub free: ByteSize,
}

/// The first full disk among those that checks write to: that of `data_dir` and those of the
/// temporary files. A disk that cannot be measured is not taken for a full one.
pub(crate) fn full_disk(data_dir: &Path) -> Option<FullDisk> {
    [
        data_dir.to_path_buf(),
        std::env::temp_dir(),
        PathBuf::from(SANDBOX_TEMPORARY),
    ]
    .into_iter()
    .find_map(|directory| {
        let disk = rustix::fs::statvfs(&directory).ok()?;
        let free = disk.f_bavail.saturating_mul(disk.f_frsize);
        let size = disk.f_blocks.saturating_mul(disk.f_frsize);
        is_full(free, size).then_some(FullDisk {
            directory,
            free: ByteSize::b(free),
        })
    })
}

/// Whether a disk of `size` bytes with `free` of them free is full.
fn is_full(free: u64, size: u64) -> bool {
    free < FULL_BELOW.min(size / FULL_BELOW_PART)
}

/// Runs `command` to its end and measures the disks with `full_disk` as it starts, every
/// [`MEASURE_EVERY`] and as it ends: what came of it, and the first full disk found.
pub(crate) async fn measured_during<T>(
    command: impl Future<Output = T>,
    full_disk: impl Fn() -> Option<FullDisk>,
) -> (T, Option<FullDisk>) {
    let mut command = std::pin::pin!(command);
    let mut measure = tokio::time::interval(MEASURE_EVERY);
    measure.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut found = None;
    loop {
        tokio::select! {
            biased;
            output = &mut command => return (output, found.or_else(full_disk)),
            _ = measure.tick(), if found.is_none() => found = full_disk(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn full() -> FullDisk {
        FullDisk {
            directory: PathBuf::from("/data"),
            free: ByteSize::b(0),
        }
    }

    #[test]
    fn a_disk_is_full_below_a_fixed_amount_and_a_small_one_below_a_part_of_it() {
        assert!(is_full(GIB / 4, 900 * GIB));
        assert!(!is_full(GIB, 900 * GIB));
        assert!(!is_full(GIB / 4, GIB), "a quarter of a small disk is free");
        assert!(is_full(GIB / 100, GIB));
        assert!(!is_full(0, 0), "a file system without a size has no limit");
    }

    #[tokio::test(start_paused = true)]
    async fn a_disk_that_was_full_only_while_the_command_ran_is_found() {
        let is_full = Cell::new(false);
        let command = async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            is_full.set(true);
            tokio::time::sleep(Duration::from_secs(5)).await;
            // What it wrote is removed before it ends.
            is_full.set(false);
            tokio::time::sleep(Duration::from_secs(10)).await;
            "failed"
        };
        let measured = measured_during(command, || is_full.get().then(full)).await;
        assert_eq!(measured, ("failed", Some(full())));
    }

    #[tokio::test(start_paused = true)]
    async fn a_disk_that_is_full_only_as_the_command_ends_is_found_and_else_none_is() {
        let is_full = Cell::new(false);
        let command = async {
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            is_full.set(true);
        };
        let (_, found) = measured_during(command, || is_full.get().then(full)).await;
        assert_eq!(found, Some(full()));

        let command = tokio::time::sleep(Duration::from_secs(5));
        assert_eq!(measured_during(command, || None).await.1, None);
    }
}

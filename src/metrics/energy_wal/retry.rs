// Copyright 2025 Lablup Inc. and Jeongkyu Shin
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Bounded retry for WAL file operations another process is blocking
//! (issue #555). The rollover of `record` uses it too, right after it closes a
//! segment.
//!
//! The WAL is opened with `share_mode(0)` on Windows, so an open fails while
//! any other process has a data handle on the file, however briefly and
//! however permissive that handle's own share mode is. Virus scanners and
//! indexers open files right after they are written, which is exactly when
//! the WAL is reopened. No Unix call used here fails for that reason, so on
//! Unix every error is returned at once.

use std::io;
use std::thread;
use std::time::{Duration, Instant};

/// Longest time one operation waits for the file to become free.
pub(super) const RETRY_BUDGET: Duration = Duration::from_secs(1);

const FIRST_DELAY: Duration = Duration::from_millis(10);
const MAX_DELAY: Duration = Duration::from_millis(100);

/// `ERROR_ACCESS_DENIED`.
const ACCESS_DENIED: i32 = 5;
/// `ERROR_SHARING_VIOLATION`.
const SHARING_VIOLATION: i32 = 32;

/// What is being retried. The operations report a busy file differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileOp {
    /// Opening or deleting a file.
    Open,
    /// Renaming over an existing file.
    Rename,
}

/// Whether a Windows error code means another handle is in the way.
///
/// A held rename *source* fails with 32, because the rename has to open it.
/// A held rename *target* fails with 5: `MoveFileExW` reports the kernel's
/// `STATUS_ACCESS_DENIED`, and `std::fs::rename` returns that code when its
/// fallback fails too. For an open, 5 is a permission problem that waiting
/// does not solve.
///
/// 33 (`ERROR_LOCK_VIOLATION`) is left out. It reports a byte-range lock hit
/// by a read or a write, not a failed open, and with `share_mode(0)` nobody
/// else has a handle to lock through once the open succeeded.
pub(super) fn is_busy_code(op: FileOp, code: i32) -> bool {
    code == SHARING_VIOLATION || (op == FileOp::Rename && code == ACCESS_DENIED)
}

/// Run `f`, waiting up to [`RETRY_BUDGET`] while the file is busy.
///
/// Sleeps between attempts, so async callers must be on a blocking thread.
pub(crate) fn while_busy<T>(op: FileOp, f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    // The numbers mean something else on Unix (32 is `EPIPE`, 5 is `EIO`).
    let is_busy = |e: &io::Error| {
        cfg!(windows) && e.raw_os_error().is_some_and(|code| is_busy_code(op, code))
    };
    retry_while(RETRY_BUDGET, is_busy, f)
}

/// Repeat `f` until it succeeds, fails with an error `is_busy` rejects, or
/// `budget` is used up. The last attempt runs when the budget ends, and its
/// error is returned unchanged.
fn retry_while<T>(
    budget: Duration,
    is_busy: impl Fn(&io::Error) -> bool,
    mut f: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let deadline = Instant::now() + budget;
    let mut delay = FIRST_DELAY;
    loop {
        match f() {
            Err(e) if is_busy(&e) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(e);
                }
                thread::sleep(delay.min(left));
                delay = (delay * 2).min(MAX_DELAY);
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn busy() -> io::Error {
        io::Error::from(io::ErrorKind::WouldBlock)
    }

    fn is_would_block(e: &io::Error) -> bool {
        e.kind() == io::ErrorKind::WouldBlock
    }

    #[test]
    fn a_busy_file_is_retried_until_it_is_free() {
        let mut attempts = 0;
        let result = retry_while(Duration::from_secs(60), is_would_block, || {
            attempts += 1;
            if attempts < 4 { Err(busy()) } else { Ok(7) }
        });
        assert_eq!(result.unwrap(), 7);
        assert_eq!(attempts, 4);
    }

    #[test]
    fn a_file_that_stays_busy_returns_the_error_when_the_budget_ends() {
        let budget = Duration::from_millis(50);
        let started = Instant::now();
        let mut attempts = 0;
        let result: io::Result<()> = retry_while(budget, is_would_block, || {
            attempts += 1;
            Err(busy())
        });
        assert!(is_would_block(&result.unwrap_err()));
        assert!(attempts > 1);
        assert!(started.elapsed() >= budget);
    }

    #[test]
    fn other_errors_are_returned_at_once() {
        let mut attempts = 0;
        let result: io::Result<()> = retry_while(RETRY_BUDGET, is_would_block, || {
            attempts += 1;
            Err(io::Error::from(io::ErrorKind::NotFound))
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn access_denied_counts_as_busy_only_for_a_rename() {
        assert!(is_busy_code(FileOp::Open, SHARING_VIOLATION));
        assert!(is_busy_code(FileOp::Rename, SHARING_VIOLATION));
        assert!(is_busy_code(FileOp::Rename, ACCESS_DENIED));
        assert!(!is_busy_code(FileOp::Open, ACCESS_DENIED));
        assert!(!is_busy_code(FileOp::Open, 33));
    }

    /// On Unix 32 is `EPIPE` and 5 is `EIO`. Neither may cost a retry.
    #[cfg(unix)]
    #[test]
    fn unix_never_retries() {
        for op in [FileOp::Open, FileOp::Rename] {
            for code in [SHARING_VIOLATION, ACCESS_DENIED] {
                let mut attempts = 0;
                let result: io::Result<()> = while_busy(op, || {
                    attempts += 1;
                    Err(io::Error::from_raw_os_error(code))
                });
                assert_eq!(result.unwrap_err().raw_os_error(), Some(code));
                assert_eq!(attempts, 1);
            }
        }
    }
}

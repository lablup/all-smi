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

//! Daily log files with a bounded history, for services whose supervisor
//! neither keeps nor rotates what they print: the Windows Service Control
//! Manager (issue #311) and launchd (issue #578).
//!
//! Writes are synchronous rather than going through
//! `tracing_appender::non_blocking`. A metrics exporter logs a handful
//! of lines a minute, so the throughput argument for a background writer
//! does not apply, and the buffered variant can lose the last lines when
//! the process exits, which are exactly the lines that matter: the
//! energy WAL flush and the reason for a shutdown.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing_appender::rolling::{RollingFileAppender, RollingWriter, Rotation};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::common::paths;

/// Makes `all-smi api` log to files in this directory instead of standard
/// output.
pub const LOG_DIR_ENV: &str = "ALL_SMI_LOG_DIR";

/// Log filename prefix. The rolling appender inserts the date between
/// the prefix and the suffix, so files are named `all-smi.2026-08-05.log`.
pub const LOG_FILE_PREFIX: &str = "all-smi";

/// Log filename suffix.
pub const LOG_FILE_SUFFIX: &str = "log";

/// How many daily log files to retain. Two weeks is enough to
/// investigate a weekend incident on Monday without letting an idle
/// exporter fill a system volume.
pub const LOG_RETENTION_FILES: usize = 14;

/// The directory named by [`LOG_DIR_ENV`], if any.
pub(crate) fn dir_from_env() -> Option<PathBuf> {
    dir_from(std::env::var_os(LOG_DIR_ENV))
}

fn dir_from(value: Option<OsString>) -> Option<PathBuf> {
    value
        .filter(|value| !value.is_empty())
        .map(|value| paths::expand_tilde(Path::new(&value)))
}

/// Install a subscriber that logs to daily files in `dir`, and return `dir`.
/// The directory is created if it does not exist.
pub fn init(dir: &Path) -> Result<PathBuf, String> {
    let log = DailyLog::open(dir)?;
    tracing_subscriber::registry()
        .with(super::log_filter())
        .with(
            tracing_subscriber::fmt::layer()
                // A log file is not a terminal; escape sequences in it
                // would corrupt every downstream reader.
                .with_ansi(false)
                .with_writer(log),
        )
        .try_init()
        .map_err(|e| format!("could not install the file logging subscriber: {e}"))?;
    Ok(dir.to_path_buf())
}

/// The appender plus the removal of old files.
///
/// The appender can prune by itself, but it would also count, and in the end
/// delete, `all-smi.log`: the file launchd keeps open for standard output,
/// where a panic message goes.
struct DailyLog {
    appender: RollingFileAppender,
    dir: PathBuf,
    /// Days since the epoch at the last pruning.
    pruned_on: AtomicU64,
}

impl DailyLog {
    fn open(dir: &Path) -> Result<Self, String> {
        let appender = RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix(LOG_FILE_PREFIX)
            .filename_suffix(LOG_FILE_SUFFIX)
            .build(dir)
            .map_err(|e| format!("could not open a log file in {}: {e}", dir.display()))?;
        prune(dir, &today());
        Ok(Self {
            appender,
            dir: dir.to_path_buf(),
            pruned_on: AtomicU64::new(days_since_epoch()),
        })
    }
}

impl<'a> MakeWriter<'a> for DailyLog {
    type Writer = RollingWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        // First, because this is what starts the file of a new day.
        let writer = self.appender.make_writer();
        let day = days_since_epoch();
        if self.pruned_on.swap(day, Ordering::Relaxed) != day {
            prune(&self.dir, &today());
        }
        writer
    }
}

fn days_since_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() / 86_400)
}

/// The date the appender puts into the current file name, which is in UTC.
fn today() -> String {
    jiff::Timestamp::now().strftime("%Y-%m-%d").to_string()
}

/// The date in a file name the appender made, or `None` for any other file.
fn date_in(name: &str) -> Option<&str> {
    let date = name
        .strip_prefix(LOG_FILE_PREFIX)?
        .strip_prefix('.')?
        .strip_suffix(LOG_FILE_SUFFIX)?
        .strip_suffix('.')?;
    let is_date = date.len() == 10
        && date.bytes().enumerate().all(|(i, byte)| match i {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    is_date.then_some(date)
}

/// Delete the oldest files until [`LOG_RETENTION_FILES`] are left, counting
/// the one of `today`. That one is never deleted: it is open, and after a
/// clock correction it need not be the newest.
///
/// A failure is not reported. There is nothing better to do than to try
/// again the next day, and this can run inside a logging call.
fn prune(dir: &Path, today: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut old: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| date_in(name).is_some_and(|date| date != today))
        .collect();
    // ISO dates sort by time.
    old.sort_unstable_by(|a, b| b.cmp(a));
    for name in old.iter().skip(LOG_RETENTION_FILES - 1) {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_dated_file_appears_and_receives_the_lines() {
        let temp = tempfile::tempdir().unwrap();
        // launchd does not create the directory for a hand-copied plist.
        let dir = temp.path().join("logs");
        let log = DailyLog::open(&dir).unwrap();
        log.make_writer().write_all(b"a line\n").unwrap();

        let names = names(&dir);
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].starts_with("all-smi."), "{names:?}");
        assert!(date_in(&names[0]).is_some(), "{names:?}");
        let text = fs::read_to_string(dir.join(&names[0])).unwrap();
        assert_eq!(text, "a line\n");
    }

    #[test]
    fn a_directory_that_cannot_be_used_is_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("file");
        fs::write(&file, b"").unwrap();
        let Err(error) = DailyLog::open(&file) else {
            panic!("a file is not a log directory");
        };
        assert!(error.contains(&file.display().to_string()), "{error}");
        assert_eq!(names(temp.path()), ["file"]);
    }

    #[test]
    fn only_the_oldest_dated_files_are_removed() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for day in 1..=20 {
            fs::write(dir.join(format!("all-smi.2026-01-{day:02}.log")), b"").unwrap();
        }
        let others = [
            "all-smi.log",
            "all-smi.old.log",
            "all-smi.2026-01-01.log.gz",
        ];
        for name in others {
            fs::write(dir.join(name), b"").unwrap();
        }

        prune(dir, "2026-01-20");

        let kept = names(dir);
        for name in others {
            assert!(kept.iter().any(|kept| kept == name), "{name}: {kept:?}");
        }
        let dated: Vec<&str> = kept.iter().filter_map(|name| date_in(name)).collect();
        assert_eq!(dated.len(), LOG_RETENTION_FILES);
        assert_eq!(dated.first(), Some(&"2026-01-07"));
        assert_eq!(dated.last(), Some(&"2026-01-20"));
    }

    /// The clock of a machine without a battery starts in the past.
    #[test]
    fn the_file_in_use_survives_a_wrong_clock() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for day in 1..=20 {
            fs::write(dir.join(format!("all-smi.2026-01-{day:02}.log")), b"").unwrap();
        }
        fs::write(dir.join("all-smi.1970-01-01.log"), b"").unwrap();

        prune(dir, "1970-01-01");

        let kept = names(dir);
        assert_eq!(kept.len(), LOG_RETENTION_FILES);
        assert_eq!(kept[0], "all-smi.1970-01-01.log");
    }

    #[test]
    fn an_empty_variable_counts_as_unset() {
        assert_eq!(dir_from(None), None);
        assert_eq!(dir_from(Some("".into())), None);
        let dir = PathBuf::from("/var/log/all-smi");
        assert_eq!(dir_from(Some("/var/log/all-smi".into())), Some(dir));
    }
}

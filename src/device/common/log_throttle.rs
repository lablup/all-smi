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

//! Rate-limited diagnostics for conditions that recur on every collection.
//!
//! A reader that cannot parse a field, or whose tool keeps failing, hits the
//! same condition once per tick for as long as it lasts. Printing it each time
//! floods the service log and writes over the TUI.

use std::collections::HashMap;
use std::io::Write;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::parsing::sanitize::{MAX_TEXT_BYTES, sanitize_text};

/// How often one key may print.
const WARN_INTERVAL: Duration = Duration::from_secs(300);

/// When a key last printed, and how many messages it has dropped since.
struct Entry {
    printed_at: Instant,
    suppressed: u64,
}

/// Bounded by the number of call sites, since every key is a constant.
#[derive(Default)]
struct LogThrottle {
    entries: Mutex<HashMap<&'static str, Entry>>,
}

impl LogThrottle {
    /// Whether `key` may print at `now`. `Some` carries the number of messages
    /// dropped since it last did.
    fn admit(&self, key: &'static str, now: Instant) -> Option<u64> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(key)
            && now.saturating_duration_since(entry.printed_at) < WARN_INTERVAL
        {
            entry.suppressed += 1;
            return None;
        }
        let entry = Entry {
            printed_at: now,
            suppressed: 0,
        };
        Some(entries.insert(key, entry).map_or(0, |old| old.suppressed))
    }

    /// The lock is released before `message` is built and `sink` is called: a
    /// blocked terminal must not stop the other readers.
    fn warn_at(
        &self,
        key: &'static str,
        now: Instant,
        message: impl FnOnce() -> String,
        sink: impl FnOnce(&str),
    ) {
        let Some(suppressed) = self.admit(key, now) else {
            return;
        };
        // Messages quote tool output, which is neither bounded nor clean.
        let message = message();
        let mut line = sanitize_text(message.trim_end(), MAX_TEXT_BYTES).into_owned();
        if suppressed > 0 {
            line.push_str(&format!(" ({suppressed} similar messages suppressed)"));
        }
        line.push('\n');
        sink(&line);
    }
}

/// Print to stderr the first time `key` reports, then at most once per
/// [`WARN_INTERVAL`] (300 s), appending "(N similar messages suppressed)" when
/// any were dropped.
///
/// `key` names the call site. `message` is evaluated only when it will be
/// printed, always as one line.
pub fn warn_throttled(key: &'static str, message: impl FnOnce() -> String) {
    static THROTTLE: LazyLock<LogThrottle> = LazyLock::new(LogThrottle::default);
    THROTTLE.warn_at(key, Instant::now(), message, |line| {
        // Unlike `eprintln!`, a closed stderr is not a panic.
        let _ = std::io::stderr().write_all(line.as_bytes());
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// A throttle with a recording sink.
    #[derive(Default)]
    struct Recorder {
        throttle: LogThrottle,
        lines: Vec<String>,
    }

    impl Recorder {
        fn warn(&mut self, key: &'static str, now: Instant, message: &str) {
            let lines = &mut self.lines;
            self.throttle.warn_at(
                key,
                now,
                || message.to_string(),
                |line| lines.push(line.to_string()),
            );
        }
    }

    #[test]
    fn a_hundred_calls_print_once_and_the_next_line_counts_the_rest() {
        let mut log = Recorder::default();
        let t0 = Instant::now();
        for i in 0..100 {
            log.warn("a", t0 + Duration::from_secs(i), &format!("failure {i}"));
        }
        assert_eq!(log.lines, ["failure 0\n"]);

        log.warn("a", t0 + WARN_INTERVAL, "failure again");
        assert_eq!(
            log.lines[1],
            "failure again (99 similar messages suppressed)\n"
        );

        // The count starts over, and is left out when nothing was dropped.
        log.warn("a", t0 + WARN_INTERVAL * 2, "once more");
        assert_eq!(log.lines[2], "once more\n");
    }

    #[test]
    fn keys_are_throttled_independently() {
        let mut log = Recorder::default();
        let t0 = Instant::now();
        log.warn("a", t0, "first");
        log.warn("b", t0, "second");
        assert_eq!(log.lines, ["first\n", "second\n"]);
    }

    #[test]
    fn a_suppressed_message_is_never_built() {
        let throttle = LogThrottle::default();
        let built = Cell::new(0);
        let t0 = Instant::now();
        for _ in 0..10 {
            throttle.warn_at(
                "a",
                t0,
                || {
                    built.set(built.get() + 1);
                    String::new()
                },
                |_| {},
            );
        }
        assert_eq!(built.get(), 1);
    }

    #[test]
    fn the_lock_is_free_while_the_message_is_built_and_written() {
        let throttle = LogThrottle::default();
        let free = || assert!(throttle.entries.try_lock().is_ok());
        throttle.warn_at(
            "a",
            Instant::now(),
            || {
                free();
                String::new()
            },
            |_| free(),
        );
    }

    #[test]
    fn tool_output_is_printed_as_one_bounded_line() {
        let mut log = Recorder::default();
        let noisy = format!("one\ntwo\u{7}{}\n", "x".repeat(10 * MAX_TEXT_BYTES));
        log.warn("a", Instant::now(), &noisy);
        assert!(log.lines[0].starts_with("one twoxxx"));
        assert_eq!(log.lines[0].len(), MAX_TEXT_BYTES + 1);
        assert_eq!(log.lines[0].matches('\n').count(), 1);
    }
}

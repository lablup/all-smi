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

//! Turning the CSV rows of `hl-smi -l` into one section per interval.

use std::fmt::Write;
use std::io::{BufRead, Read};
use std::sync::atomic::{AtomicBool, Ordering};

use super::store::MetricsStore;

/// Longest accepted output line. A real row is about 150 bytes.
const MAX_LINE_BYTES: u64 = 4096;

/// Most rows kept for one snapshot. Far above any device count, so reaching it
/// means that the output is not a device list.
const MAX_SNAPSHOT_LINES: usize = 1024;

/// The snapshot being read.
///
/// hl-smi prints one row per device with rising indices and starts over at the
/// next interval, with nothing in between. An index that does not rise
/// therefore starts a new snapshot, whatever the first index is. The last
/// index of the previous snapshot tells when the current one is complete, so
/// that it does not wait for the next interval; only the very first one does.
#[derive(Debug, Default)]
pub(super) struct SnapshotAccumulator {
    rows: String,
    lines: usize,
    /// Index of the row read last.
    previous: Option<u32>,
    /// Index that ended the previous snapshot.
    last_index: Option<u32>,
    /// `rows` has been handed to the store.
    published: bool,
    /// The snapshot reached [`MAX_SNAPSHOT_LINES`]; ignore the rest of it.
    discarded: bool,
    /// Lines read since the last pause, and whether one is due already.
    lines_since_pause: usize,
    pause_due: bool,
}

impl SnapshotAccumulator {
    /// Whether the reader should pause now: after every snapshot, and after
    /// as many lines without one as a snapshot may have. hl-smi prints once
    /// per interval; output that never pauses must not keep a core busy, and
    /// the full pipe then slows down whatever writes it.
    pub(super) fn take_pause(&mut self) -> bool {
        let due = self.pause_due || self.lines_since_pause >= MAX_SNAPSHOT_LINES;
        if due {
            self.pause_due = false;
            self.lines_since_pause = 0;
        }
        due
    }

    fn add_line(&mut self, line: &str, store: &MetricsStore) {
        self.lines_since_pause += 1;
        // Error text and blank lines are not rows.
        let Some(index) = line
            .split_once(',')
            .and_then(|(index, _)| index.trim().parse::<u32>().ok())
        else {
            return;
        };

        if let Some(previous) = self.previous
            && index <= previous
        {
            if !self.discarded {
                self.publish(store);
                self.last_index = Some(previous);
            }
            self.rows.clear();
            self.lines = 0;
            self.discarded = false;
        }
        self.previous = Some(index);
        if self.discarded {
            return;
        }

        let _ = writeln!(self.rows, "{line}");
        self.lines += 1;
        self.published = false;
        if self.lines >= MAX_SNAPSHOT_LINES {
            self.rows = String::new();
            self.lines = 0;
            self.discarded = true;
        } else if self.last_index.is_some_and(|last| index >= last) {
            // Complete. Should a device have been added, its row follows and
            // the longer section is published again.
            self.publish(store);
        }
    }

    fn publish(&mut self, store: &MetricsStore) {
        if !self.published {
            store.push_section(self.rows.clone());
            self.published = true;
            self.pause_due = true;
        }
    }
}

/// Read one line of hl-smi output.
///
/// Returns `false` when the stream is over: EOF, a read error, or a line that
/// is not terminated within [`MAX_LINE_BYTES`]. Also when the child was given
/// up while the line was awaited: the store then belongs to the next child.
pub(super) fn pump_hlsmi_line<R: BufRead>(
    reader: &mut R,
    acc: &mut SnapshotAccumulator,
    store: &MetricsStore,
    given_up: &AtomicBool,
) -> bool {
    let mut line = Vec::new();
    let read = reader
        .by_ref()
        .take(MAX_LINE_BYTES)
        .read_until(b'\n', &mut line);
    // An unterminated line is EOF, the tail of a killed child, or too long.
    if read.is_err() || line.last() != Some(&b'\n') || given_up.load(Ordering::Acquire) {
        return false;
    }
    acc.add_line(String::from_utf8_lossy(&line).trim(), store);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn row(index: u32) -> String {
        format!(
            "{index}, UUID-{index}, HL-325L, 1.22.1, 131072 MiB, 672 MiB, 130400 MiB, 226 W, 850 W, 36 C, 0 %\n"
        )
    }

    fn parts() -> (SnapshotAccumulator, MetricsStore, AtomicBool) {
        (
            SnapshotAccumulator::default(),
            MetricsStore::new(),
            AtomicBool::new(false),
        )
    }

    /// Feeds rows one at a time and reports the device indices of the section
    /// each one published, if it did.
    struct Feed {
        acc: SnapshotAccumulator,
        store: MetricsStore,
    }

    impl Feed {
        fn new() -> Self {
            Self {
                acc: SnapshotAccumulator::default(),
                store: MetricsStore::new(),
            }
        }

        fn text(&mut self, text: &str) -> Option<Vec<u32>> {
            self.store.clear();
            let mut reader = Cursor::new(text);
            assert!(pump_hlsmi_line(
                &mut reader,
                &mut self.acc,
                &self.store,
                &AtomicBool::new(false)
            ));
            let data = self.store.get_latest_data().ok()?;
            Some(data.devices.iter().map(|device| device.index).collect())
        }

        fn rows(&mut self, indices: &[u32]) -> Vec<Option<Vec<u32>>> {
            indices.iter().map(|&i| self.text(&row(i))).collect()
        }
    }

    #[test]
    fn text_that_is_not_csv_is_neither_kept_nor_published() {
        let text = "Failed to initialize the driver, retrying\n5 errors\n\n".repeat(10_000);
        let mut reader = Cursor::new(text);
        let (mut acc, store, given_up) = parts();
        while pump_hlsmi_line(&mut reader, &mut acc, &store, &given_up) {}
        assert_eq!(reader.position(), reader.get_ref().len() as u64);
        assert!(acc.lines < MAX_SNAPSHOT_LINES);
        assert_eq!((acc.lines, acc.rows.len()), (0, 0));
        assert!(store.last_push().is_none());
    }

    #[test]
    fn an_index_set_that_does_not_start_at_zero_is_published_once_per_cycle() {
        let published = Feed::new().rows(&[4, 5, 4, 5, 4, 5]);
        let both = Some(vec![4, 5]);
        // The first cycle ends when the second begins, later ones at once.
        assert_eq!(
            published,
            [None, None, both.clone(), both.clone(), None, both]
        );
    }

    #[test]
    fn a_single_device_is_published_on_every_line_after_the_first() {
        for index in [0, 7] {
            let one = Some(vec![index]);
            assert_eq!(
                Feed::new().rows(&[index; 4]),
                [None, one.clone(), one.clone(), one]
            );
        }
    }

    #[test]
    fn a_changed_device_set_is_followed() {
        let mut feed = Feed::new();
        feed.rows(&[0, 1, 0, 1]);
        // Two devices are added: complete from the first cycle that has them.
        assert_eq!(feed.rows(&[0, 1, 2, 3]).pop(), Some(Some(vec![0, 1, 2, 3])));
        let all = Some(vec![0, 1, 2, 3]);
        assert_eq!(feed.rows(&[0, 1, 2, 3]), [None, None, None, all]);
        // Down to one: the first short cycle ends with the next one.
        let one = Some(vec![0]);
        assert_eq!(feed.rows(&[0, 0, 0]), [None, one.clone(), one]);
    }

    #[test]
    fn error_text_between_rows_does_not_split_a_snapshot() {
        let mut feed = Feed::new();
        feed.rows(&[0, 1, 0]);
        assert_eq!(feed.text("warning: busy\n"), None);
        assert_eq!(feed.text(&row(1)), Some(vec![0, 1]));
    }

    #[test]
    fn a_snapshot_with_too_many_rows_is_discarded_whole() {
        let mut feed = Feed::new();
        let many: Vec<u32> = (0..3 * MAX_SNAPSHOT_LINES as u32).collect();
        assert!(feed.rows(&many).iter().all(Option::is_none));
        assert_eq!(feed.acc.rows.len(), 0);
        // Its tail is not published, and the next snapshot is read normally.
        assert_eq!(
            feed.rows(&[0, 1, 0, 1]),
            [None, None, Some(vec![0, 1]), Some(vec![0, 1])]
        );
    }

    #[test]
    fn a_line_without_an_end_ends_the_stream() {
        let (mut acc, store, given_up) = parts();
        let mut reader = Cursor::new(vec![b'1'; 1024 * 1024]);
        assert!(!pump_hlsmi_line(&mut reader, &mut acc, &store, &given_up));
        assert_eq!(reader.position(), MAX_LINE_BYTES);

        // As does the row a killed child did not finish, and EOF.
        for rest in ["0, UUID-0, HL-3", ""] {
            assert!(!pump_hlsmi_line(
                &mut Cursor::new(rest),
                &mut acc,
                &store,
                &given_up
            ));
        }
        assert_eq!(acc.lines, 0);
    }

    #[test]
    fn a_line_that_arrives_after_the_child_was_given_up_is_not_stored() {
        /// The child is given up while the reader waits for the next line.
        struct GivenUpDuringRead<'a>(Cursor<String>, &'a AtomicBool);
        impl Read for GivenUpDuringRead<'_> {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                self.1.store(true, Ordering::Release);
                self.0.read(out)
            }
        }

        let (mut acc, store, given_up) = parts();
        for index in [0, 0] {
            let mut reader = Cursor::new(row(index));
            assert!(pump_hlsmi_line(&mut reader, &mut acc, &store, &given_up));
        }
        store.clear();
        let reader = GivenUpDuringRead(Cursor::new(row(0)), &given_up);
        let mut reader = std::io::BufReader::new(reader);
        assert!(!pump_hlsmi_line(&mut reader, &mut acc, &store, &given_up));
        assert!(store.last_push().is_none());
    }

    #[test]
    fn a_pause_is_due_after_a_snapshot_and_after_many_other_lines() {
        let mut feed = Feed::new();
        feed.text(&row(0));
        assert!(!feed.acc.take_pause());
        feed.text(&row(0));
        assert!(feed.acc.take_pause());
        assert!(!feed.acc.take_pause());

        for _ in 0..MAX_SNAPSHOT_LINES - 1 {
            feed.text("not ready\n");
        }
        assert!(!feed.acc.take_pause());
        feed.text("not ready\n");
        assert!(feed.acc.take_pause());
    }

    #[test]
    fn invalid_utf8_does_not_end_the_stream() {
        let (mut acc, store, given_up) = parts();
        let mut reader = Cursor::new(b"\xff\xfe\n".to_vec());
        assert!(pump_hlsmi_line(&mut reader, &mut acc, &store, &given_up));
    }
}

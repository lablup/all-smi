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

//! Replay pipeline for `all-smi view --replay`.
//!
//! Streams NDJSON frames from disk (plain, `.zst`, or `.gz`) and exposes
//! a cursor the UI event handler can step, rewind, and seek. The reader
//! keeps at most `FRAME_CACHE_MAX` decoded frames and about
//! `FRAME_CACHE_MAX_BYTES` of them resident at a time so a 1M-frame
//! recording does not load the whole file.
//!
//! The decoded frame type is [`Snapshot`] (the same struct the `record`
//! and `snapshot` subcommands produce), so `ReplayStrategy` can feed the
//! very same `RenderSnapshot` the live collectors do — no renderer
//! branching.
//!
//! # Frame kinds
//!
//! Each NDJSON line is one of:
//!
//! * **Header** — `{"schema":1,"header":true,...}` — single line, first.
//!   Metadata only; not a data frame.
//! * **Index** — `{"schema":1,"index":true,"seq":N,"byte_offset":N}` —
//!   sparse checkpoints every 1000 data frames. Optional; when absent we
//!   fall back to linear scan with a bounded cache.
//! * **Data** — anything else with `schema:1` — a full `Snapshot` frame.
//!
//! Schema mismatches (`schema != 1`) raise [`ReplayError::UnsupportedSchema`]
//! exactly once per file; partial/corrupted tail lines are logged and
//! skipped so an operator who killed `record` mid-frame still gets the
//! usable portion of the stream. The same holds for a `.zst` or `.gz` file
//! that ends without its trailer.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use flate2::read::GzDecoder;
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use zstd::stream::read::Decoder as ZstdDecoder;

use crate::parsing::sanitize::{MAX_TEXT_BYTES, sanitize_text_in_place};
use crate::snapshot::{IngestLimits, Snapshot};

/// Max number of data frames retained in the back-scroll cache. The forward
/// iterator is O(1); `prev()` on an uncached frame re-reads from disk.
pub const FRAME_CACHE_MAX: usize = 1024;

/// Memory the back-scroll cache may hold. Together with [`FRAME_CACHE_MAX`]
/// this bounds the footprint of replay for files of any size: the frame count
/// alone does not, because one frame may come from a line of
/// [`MAX_LINE_BYTES`].
///
/// The cache keeps [`FRAME_CACHE_MIN`] frames even when they exceed this.
pub const FRAME_CACHE_MAX_BYTES: usize = 256 * 1024 * 1024;

/// Frames the byte budget never evicts. The driver looks at the next frame
/// and steps back to the current one, which has to be there still.
const FRAME_CACHE_MIN: usize = 2;

/// Upper bound on a single NDJSON line's uncompressed length. A hostile
/// `.zst` file can decompress to a multi-GiB "line" with no newline; cap
/// the input side so a 1 KiB fixture cannot OOM the replayer. Even a
/// 1000-host chassis snapshot stays well under 3 MB, so 16 MiB gives
/// comfortable headroom for realistic data while shutting down the
/// decompression-bomb vector.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Zstd frame-window ceiling used by the decoder. 2^27 bytes = 128 MiB.
/// Streams declaring a larger window demand unreasonable decoder memory
/// and are almost certainly malicious; the decoder rejects them up-front
/// instead of attempting to honour the declared size.
const ZSTD_WINDOW_LOG_MAX: u32 = 27;

/// Maximum number of hosts we accept from a replay header before
/// truncating. A legitimate header lists at most one entry per physical
/// machine in the fleet being monitored; a hostile header might list
/// hundreds of thousands to overwhelm the TUI's tab row. Truncate + warn
/// on overflow; downstream consumers (e.g. `runner.rs`) apply their own
/// belt-and-suspenders cap.
pub const MAX_HEADER_HOSTS: usize = 1024;

/// Per-tick ceiling on the number of rejected (malformed / empty) lines
/// `read_next_data_frame` scans before it yields control back to the
/// caller. A hostile file with millions of malformed lines would
/// otherwise starve the tokio runtime for seconds while the driver tick
/// spins synchronously looking for the next data frame.
pub const SCAN_BUDGET_PER_TICK: usize = 1024;

/// Errors surfaced by the replay pipeline.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("replay: cannot open {path:?}: {source}")]
    Open {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("replay: read error: {0}")]
    Io(#[from] io::Error),
    #[error("replay: unsupported schema version {found}, this all-smi supports schema 1")]
    UnsupportedSchema { found: u32 },
    #[error("replay: no usable frames in {0:?}")]
    Empty(PathBuf),
    #[error("replay: invalid timecode {0:?} — use HH:MM:SS, MM:SS, or seconds")]
    InvalidTimecode(String),
    #[error("replay: frame sequence overflow at line {line}")]
    SeqOverflow { line: u64 },
}

/// Header frame metadata (first line of a well-formed recording).
#[derive(Clone, Debug, Deserialize)]
pub struct ReplayHeader {
    #[serde(default)]
    pub interval_ms: Option<u64>,
    #[serde(default)]
    pub hosts: Vec<String>,
}

/// Raw JSON frame — discriminates between header, index, and data. We
/// parse once cheaply into this and only materialize a full `Snapshot`
/// for data frames.
#[derive(Deserialize)]
struct RawFrame {
    schema: u32,
    #[serde(default)]
    header: bool,
    #[serde(default)]
    index: bool,
    #[serde(default)]
    interval_ms: Option<u64>,
    #[serde(default)]
    hosts: Vec<String>,
}

/// A decoded data frame plus its position in the file (line number).
#[derive(Clone)]
pub struct ReplayFrame {
    pub seq: u64,
    pub snapshot: Snapshot,
    pub timestamp: Timestamp,
    /// What the frame counts against [`FRAME_CACHE_MAX_BYTES`]: the length of
    /// the line it was decoded from or the memory it holds decoded, whichever
    /// is larger. A short line can decode to many times its length.
    charged_bytes: usize,
}

/// Streaming replay cursor.
///
/// Internal model:
///
/// * A single-pass reader walks the file line-by-line from the beginning,
///   discarding header/index lines and materialising data frames into a
///   ring-buffered `cache`.
/// * `cursor` is an index into `cache` for the "currently displayed"
///   frame. When the cursor sits at the last cached frame and the caller
///   asks for `next()`, we read one more line from disk, push it onto the
///   cache, and evict the head if the cache is full.
/// * `prev()` moves the cursor backwards within the cache. If the cursor
///   would walk off the front, we *re-open* the file and rescan from the
///   beginning, re-filling the cache up to the requested frame. That is
///   the one path that can hit disk twice — but only for seeks outside
///   the cache window, which are rare in interactive use.
/// * `seek()` moves the cursor without I/O when the target is inside the
///   cache, walks forward from the cache when the target is ahead of it,
///   and otherwise estimates the target frame from the header's
///   `interval_ms` so the re-open can skip ahead from the nearest index
///   frame. Without `interval_ms` it scans from the start.
pub struct Replayer {
    path: PathBuf,
    header: Option<ReplayHeader>,
    reader: BufReader<Box<dyn Read + Send>>,
    /// Set once a reader has found that the compressed stream has no trailer.
    cut_off: Arc<AtomicBool>,
    /// Ring buffer of the most-recently-read data frames. `VecDeque` gives
    /// us O(1) `pop_front` for eviction instead of the O(N) `Vec::remove(0)`
    /// it replaced — which mattered because the eviction fires on *every*
    /// `next()` once the cache is saturated.
    cache: VecDeque<ReplayFrame>,
    /// Sum of `charged_bytes` over `cache`.
    cache_bytes: usize,
    /// The byte budget of `cache`, [`FRAME_CACHE_MAX_BYTES`].
    max_cache_bytes: usize,
    /// Index (within `cache`) of the frame currently being displayed.
    /// `None` until the first frame has been materialised.
    cursor: Option<usize>,
    /// Timestamp of data frame 0, stored when the stream is primed.
    /// Elapsed time and seek targets are measured from it. It cannot be
    /// read back from the cache: frame 0 is evicted once the cache is full,
    /// and is never cached after a re-open that skipped ahead from an index
    /// frame.
    first_ts: Option<Timestamp>,
    /// Sequence number of the next fresh data frame to materialise from
    /// disk (i.e., the next one the reader has not yet seen).
    next_disk_seq: u64,
    /// Tracks whether we've reached EOF so we can stop calling read_line.
    eof: bool,
    /// Sparse index frames seen so far (`seq -> line_number`). Line-number
    /// based because `byte_offset` has no meaning inside a compressed
    /// stream — we recover positioning by re-opening and counting lines
    /// instead of by seeking bytes. Fast enough for the usual 1000-frame
    /// spacing.
    index_points: Vec<IndexPoint>,
    /// Stream line counter for the forward reader. Used so the sparse
    /// index can hand out lines-from-start to the seeker.
    line_number: u64,
}

#[derive(Clone, Copy, Debug)]
struct IndexPoint {
    seq: u64,
    /// Line number at which the index frame *itself* sits. The following
    /// data frame is at `line + 1`.
    line: u64,
    /// Timestamp of data frame `seq`, when it was the frame read just
    /// before the index frame (always, for files the recorder wrote). A
    /// seek uses it to pick the checkpoint right before its target
    /// without decoding anything.
    timestamp: Option<Timestamp>,
}

impl Replayer {
    /// Open `path`, detect compression from the extension, parse the
    /// header (if any), and return a fresh cursor positioned before the
    /// first data frame. Call `next()` once to materialise frame 0.
    ///
    /// Fails with [`ReplayError::Empty`] when the file has neither a header
    /// nor a data frame, such as one whose recorder was killed before its
    /// first flush.
    pub fn open(path: &Path) -> Result<Self, ReplayError> {
        let cut_off = Arc::new(AtomicBool::new(false));
        let reader = open_reader(path, &cut_off).map_err(|e| ReplayError::Open {
            path: path.to_path_buf(),
            source: e,
        })?;
        let mut this = Self {
            path: path.to_path_buf(),
            header: None,
            reader,
            cut_off,
            cache: VecDeque::new(),
            cache_bytes: 0,
            max_cache_bytes: FRAME_CACHE_MAX_BYTES,
            cursor: None,
            first_ts: None,
            next_disk_seq: 0,
            eof: false,
            index_points: Vec::new(),
            line_number: 0,
        };
        // Peek first line for a possible header. We do this lazily: if the
        // first line is a data frame we push it into the cache instead.
        this.prime()?;
        if this.header.is_none() && this.current().is_none() {
            return Err(ReplayError::Empty(path.to_path_buf()));
        }
        Ok(this)
    }

    fn prime(&mut self) -> Result<(), ReplayError> {
        // Read lines until we either see a data frame (push to cache,
        // stop) or hit EOF (leave cache empty). Schema mismatch is
        // surfaced immediately. Header and index frames are absorbed
        // into the metadata state and never counted as data.
        loop {
            let line = match self.read_line()? {
                Some(s) => s,
                None => return Ok(()),
            };
            match self.classify_line(&line)? {
                ClassifiedLine::Header(h) => {
                    self.header = Some(h);
                }
                ClassifiedLine::Index(seq) => {
                    self.record_index_point(seq);
                }
                ClassifiedLine::Data(snap) => {
                    self.first_ts = Some(self.push_frame(snap, line.len())?);
                    self.cursor = Some(0);
                    return Ok(());
                }
                ClassifiedLine::Ignore => {}
            }
        }
    }

    /// Append the next data frame, decoded from a line of `line_len` bytes, to
    /// the cache and evict from the front until both limits hold. Returns the
    /// frame's timestamp.
    ///
    /// The cursor keeps pointing at the same frame unless that one is evicted.
    fn push_frame(
        &mut self,
        snapshot: Snapshot,
        line_len: usize,
    ) -> Result<Timestamp, ReplayError> {
        let seq = self.next_disk_seq;
        self.next_disk_seq = seq.checked_add(1).ok_or(ReplayError::SeqOverflow {
            line: self.line_number,
        })?;
        let timestamp = parse_ts(&snapshot.timestamp);
        let charged_bytes = line_len.max(snapshot.heap_bytes());
        self.cache_bytes += charged_bytes;
        self.cache.push_back(ReplayFrame {
            seq,
            snapshot,
            timestamp,
            charged_bytes,
        });
        while self.cache.len() > FRAME_CACHE_MAX
            || (self.cache_bytes > self.max_cache_bytes && self.cache.len() > FRAME_CACHE_MIN)
        {
            let Some(evicted) = self.cache.pop_front() else {
                break;
            };
            self.cache_bytes -= evicted.charged_bytes;
            self.cursor = self.cursor.map(|c| c.saturating_sub(1));
        }
        Ok(timestamp)
    }

    /// Read one line from the underlying reader, advancing the line
    /// counter. Returns `Ok(None)` on EOF. Enforces [`MAX_LINE_BYTES`]
    /// so a hostile decompressing stream cannot synthesize a line
    /// larger than memory; an oversized line is logged and reported as
    /// an empty `Ok(Some(""))` so the classifier treats it as "ignore"
    /// and the rest of the file remains playable.
    fn read_line(&mut self) -> io::Result<Option<String>> {
        if self.eof {
            return Ok(None);
        }
        let mut buf = Vec::new();
        let mut oversized = false;
        // Read bytes until newline or cap. We can't use
        // `BufRead::read_line` directly because it has no upper bound;
        // instead we feed `read_until` the cap as a byte budget.
        loop {
            let remaining = MAX_LINE_BYTES.saturating_sub(buf.len());
            if remaining == 0 {
                // Cap reached without seeing a newline. Drain the rest
                // of the line so the next call is positioned on the
                // following line, then report this one as unusable.
                oversized = true;
                let mut discard = Vec::new();
                loop {
                    discard.clear();
                    let n = self.reader.read_until(b'\n', &mut discard)?;
                    if n == 0 || discard.ends_with(b"\n") {
                        break;
                    }
                }
                break;
            }
            // Read up to the remaining budget into a scratch buffer, then
            // append. `BufRead::read_until` has no length cap, so we
            // bound it by limiting the source with `take`.
            let chunk = {
                let mut scratch = Vec::new();
                let n = (&mut self.reader)
                    .take(remaining as u64)
                    .read_until(b'\n', &mut scratch)?;
                if n == 0 {
                    break;
                }
                scratch
            };
            let ends_with_newline = chunk.ends_with(b"\n");
            buf.extend_from_slice(&chunk);
            if ends_with_newline {
                break;
            }
            // No newline yet and we haven't hit EOF on the source —
            // loop to read more, bounded by the remaining budget.
            if buf.len() >= MAX_LINE_BYTES {
                // Belt-and-suspenders: the next iteration will drain.
                continue;
            }
            // If `take` returned fewer bytes than requested without a
            // newline, that implies EOF on the underlying source.
            // Break so we don't spin.
            if chunk.is_empty() {
                break;
            }
        }
        if buf.is_empty() && !oversized {
            self.eof = true;
            return Ok(None);
        }
        self.line_number += 1;
        if oversized {
            tracing::warn!(
                path = %self.path.display(),
                line = self.line_number,
                cap = MAX_LINE_BYTES,
                "replay: oversized NDJSON line, skipping"
            );
            // Return an empty string so `classify_line` hits the
            // empty-line branch (→ Ignore).
            return Ok(Some(String::new()));
        }
        // Drop trailing newline.
        if buf.ends_with(b"\n") {
            buf.pop();
            if buf.ends_with(b"\r") {
                buf.pop();
            }
        }
        // Convert to string lossily: any non-UTF-8 bytes become U+FFFD,
        // which the JSON parser will then reject. The previous
        // `read_line` implementation silently dropped non-UTF-8 reads;
        // this one logs them the same way malformed JSON is logged.
        let s = match String::from_utf8(buf) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    path = %self.path.display(),
                    line = self.line_number,
                    error = %e,
                    "replay: non-UTF-8 NDJSON line, skipping"
                );
                String::new()
            }
        };
        Ok(Some(s))
    }

    fn classify_line(&self, line: &str) -> Result<ClassifiedLine, ReplayError> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(ClassifiedLine::Ignore);
        }
        // Cheap probe first — parse into `RawFrame` to reject unsupported
        // schema before paying the full `Snapshot` deserialisation.
        let raw: RawFrame = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                // Corrupted / truncated tail line — log and skip so the
                // rest of the file remains usable. We deliberately do
                // not surface this as a hard error because operators
                // commonly pkill `record` mid-write and expect the
                // already-flushed frames to be playable.
                tracing::warn!(
                    path = %self.path.display(),
                    line = self.line_number,
                    error = %e,
                    "replay: ignoring malformed NDJSON line"
                );
                return Ok(ClassifiedLine::Ignore);
            }
        };

        if raw.schema != 1 {
            return Err(ReplayError::UnsupportedSchema { found: raw.schema });
        }

        if raw.header {
            // Cap the hosts list at ingest time. A hostile header might
            // list hundreds of thousands of entries to flood the TUI's
            // tab row and the downstream caller's allocation budget.
            let mut hosts = raw.hosts;
            if hosts.len() > MAX_HEADER_HOSTS {
                tracing::warn!(
                    path = %self.path.display(),
                    requested = hosts.len(),
                    cap = MAX_HEADER_HOSTS,
                    "replay: header hosts list exceeds cap, truncating"
                );
                hosts.truncate(MAX_HEADER_HOSTS);
            }
            // The hosts become tab labels.
            for host in &mut hosts {
                sanitize_text_in_place(host, MAX_TEXT_BYTES);
            }
            return Ok(ClassifiedLine::Header(ReplayHeader {
                interval_ms: raw.interval_ms,
                hosts,
            }));
        }
        if raw.index {
            #[derive(Deserialize)]
            struct IndexFrame {
                seq: u64,
            }
            let idx: IndexFrame = match serde_json::from_str::<IndexFrame>(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    // Malformed index is not fatal; treat as "ignore"
                    // so the rest of the stream is still playable.
                    tracing::warn!(
                        path = %self.path.display(),
                        line = self.line_number,
                        error = %e,
                        "replay: ignoring malformed index frame"
                    );
                    return Ok(ClassifiedLine::Ignore);
                }
            };
            // Reject implausible index sequence numbers. A hostile
            // `seq = u64::MAX` would cause `next_disk_seq = seq + 1`
            // to overflow (panic in debug, silent wrap in release).
            // `seq == 0` is also invalid because the first data frame
            // is seq=0 and an index frame is always written *after*
            // its matching data frame.
            if idx.seq == 0 || idx.seq >= u64::MAX / 2 {
                tracing::warn!(
                    path = %self.path.display(),
                    line = self.line_number,
                    seq = idx.seq,
                    "replay: ignoring index frame with implausible seq"
                );
                return Ok(ClassifiedLine::Ignore);
            }
            return Ok(ClassifiedLine::Index(idx.seq));
        }

        // Data frame: full `Snapshot` parse.
        #[cfg(test)]
        DECODED_FRAMES.with(|count| count.set(count.get() + 1));
        let mut snap: Snapshot = match serde_json::from_str(trimmed) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    path = %self.path.display(),
                    line = self.line_number,
                    error = %e,
                    "replay: ignoring malformed data frame"
                );
                return Ok(ClassifiedLine::Ignore);
            }
        };
        // Clean the frame before it is cached, so the cost is paid once per
        // decode and every consumer of the cache gets safe strings.
        let recorded_rows = snap.device_count();
        snap.sanitize_untrusted(&IngestLimits::RECORDING);
        let kept_rows = snap.device_count();
        if kept_rows < recorded_rows {
            tracing::warn!(
                path = %self.path.display(),
                line = self.line_number,
                recorded_rows,
                kept_rows,
                "replay: data frame exceeds the row caps, truncating"
            );
        }
        Ok(ClassifiedLine::Data(snap))
    }

    /// Metadata from the recording's header frame, if present.
    pub fn header(&self) -> Option<&ReplayHeader> {
        self.header.as_ref()
    }

    /// The currently-displayed frame, or `None` if no data frames have
    /// been materialised yet (empty file).
    pub fn current(&self) -> Option<&ReplayFrame> {
        self.cursor.and_then(|c| self.cache.get(c))
    }

    /// Timestamp of the recording's first data frame, or `None` for a
    /// file with no data frames.
    pub fn first_timestamp(&self) -> Option<Timestamp> {
        self.first_ts
    }

    /// Advance to the next frame. Returns the new current frame, or
    /// `None` when there is no next frame to move to, in which case the
    /// cursor stays where it is.
    ///
    /// `None` means end of file when [`Self::at_eof`] is true. Otherwise
    /// the per-call scan budget ran out on malformed lines and the caller
    /// should simply call again.
    ///
    /// When the cursor is not at the end of the cache we advance without
    /// touching disk. When it is, we read one more line (skipping
    /// metadata) and extend the cache, evicting from the head to stay within
    /// `FRAME_CACHE_MAX` and `FRAME_CACHE_MAX_BYTES`.
    pub(crate) fn next(&mut self) -> Result<Option<&ReplayFrame>, ReplayError> {
        match self.cursor {
            Some(c) if c + 1 < self.cache.len() => {
                self.cursor = Some(c + 1);
            }
            _ => {
                // Need a fresh frame from disk.
                if !self.read_next_data_frame()? {
                    return Ok(None);
                }
                // After a successful read, cursor lands on the new frame
                // at the end of the cache.
                self.cursor = Some(self.cache.len() - 1);
            }
        }
        Ok(self.current())
    }

    /// Retreat to the previous frame. Returns the new current frame, or
    /// `None` if we are already at frame 0.
    pub fn prev(&mut self) -> Result<Option<&ReplayFrame>, ReplayError> {
        match self.cursor {
            Some(c) if c > 0 => {
                self.cursor = Some(c - 1);
                Ok(self.current())
            }
            Some(_) | None => {
                let Some(current_seq) = self.current().map(|f| f.seq) else {
                    return Ok(None);
                };
                if current_seq == 0 {
                    return Ok(self.current());
                }
                // Cursor is at front of cache but the target frame is
                // off the cached window. Rewind the stream and re-fill.
                self.rewind_and_seek_to(current_seq - 1)?;
                Ok(self.current())
            }
        }
    }

    /// Seek to the first frame whose timestamp is at or after
    /// `start + offset_from_start` (the last frame when the offset is past
    /// the end). Returns the frame landed on, or `None` if the file is
    /// empty.
    ///
    /// Cost, cheapest first:
    ///
    /// * target inside the cached window: the cursor moves, no I/O;
    /// * target ahead of the cache: frames are read forward from where the
    ///   reader already is, unless a known index frame lets a re-open skip
    ///   more of them;
    /// * otherwise the file is re-opened. When an index frame already read
    ///   is at or after the target, the re-open skips to the last index
    ///   frame before the target and decodes at most one index spacing of
    ///   frames. Past every known index frame, the target frame number is
    ///   estimated from the header's `interval_ms` as `offset / interval`.
    ///   The landing is then corrected by walking to the right timestamp,
    ///   so a recording whose real cadence differs from the header (slow
    ///   remote cycles, a suspended host) still lands correctly, and a
    ///   correction that has to go back past the cache re-opens once at
    ///   the index frame before the target instead of once per index
    ///   spacing. Without `interval_ms` or index frames the scan starts at
    ///   frame 0.
    pub fn seek(
        &mut self,
        offset_from_start: Duration,
    ) -> Result<Option<&ReplayFrame>, ReplayError> {
        let first_ts = self.first_frame_timestamp()?;
        let target = SignedDuration::try_from(offset_from_start)
            .ok()
            .and_then(|offset| first_ts.checked_add(offset).ok())
            .unwrap_or(Timestamp::MAX);

        if !self.seek_within_cache(target) {
            self.reposition_for(target, offset_from_start)?;
            self.walk_to(target)?;
        }
        Ok(self.current())
    }

    /// Move the cursor to the first cached frame at or after `target`,
    /// when the cache is known to contain it. No I/O.
    fn seek_within_cache(&mut self, target: Timestamp) -> bool {
        let (Some(front), Some(back)) = (self.cache.front(), self.cache.back()) else {
            return false;
        };
        if back.timestamp < target {
            // Past everything cached. That is only an answer when nothing
            // is left on disk either: the last frame.
            if self.eof {
                self.cursor = Some(self.cache.len() - 1);
                return true;
            }
            return false;
        }
        // Some cached frame qualifies. It is the first such frame of the
        // recording only if no earlier, uncached frame qualifies too.
        if front.seq != 0 && front.timestamp >= target {
            return false;
        }
        self.cursor = self.cache.iter().position(|f| f.timestamp >= target);
        self.cursor.is_some()
    }

    /// Put the cursor near `target` when it is outside the cache, so
    /// [`Self::walk_to`] has a short way to go.
    fn reposition_for(
        &mut self,
        target: Timestamp,
        offset_from_start: Duration,
    ) -> Result<(), ReplayError> {
        let floor = self.index_floor(target);
        let bounded = self
            .index_points
            .iter()
            .any(|p| p.timestamp.is_some_and(|ts| ts >= target));
        let land = if bounded {
            // The target lies between two known checkpoints: start right
            // after the last one that is still earlier than the target.
            floor.map_or(0, |seq| seq.saturating_add(1))
        } else {
            // Past every known checkpoint. Frame number to land on, one
            // before the estimate so the usual correction is a single
            // step forward, and never before the floor.
            let estimate = self
                .header
                .as_ref()
                .and_then(|h| h.interval_ms)
                .filter(|interval_ms| *interval_ms > 0)
                .map(|interval_ms| {
                    let offset_ms =
                        u64::try_from(offset_from_start.as_millis()).unwrap_or(u64::MAX);
                    (offset_ms / interval_ms).saturating_sub(1)
                });
            let after_floor = floor.map(|seq| seq.saturating_add(1));
            match (estimate, after_floor) {
                (Some(estimate), Some(after_floor)) => estimate.max(after_floor),
                (estimate, after_floor) => estimate.or(after_floor).unwrap_or(0),
            }
        };

        if let Some(back) = self.cache.back()
            && back.timestamp < target
        {
            // Ahead of the cache: the reader is already positioned right
            // after `back`. Re-opening only pays when an index frame
            // beyond `back` gets us closer than reading on would
            // (`rewind_and_seek_to` only uses a checkpoint before `land`).
            let back_seq = back.seq;
            let index_helps = self
                .index_points
                .iter()
                .any(|p| p.seq > back_seq && p.seq < land);
            if !index_helps {
                self.cursor = Some(self.cache.len() - 1);
                return Ok(());
            }
        }
        self.rewind_and_seek_to(land)
    }

    /// The last known checkpoint whose data frame is earlier than `target`.
    /// The first frame at or after `target` comes after it.
    fn index_floor(&self, target: Timestamp) -> Option<u64> {
        self.index_points
            .iter()
            .rev()
            .find(|p| p.timestamp.is_some_and(|ts| ts < target))
            .map(|p| p.seq)
    }

    /// Step the cursor forward to the first frame at or after `target`.
    /// Returns whether it moved, which tells the caller the frame before
    /// the landing is earlier than the target.
    fn walk_forward(&mut self, target: Timestamp) -> Result<bool, ReplayError> {
        let mut stepped_forward = false;
        loop {
            match self.current() {
                None => return Ok(stepped_forward),
                Some(cur) if cur.timestamp >= target => return Ok(stepped_forward),
                Some(_) => {}
            }
            if self.next()?.is_none() {
                if self.eof {
                    // Target is past the end: stay on the last frame.
                    return Ok(stepped_forward);
                }
                // Scan budget ran out on malformed lines; keep reading.
                continue;
            }
            stepped_forward = true;
        }
    }

    /// Step the cursor to the first frame at or after `target`, forward or
    /// backward from wherever it is.
    fn walk_to(&mut self, target: Timestamp) -> Result<(), ReplayError> {
        if self.walk_forward(target)? {
            // The frame before this one was earlier than the target.
            return Ok(());
        }
        // Landed at or past the target without stepping, so earlier frames
        // may qualify as well. Walk back through the cache to the first one
        // that does.
        loop {
            let (Some(cursor), Some(seq)) = (self.cursor, self.current().map(|f| f.seq)) else {
                return Ok(());
            };
            if seq == 0 {
                return Ok(());
            }
            if cursor == 0 {
                // Going further back means leaving the cache. Stepping with
                // `prev()` would re-open the file once per index spacing,
                // each time skipping every line up to the checkpoint, which
                // made a seek that overshot by many frames re-read the
                // recording over and over. Every checkpoint up to here has
                // been read, so one re-open at the last checkpoint before
                // the target, followed by a forward walk, lands directly.
                match self.index_floor(target) {
                    Some(floor) => self.rewind_and_seek_to(floor.saturating_add(1))?,
                    None => self.rewind_and_seek_to(0)?,
                }
                self.walk_forward(target)?;
                return Ok(());
            }
            self.cursor = Some(cursor - 1);
            if self.current().is_some_and(|cur| cur.timestamp < target) {
                self.cursor = Some(cursor);
                return Ok(());
            }
        }
    }

    /// Total frame count discovered so far. Exact only after the stream
    /// has been fully consumed; until then it's a lower bound.
    pub fn frames_seen(&self) -> u64 {
        self.next_disk_seq
    }

    /// Number of sparse-index checkpoints observed so far. Useful for
    /// tests that want to assert the fast-path seek code actually got
    /// exercised. Public for cross-module tests.
    #[cfg(test)]
    pub fn index_points_seen(&self) -> usize {
        self.index_points.len()
    }

    /// Whether the underlying reader has hit EOF. When true, frames_seen()
    /// is the total count.
    pub fn at_eof(&self) -> bool {
        self.eof
    }

    /// Whether the recording was found to stop without the end of its
    /// compressed stream, because the recorder was killed or the file was not
    /// copied completely. Known once the end has been read.
    pub fn is_cut_off(&self) -> bool {
        self.cut_off.load(Ordering::Relaxed)
    }

    /// Duration from frame 0 to the currently-displayed frame.
    pub fn elapsed(&self) -> Option<Duration> {
        let cur = self.current()?;
        Duration::try_from(cur.timestamp.duration_since(self.first_ts?)).ok()
    }

    fn first_frame_timestamp(&self) -> Result<Timestamp, ReplayError> {
        self.first_ts
            .ok_or_else(|| ReplayError::Empty(self.path.clone()))
    }

    /// Re-open the file and scan forward until we land on `target_seq`.
    fn rewind_and_seek_to(&mut self, target_seq: u64) -> Result<(), ReplayError> {
        let reader = open_reader(&self.path, &self.cut_off).map_err(|e| ReplayError::Open {
            path: self.path.clone(),
            source: e,
        })?;
        self.reader = reader;
        self.cache.clear();
        self.cache_bytes = 0;
        self.cursor = None;
        self.next_disk_seq = 0;
        self.eof = false;
        self.line_number = 0;
        // Preserve index_points — they remain valid across re-opens.

        // Use the nearest index checkpoint to skip ahead without parsing.
        // Skipping past the index frame for `p.seq` leaves the reader at
        // data frame `p.seq + 1`, so a checkpoint is only usable for a
        // target strictly after it. With `<=` a target equal to a
        // checkpoint's seq landed one frame late, and `prev()` from the
        // frame after a checkpoint could not step back onto it.
        let mut nearest_line: u64 = 0;
        let mut nearest_seq: u64 = 0;
        for p in &self.index_points {
            if p.seq < target_seq && p.seq > nearest_seq {
                nearest_seq = p.seq;
                nearest_line = p.line;
            }
        }
        if nearest_line > 0 {
            // Skip `nearest_line` lines without classifying so we don't
            // accidentally re-populate the cache with header/index data.
            // Apply MAX_LINE_BYTES here too: a hostile file could
            // otherwise inflate a "skipped" line to GiB scale and OOM
            // the replayer through the index fast-path.
            for _ in 0..nearest_line {
                let n = skip_one_line_bounded(&mut self.reader)?;
                if n == 0 {
                    self.eof = true;
                    break;
                }
                self.line_number += 1;
            }
            // Index frames are written AFTER their matching data frame
            // (see `record::write_data_frame`): line N is data frame
            // `nearest_seq`, line N+1 is the index frame carrying
            // `seq=nearest_seq`. Skipping past the index leaves the
            // reader at the NEXT data frame, whose absolute sequence is
            // `nearest_seq + 1`. Setting `next_disk_seq` accordingly
            // makes the cached frames' `seq` match the absolute
            // position in the recording, so the REPLAY status-bar
            // "frame N / M" display is correct after an index-frame
            // fast-path seek.
            self.next_disk_seq = nearest_seq.saturating_add(1);
        }

        // Now do a data-frame-aware scan until we reach target_seq.
        loop {
            if !self.read_next_data_frame()? {
                break;
            }
            let landed_seq = self
                .cache
                .back()
                .map(|f| f.seq)
                .unwrap_or(self.next_disk_seq.saturating_sub(1));
            if landed_seq >= target_seq {
                self.cursor = Some(self.cache.len() - 1);
                break;
            }
        }
        if self.cursor.is_none() && !self.cache.is_empty() {
            self.cursor = Some(self.cache.len() - 1);
        }
        Ok(())
    }

    /// Read one more data frame from disk and push it onto the cache.
    /// Returns `Ok(true)` if a new frame was appended, `Ok(false)` on EOF.
    fn read_next_data_frame(&mut self) -> Result<bool, ReplayError> {
        // A hostile file with millions of malformed lines would
        // otherwise let this loop spin synchronously for many seconds,
        // starving the async driver tick. Cap per-call rejections at
        // `SCAN_BUDGET_PER_TICK`; when the budget is exhausted, return
        // `Ok(false)` so the caller treats it as "no new frame this
        // tick" and re-enters the loop on the next driver tick (which
        // preserves pause/seek state).
        let mut rejects_this_call: usize = 0;
        loop {
            let line = match self.read_line()? {
                Some(s) => s,
                None => return Ok(false),
            };
            match self.classify_line(&line)? {
                ClassifiedLine::Header(h) => {
                    // Very rare: header repeated mid-stream; keep the
                    // first one to match the record-side contract.
                    if self.header.is_none() {
                        self.header = Some(h);
                    }
                    rejects_this_call = rejects_this_call.saturating_add(1);
                }
                ClassifiedLine::Index(seq) => {
                    self.record_index_point(seq);
                    rejects_this_call = rejects_this_call.saturating_add(1);
                }
                ClassifiedLine::Data(snap) => {
                    self.push_frame(snap, line.len())?;
                    return Ok(true);
                }
                ClassifiedLine::Ignore => {
                    rejects_this_call = rejects_this_call.saturating_add(1);
                }
            }
            if rejects_this_call >= SCAN_BUDGET_PER_TICK {
                // Budget exhausted: report "no new frame this tick" and
                // let the caller come back around. This preserves the
                // pause/seek state because the reader position and
                // `next_disk_seq` are unchanged for the purposes of
                // subsequent frames (any rejected lines have already
                // been consumed from the stream).
                tracing::debug!(
                    path = %self.path.display(),
                    line = self.line_number,
                    rejects = rejects_this_call,
                    "replay: scan budget exhausted, yielding to driver"
                );
                return Ok(false);
            }
        }
    }

    /// Record a sparse-index checkpoint, applying monotonicity and
    /// line-ordering invariants that the record writer is contractually
    /// supposed to uphold but which a hostile file can violate. We drop
    /// the offending index without failing the whole replay — the
    /// worst case is a slower fallback scan, not a crash.
    fn record_index_point(&mut self, seq: u64) {
        // The record writer emits index frames AFTER their matching data
        // frame (see `record::write_data_frame`). By the time we
        // classify the index, `next_disk_seq` has already been
        // incremented past the matching data frame's seq, so the
        // contract is `seq < next_disk_seq` (and in practice `seq ==
        // next_disk_seq - 1`). A hostile file with `seq >=
        // next_disk_seq` claims to point at a data frame we haven't
        // read yet, which would poison the fast-path seek; drop it.
        if seq >= self.next_disk_seq {
            tracing::warn!(
                path = %self.path.display(),
                line = self.line_number,
                seq,
                next_disk_seq = self.next_disk_seq,
                "replay: ignoring index frame pointing past observed data"
            );
            return;
        }
        // Monotonicity relative to prior index points: `rewind_and_seek_to`
        // does a "nearest ≤ target" scan that assumes monotonically
        // increasing `seq`. A non-monotonic entry breaks the scan.
        if let Some(last) = self.index_points.last()
            && seq <= last.seq
        {
            tracing::warn!(
                path = %self.path.display(),
                line = self.line_number,
                seq,
                prev_seq = last.seq,
                "replay: ignoring non-monotonic index frame"
            );
            return;
        }
        // Line-ordering: index frames always sit on a line we have
        // already counted (the current `line_number` is the line the
        // classifier just handled). A `line == 0` would imply we
        // haven't read any lines yet, which is structurally impossible.
        if self.line_number == 0 {
            tracing::warn!(
                path = %self.path.display(),
                seq,
                "replay: ignoring index frame before any data frames"
            );
            return;
        }
        let timestamp = self
            .cache
            .back()
            .filter(|frame| frame.seq == seq)
            .map(|frame| frame.timestamp);
        self.index_points.push(IndexPoint {
            seq,
            line: self.line_number,
            timestamp,
        });
    }
}

enum ClassifiedLine {
    Header(ReplayHeader),
    Index(u64),
    Data(Snapshot),
    Ignore,
}

/// Parse an RFC 3339 timestamp into a `Timestamp`. Falls back to the Unix
/// epoch if the timestamp is missing or unparseable — the
/// snapshot shape mandates a valid timestamp, so this only matters for
/// robustness against hand-crafted fixtures.
fn parse_ts(ts: &str) -> Timestamp {
    ts.parse().unwrap_or(Timestamp::UNIX_EPOCH)
}

#[cfg(test)]
thread_local! {
    /// Data frames fully decoded on the current thread. Lets tests bound
    /// how much of a recording a seek reads (issue #503).
    pub(crate) static DECODED_FRAMES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Recording files opened on the current thread.
    pub(crate) static FILE_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Pick the right decoder for a file based on its extension. The reader sets
/// `cut_off` if the compressed stream turns out to have no trailer.
fn open_reader(
    path: &Path,
    cut_off: &Arc<AtomicBool>,
) -> io::Result<BufReader<Box<dyn Read + Send>>> {
    #[cfg(test)]
    FILE_OPENS.with(|count| count.set(count.get() + 1));
    let file = File::open(path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    let boxed: Box<dyn Read + Send> = match ext.as_deref() {
        Some("zst") => {
            let mut dec = ZstdDecoder::new(file)?;
            // Cap the declared window size at 2^27 (128 MiB). Hostile
            // streams with a larger `window_log` force the decoder to
            // allocate proportionally; capping at this value rejects the
            // file with a clean error instead of attempting to honour an
            // unreasonable memory request.
            dec.window_log_max(ZSTD_WINDOW_LOG_MAX)?;
            Box::new(CutOffTailAsEof::new(dec, cut_off))
        }
        Some("gz") => Box::new(CutOffTailAsEof::new(GzDecoder::new(file), cut_off)),
        _ => Box::new(file),
    };
    Ok(BufReader::with_capacity(64 * 1024, boxed))
}

/// A decoder whose stream may stop without its trailer.
///
/// A recorder that was killed never writes the end of the zstd frame or gzip
/// member, and the decoder reports that as `UnexpectedEof` after it has
/// returned everything before it. That is the end of such a recording, not a
/// read error. Other errors, such as corrupt data, are passed on.
struct CutOffTailAsEof<R> {
    decoder: R,
    ended: bool,
    cut_off: Arc<AtomicBool>,
}

impl<R> CutOffTailAsEof<R> {
    fn new(decoder: R, cut_off: &Arc<AtomicBool>) -> Self {
        Self {
            decoder,
            ended: false,
            cut_off: Arc::clone(cut_off),
        }
    }
}

impl<R: Read> Read for CutOffTailAsEof<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.ended {
            return Ok(0);
        }
        match self.decoder.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                self.ended = true;
                self.cut_off.store(true, Ordering::Relaxed);
                Ok(0)
            }
            result => result,
        }
    }
}

/// Consume one line from `reader`, bounded by [`MAX_LINE_BYTES`].
/// Returns the number of bytes actually read (0 ⇒ EOF). If the line
/// exceeds the cap we drain the remainder of the line so the reader is
/// positioned on the following line on return.
fn skip_one_line_bounded<R: BufRead>(reader: &mut R) -> io::Result<usize> {
    let mut total: usize = 0;
    loop {
        let remaining = MAX_LINE_BYTES.saturating_sub(total);
        if remaining == 0 {
            // Over the cap: drain until newline or EOF.
            let mut discard = Vec::new();
            loop {
                discard.clear();
                let n = reader.read_until(b'\n', &mut discard)?;
                total = total.saturating_add(n);
                if n == 0 || discard.ends_with(b"\n") {
                    return Ok(total);
                }
            }
        }
        let mut scratch = Vec::new();
        let n = reader
            .by_ref()
            .take(remaining as u64)
            .read_until(b'\n', &mut scratch)?;
        total = total.saturating_add(n);
        if n == 0 {
            return Ok(total);
        }
        if scratch.ends_with(b"\n") {
            return Ok(total);
        }
        // Keep looping — we haven't seen a newline but haven't hit EOF.
    }
}

/// Parse `HH:MM:SS`, `MM:SS`, or bare seconds into a `Duration`.
pub fn parse_timecode(s: &str) -> Result<Duration, ReplayError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(ReplayError::InvalidTimecode(s.to_string()));
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    let seconds: u64 = match parts.len() {
        1 => parts[0]
            .parse::<u64>()
            .map_err(|_| ReplayError::InvalidTimecode(s.to_string()))?,
        2 => {
            let m = parts[0]
                .parse::<u64>()
                .map_err(|_| ReplayError::InvalidTimecode(s.to_string()))?;
            let sec = parts[1]
                .parse::<u64>()
                .map_err(|_| ReplayError::InvalidTimecode(s.to_string()))?;
            m * 60 + sec
        }
        3 => {
            let h = parts[0]
                .parse::<u64>()
                .map_err(|_| ReplayError::InvalidTimecode(s.to_string()))?;
            let m = parts[1]
                .parse::<u64>()
                .map_err(|_| ReplayError::InvalidTimecode(s.to_string()))?;
            let sec = parts[2]
                .parse::<u64>()
                .map_err(|_| ReplayError::InvalidTimecode(s.to_string()))?;
            h * 3600 + m * 60 + sec
        }
        _ => return Err(ReplayError::InvalidTimecode(s.to_string())),
    };
    Ok(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    #[test]
    fn parse_timecode_accepts_various_forms() {
        assert_eq!(parse_timecode("30").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_timecode("1:30").unwrap(), Duration::from_secs(90));
        assert_eq!(
            parse_timecode("01:02:03").unwrap(),
            Duration::from_secs(3723)
        );
    }

    #[test]
    fn parse_timecode_rejects_junk() {
        assert!(parse_timecode("junk").is_err());
        assert!(parse_timecode("1:2:3:4").is_err());
        assert!(parse_timecode("").is_err());
    }

    /// Synthesize a small file with a header, three data frames one
    /// second apart, and no index frames.
    fn write_small_fixture(path: &std::path::Path) {
        let mut f = File::create(path).unwrap();
        writeln!(
            f,
            "{{\"schema\":1,\"header\":true,\"interval_ms\":1000,\"hosts\":[\"a\"]}}"
        )
        .unwrap();
        for i in 0..3 {
            writeln!(
                f,
                "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:{i:02}Z\",\"hostname\":\"a\",\"gpus\":[],\"cpus\":[],\"memory\":[]}}"
            )
            .unwrap();
        }
    }

    #[test]
    fn replayer_opens_and_primes_first_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.ndjson");
        write_small_fixture(&path);

        let r = Replayer::open(&path).unwrap();
        let first = r.current().expect("priming materializes frame 0");
        assert_eq!(first.seq, 0);
        assert_eq!(first.snapshot.hostname, "a");
    }

    #[test]
    fn replayer_rejects_schema_v2_with_exact_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v2.ndjson");
        {
            let mut f = File::create(&path).unwrap();
            writeln!(
                f,
                "{{\"schema\":2,\"timestamp\":\"2026-04-20T00:00:00Z\",\"hostname\":\"a\"}}"
            )
            .unwrap();
        }
        let err = match Replayer::open(&path) {
            Ok(_) => panic!("expected schema v2 to be rejected"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert_eq!(
            msg, "replay: unsupported schema version 2, this all-smi supports schema 1",
            "error message must match issue spec exactly"
        );
    }

    #[test]
    fn replayer_steps_forward_and_backward() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("step.ndjson");
        write_small_fixture(&path);

        let mut r = Replayer::open(&path).unwrap();
        assert_eq!(r.current().unwrap().seq, 0);

        let f1 = r.next().unwrap().expect("frame 1 exists");
        assert_eq!(f1.seq, 1);

        let back = r.prev().unwrap().expect("prev lands on frame 0");
        assert_eq!(back.seq, 0);

        // The fixture has three frames. Past the last one `next()`
        // returns `None`, reports EOF, and leaves the cursor in place.
        assert_eq!(r.next().unwrap().expect("frame 1").seq, 1);
        assert_eq!(r.next().unwrap().expect("frame 2").seq, 2);
        assert!(!r.at_eof());
        assert!(r.next().unwrap().is_none(), "no frame after the last");
        assert!(r.at_eof());
        assert_eq!(r.current().unwrap().seq, 2);
        assert!(r.next().unwrap().is_none());
    }

    #[test]
    fn replayer_seek_lands_on_target_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seek.ndjson");
        write_small_fixture(&path);

        let mut r = Replayer::open(&path).unwrap();
        // Frame cadence = 1s; seek +2s lands on frame 2.
        let landed = r.seek(Duration::from_secs(2)).unwrap().expect("frame 2");
        assert_eq!(landed.seq, 2);
    }

    #[test]
    fn replayer_gzip_decoder_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.ndjson.gz");
        {
            use flate2::Compression;
            use flate2::write::GzEncoder;
            let f = File::create(&path).unwrap();
            let mut enc = GzEncoder::new(f, Compression::default());
            writeln!(
                enc,
                "{{\"schema\":1,\"header\":true,\"interval_ms\":1000,\"hosts\":[\"a\"]}}"
            )
            .unwrap();
            for i in 0..3 {
                writeln!(
                    enc,
                    "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:{i:02}Z\",\"hostname\":\"a\",\"gpus\":[]}}"
                )
                .unwrap();
            }
            enc.finish().unwrap();
        }
        let r = Replayer::open(&path).unwrap();
        assert!(r.current().is_some(), "gzip stream primes frame 0");
    }

    #[test]
    fn replayer_zstd_decoder_works() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.ndjson.zst");
        {
            let f = File::create(&path).unwrap();
            let mut enc = zstd::stream::write::Encoder::new(f, 3).unwrap();
            writeln!(
                enc,
                "{{\"schema\":1,\"header\":true,\"interval_ms\":1000,\"hosts\":[\"a\"]}}"
            )
            .unwrap();
            for i in 0..3 {
                writeln!(
                    enc,
                    "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:{i:02}Z\",\"hostname\":\"a\",\"gpus\":[]}}"
                )
                .unwrap();
            }
            enc.finish().unwrap();
        }
        let r = Replayer::open(&path).unwrap();
        assert!(r.current().is_some(), "zstd stream primes frame 0");
    }

    /// A recorder that was killed leaves a compressed stream without its
    /// trailer. Every frame it flushed plays, then the recording ends.
    /// Unix only: the file is copied while the writer still holds it.
    #[cfg(unix)]
    #[test]
    fn replayer_plays_frames_before_an_unterminated_compressed_tail() {
        use crate::record::writer::{Codec, RotatingWriter};
        for (codec, name) in [(Codec::Zstd, "live.zst"), (Codec::Gzip, "live.gz")] {
            let dir = tempfile::tempdir().unwrap();
            let live = dir.path().join(name);
            let copy = dir.path().join(format!("killed-{name}"));
            let mut w = RotatingWriter::new(&live, codec, 0, 1)
                .unwrap()
                .with_flush_interval(Duration::ZERO);
            for i in 0..5 {
                let line = format!(
                    "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:{i:02}Z\",\"hostname\":\"a\",\"gpus\":[]}}\n"
                );
                w.write_line(line.as_bytes()).unwrap();
            }
            std::fs::copy(&live, &copy).unwrap();
            assert_eq!(playable_frames(&copy), 5, "{codec:?}");

            // Wherever the file stops, what is before that point plays.
            let bytes = std::fs::read(&copy).unwrap();
            let mut last = 0;
            for len in 0..=bytes.len() {
                std::fs::write(&copy, &bytes[..len]).unwrap();
                let frames = playable_frames(&copy);
                assert!(frames >= last, "{codec:?} cut at {len}");
                last = frames;
            }
            assert_eq!(last, 5, "{codec:?}");
        }
    }

    /// Play `path` to its end and count the data frames.
    #[cfg(unix)]
    fn playable_frames(path: &Path) -> usize {
        let mut r = match Replayer::open(path) {
            Err(ReplayError::Empty(_)) => return 0,
            result => result.expect("a cut-off recording opens"),
        };
        let mut frames = usize::from(r.current().is_some());
        while r.next().expect("a cut-off tail is not an error").is_some() {
            frames += 1;
        }
        assert!(r.at_eof());
        assert!(r.is_cut_off());
        frames
    }

    #[test]
    fn replayer_rejects_a_recording_without_header_and_frames() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["empty.ndjson", "empty.ndjson.zst", "empty.ndjson.gz"] {
            let path = dir.path().join(name);
            File::create(&path).unwrap();
            assert!(
                matches!(Replayer::open(&path), Err(ReplayError::Empty(_))),
                "{name}"
            );
        }

        // A header alone is a recording: a remote one may have no frames.
        let path = dir.path().join("header.ndjson");
        std::fs::write(&path, "{\"schema\":1,\"header\":true,\"hosts\":[\"a\"]}\n").unwrap();
        let r = Replayer::open(&path).unwrap();
        assert!(r.header().is_some() && r.current().is_none());
        assert!(!r.is_cut_off());
    }

    #[test]
    fn replayer_still_reports_corrupt_compressed_data() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["bad.ndjson.zst", "bad.ndjson.gz"] {
            let path = dir.path().join(name);
            std::fs::write(&path, [b'x'; 64]).unwrap();
            assert!(
                matches!(Replayer::open(&path), Err(ReplayError::Io(_))),
                "{name}"
            );
        }
    }

    /// Regression guard for the index-frame fast-path off-by-one: when the
    /// replayer uses a sparse index to jump ahead, the next data frame must
    /// be labeled with its true absolute sequence number. Index frames are
    /// written AFTER their matching data frame in the record stream, so
    /// skipping past the index lands on data frame `index.seq + 1`.
    #[test]
    fn replayer_seek_across_index_frame_preserves_absolute_seq() {
        use std::fs::File;
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("indexed.ndjson");
        {
            let mut f = File::create(&path).unwrap();
            // 10 data frames spaced 1s apart, plus an index frame after
            // frame seq=5 (matching the record writer's ordering).
            for i in 0..10u64 {
                writeln!(
                    f,
                    "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:{i:02}Z\",\"hostname\":\"a\",\"gpus\":[]}}"
                )
                .unwrap();
                if i == 5 {
                    writeln!(
                        f,
                        "{{\"schema\":1,\"index\":true,\"seq\":5,\"byte_offset\":0}}"
                    )
                    .unwrap();
                }
            }
        }
        // Open and walk to EOF so `index_points` is populated with the
        // seq=5 checkpoint. `next()` returns `Ok(None)` once there is no
        // further frame.
        let mut r = Replayer::open(&path).unwrap();
        while !r.at_eof() {
            if r.next().unwrap().is_none() {
                break;
            }
        }
        assert!(
            r.index_points_seen() >= 1,
            "priming walk must have observed the seq=5 index frame"
        );
        // Now seek to 7s. The seek implementation rewinds and walks
        // forward; with the index-frame fast path it skips past the
        // seq=5 index frame, so the next data frame read after the
        // checkpoint must be absolute seq=6, and the frame at T0+7s
        // must land on absolute seq=7.
        let landed = r
            .seek(Duration::from_secs(7))
            .unwrap()
            .expect("frame at 7s");
        assert_eq!(
            landed.seq, 7,
            "seek across an index frame must preserve absolute sequence numbering"
        );
    }

    #[test]
    fn replayer_skips_corrupted_tail_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.ndjson");
        {
            let mut f = File::create(&path).unwrap();
            writeln!(
                f,
                "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:00Z\",\"hostname\":\"a\",\"gpus\":[]}}"
            )
            .unwrap();
            writeln!(
                f,
                "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:01Z\",\"hostname\":\"a\",\"gpus\":[]}}"
            )
            .unwrap();
            // Truncated final line — no closing brace. The replayer
            // must skip this and still materialize the first two good
            // frames.
            write!(f, "{{\"schema\":1,\"timestamp\":\"not-finished").unwrap();
        }
        let mut r = Replayer::open(&path).unwrap();
        assert_eq!(r.current().unwrap().seq, 0);
        let next = r.next().unwrap().unwrap();
        assert_eq!(next.seq, 1);
        // Third read must NOT advance the cursor (no more valid frames).
        let eof_check = r.next().unwrap();
        assert!(
            eof_check.is_none() || eof_check.unwrap().seq == 1,
            "a truncated tail line must not materialize as a new frame"
        );
    }

    // ---------------------------------------------------------------------
    // Hostile-input regression tests
    // ---------------------------------------------------------------------

    /// F2: an NDJSON file with a line longer than `MAX_LINE_BYTES` must
    /// not OOM the replayer. The oversized line should be logged and
    /// skipped, with subsequent well-formed frames still materialized.
    #[test]
    fn replayer_skips_oversized_line_without_oom() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversized.ndjson");
        {
            let mut f = File::create(&path).unwrap();
            // First a legitimate data frame so priming succeeds.
            writeln!(
                f,
                "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:00Z\",\"hostname\":\"a\",\"gpus\":[]}}"
            )
            .unwrap();
            // Oversized line: ~20 MiB of 'x' then a newline. No JSON
            // structure — the reader must drain it without allocating
            // the whole thing in one `String`.
            let huge = vec![b'x'; 20 * 1024 * 1024];
            f.write_all(&huge).unwrap();
            f.write_all(b"\n").unwrap();
            // Another legitimate data frame after the oversized one.
            writeln!(
                f,
                "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:01Z\",\"hostname\":\"a\",\"gpus\":[]}}"
            )
            .unwrap();
        }
        let mut r = Replayer::open(&path).unwrap();
        assert_eq!(r.current().unwrap().seq, 0, "priming reads frame 0");
        // The second call must skip the oversized line and land on
        // the third-line data frame (absolute seq 1).
        let next = r.next().unwrap().expect("post-oversized frame");
        assert_eq!(next.seq, 1);
    }

    /// F3: a `.zst` file with `window_log = 28` (256 MiB window) must
    /// be rejected by the decoder after we call `window_log_max(27)`.
    #[test]
    fn replayer_rejects_zstd_window_above_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big-window.ndjson.zst");
        {
            let f = File::create(&path).unwrap();
            // Build an encoder with a 28-bit window (256 MiB) — larger
            // than the decoder cap of 27 (128 MiB). The zstd crate
            // exposes this via the raw parameter API.
            let mut enc = zstd::stream::write::Encoder::new(f, 3).unwrap();
            enc.set_parameter(zstd::zstd_safe::CParameter::WindowLog(28))
                .unwrap();
            writeln!(
                enc,
                "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:00Z\",\"hostname\":\"a\",\"gpus\":[]}}"
            )
            .unwrap();
            enc.finish().unwrap();
        }
        // Opening is OK (the window limit is applied at configure-time
        // on the decoder), but the first read must fail with an I/O
        // error from zstd's "frame requires too much memory" branch.
        let result = Replayer::open(&path);
        match result {
            Err(ReplayError::Open { .. }) | Err(ReplayError::Io(_)) => {
                // Expected — either open() returned an Io mapped error,
                // or priming surfaced the error on the first read.
            }
            Ok(mut r) => {
                // If `open` succeeded, priming will have hit EOF
                // silently with no frames (the decoder emitted nothing
                // usable). Either way, current() must be `None`.
                assert!(
                    r.current().is_none(),
                    "a file with window_log > cap must not materialize frames"
                );
                // Forward reads must also not succeed.
                assert!(r.next().is_err() || r.next().unwrap().is_none());
            }
            Err(other) => panic!("expected Open/Io error, got {other:?}"),
        }
    }

    /// F4: an index frame with `seq = u64::MAX` must be rejected by
    /// the ingest-time check, not propagated into `index_points` where
    /// it could overflow `next_disk_seq` on the fast path.
    #[test]
    fn replayer_rejects_index_frame_with_implausible_seq() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overflow-idx.ndjson");
        {
            let mut f = File::create(&path).unwrap();
            writeln!(
                f,
                "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:00Z\",\"hostname\":\"a\",\"gpus\":[]}}"
            )
            .unwrap();
            // Hostile index: seq at u64::MAX. The ingest cap
            // `seq >= u64::MAX / 2` must fire before this reaches
            // `record_index_point`.
            writeln!(
                f,
                "{{\"schema\":1,\"index\":true,\"seq\":18446744073709551615,\"byte_offset\":0}}"
            )
            .unwrap();
            writeln!(
                f,
                "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:01Z\",\"hostname\":\"a\",\"gpus\":[]}}"
            )
            .unwrap();
        }
        let mut r = Replayer::open(&path).unwrap();
        // Walk through — no panic, no crash.
        while !r.at_eof() {
            if r.next().unwrap().is_none() {
                break;
            }
        }
        assert_eq!(
            r.index_points_seen(),
            0,
            "index frame with implausible seq must be rejected at ingest"
        );
    }

    /// F5: a header with more than `MAX_HEADER_HOSTS` entries must be
    /// truncated at ingest so downstream `tabs` allocation is bounded.
    #[test]
    fn replayer_truncates_oversized_header_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many-hosts.ndjson");
        {
            let mut f = File::create(&path).unwrap();
            // Build a header with 5000 hosts (far above the 1024 cap).
            let hosts: Vec<String> = (0..5000).map(|i| format!("host-{i}")).collect();
            let header = serde_json::json!({
                "schema": 1,
                "header": true,
                "interval_ms": 1000,
                "hosts": hosts,
            });
            writeln!(f, "{header}").unwrap();
            writeln!(
                f,
                "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:00Z\",\"hostname\":\"a\",\"gpus\":[]}}"
            )
            .unwrap();
        }
        let r = Replayer::open(&path).unwrap();
        let header = r.header().expect("header parsed");
        assert!(
            header.hosts.len() <= MAX_HEADER_HOSTS,
            "hosts len must be capped at MAX_HEADER_HOSTS, got {}",
            header.hosts.len()
        );
        assert_eq!(header.hosts.len(), MAX_HEADER_HOSTS);
    }

    /// Header hosts become tab labels, so they are cleaned like frame strings.
    #[test]
    fn replayer_sanitizes_header_hosts_and_frames() {
        use crate::parsing::sanitize::is_terminal_unsafe;
        use crate::snapshot::options::sanitize_tests::{TAINT, tainted_snapshot_json};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tainted.ndjson");
        let header =
            serde_json::json!({"schema": 1, "header": true, "hosts": [format!("node{TAINT}")]});
        std::fs::write(&path, format!("{header}\n{}\n", tainted_snapshot_json())).unwrap();

        let r = Replayer::open(&path).unwrap();
        assert_eq!(r.header().unwrap().hosts, ["node "]);
        let snap = &r.current().unwrap().snapshot;
        let gpu = &snap.gpus.as_ref().unwrap()[0];
        let process = &snap.processes.as_ref().unwrap()[0];
        for s in [&snap.hostname, &gpu.host_id, &gpu.name, &process.command] {
            assert!(!s.chars().any(is_terminal_unsafe), "{s:?}");
        }
    }

    #[test]
    fn replayer_truncates_oversized_process_section() {
        const ROW: &str = r#"{"device_id":0,"device_uuid":"","pid":1,"process_name":"","used_memory":0,"cpu_percent":0,"memory_percent":0,"memory_rss":0,"memory_vms":0,"user":"","state":"","start_time":"","cpu_time":0,"command":"","ppid":0,"threads":0,"uses_gpu":false,"priority":0,"nice_value":0,"gpu_utilization":0}"#;
        let max = crate::snapshot::IngestLimits::RECORDING.process_rows;
        let rows = vec![ROW; max + 1].join(",");
        let line = format!(
            r#"{{"schema":1,"timestamp":"2026-04-20T00:00:00Z","hostname":"a","processes":[{rows}]}}"#
        );
        assert!(line.len() < MAX_LINE_BYTES, "the line cap must not apply");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("many-processes.ndjson");
        std::fs::write(&path, line).unwrap();

        let r = Replayer::open(&path).unwrap();
        let kept = r.current().unwrap().snapshot.processes.as_ref().unwrap();
        assert_eq!(kept.len(), max);
    }

    /// F4 cont'd: a data-frame count approaching `u64::MAX` must fail
    /// via `SeqOverflow` rather than panic on `+= 1` overflow.
    #[test]
    fn replayer_next_disk_seq_overflow_is_surfaced() {
        // Build a Replayer in-memory, then poke `next_disk_seq` to
        // `u64::MAX - 1` so the next data-frame read triggers overflow.
        // This test is a direct unit-level check because writing
        // u64::MAX - 1 data frames would be impractical.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seq-overflow.ndjson");
        {
            let mut f = File::create(&path).unwrap();
            for i in 0..3 {
                writeln!(
                    f,
                    "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:{i:02}Z\",\"hostname\":\"a\",\"gpus\":[]}}"
                )
                .unwrap();
            }
        }
        let mut r = Replayer::open(&path).unwrap();
        // Force the counter to the brink. Priming consumed frame 0 so
        // `next_disk_seq == 1`; we overwrite it directly to simulate a
        // long-running stream.
        r.next_disk_seq = u64::MAX;
        // The next `next()` call tries to materialize a fresh frame and
        // must surface a SeqOverflow error instead of panicking.
        let err = r.next();
        match err {
            Err(ReplayError::SeqOverflow { .. }) => { /* expected */ }
            Err(other) => panic!("expected SeqOverflow, got {other}"),
            Ok(_) => panic!("expected SeqOverflow, got Ok"),
        }
    }

    /// F6: a file consisting entirely of malformed / non-JSON lines must
    /// not spin the `read_next_data_frame` loop indefinitely. After
    /// `SCAN_BUDGET_PER_TICK` rejects, the call returns `Ok(false)` so
    /// the async driver yields back to the runtime.
    ///
    /// Concretely: write one good priming frame, then
    /// `SCAN_BUDGET_PER_TICK + 10` garbage lines, then one more good
    /// frame. After priming (which reads frame 0), the first `next()`
    /// call must exhaust the budget and return `None` (Ok(false) mapped
    /// to None by the public API). The second `next()` call advances past
    /// the remaining garbage and lands on the final good frame.
    #[test]
    fn replayer_scan_budget_prevents_runaway_loop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("garbage.ndjson");
        {
            let mut f = File::create(&path).unwrap();
            // Frame 0 — priming must succeed.
            writeln!(
                f,
                "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:00Z\",\"hostname\":\"a\",\"gpus\":[]}}"
            )
            .unwrap();
            // SCAN_BUDGET_PER_TICK + 10 garbage lines that are valid UTF-8
            // but not valid JSON. Each will be classified as Ignore.
            for _ in 0..SCAN_BUDGET_PER_TICK + 10 {
                writeln!(f, "not-json").unwrap();
            }
            // One final good frame. Because the budget caps the scan, this
            // frame may not be reached in the first `next()` call, but it
            // must be reachable on the second `next()` call (the reader
            // position is preserved across calls).
            writeln!(
                f,
                "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:01Z\",\"hostname\":\"a\",\"gpus\":[]}}"
            )
            .unwrap();
        }
        let mut r = Replayer::open(&path).unwrap();
        // Priming reads frame 0.
        assert_eq!(r.current().unwrap().seq, 0);

        // First `next()`: budget is exhausted by the garbage lines; the
        // good final frame is not yet reached. The replayer returns None
        // ("no new frame this tick") and preserves reader position.
        // Second `next()`: reader continues from where it left off, skips
        // the remaining garbage (< SCAN_BUDGET_PER_TICK lines), and lands
        // on frame 1.
        //
        // Both calls together must eventually materialize frame 1 without
        // panicking or looping forever.
        let mut found_frame_1 = false;
        for _ in 0..3 {
            match r.next() {
                Ok(Some(f)) if f.seq == 1 => {
                    found_frame_1 = true;
                    break;
                }
                Ok(_) => continue,
                Err(e) => panic!("unexpected error: {e}"),
            }
        }
        assert!(
            found_frame_1,
            "frame 1 must be reachable after budget-limited scan"
        );
    }
}

#[cfg(test)]
#[path = "replay_seek_tests.rs"]
mod seek_tests;

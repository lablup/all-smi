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

//! Tests for replay seeking and elapsed time (issue #503): `elapsed()`
//! measured from frame 0 however far the cache has moved, seeks inside
//! the cache that touch no file, and far seeks that use index frames.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};

use super::{
    DECODED_FRAMES, FILE_OPENS, FRAME_CACHE_MAX, FRAME_CACHE_MAX_BYTES, MAX_INDEX_POINTS, Replayer,
    SCAN_BUDGET_PER_TICK,
};

/// Index frame spacing the recorder uses (`record::INDEX_EVERY_N_FRAMES`).
const INDEX_EVERY: u64 = 1000;

/// Write `frames` data frames, frame `i` stamped `i * cadence_secs` after
/// the epoch below, with index frames where the recorder puts them (after
/// data frames 1000, 2000, ...). `interval_ms` is the header's claim,
/// which may differ from the real cadence; `None` writes no header.
fn write_fixture(path: &Path, frames: u64, cadence_secs: u64, interval_ms: Option<u64>) {
    let mut f = BufWriter::new(File::create(path).unwrap());
    if let Some(interval_ms) = interval_ms {
        writeln!(
            f,
            "{{\"schema\":1,\"header\":true,\"interval_ms\":{interval_ms},\"hosts\":[\"a\"]}}"
        )
        .unwrap();
    }
    let start: Timestamp = "2026-04-20T00:00:00Z".parse().unwrap();
    for i in 0..frames {
        let ts = (start + SignedDuration::from_secs((i * cadence_secs) as i64)).to_string();
        writeln!(
            f,
            "{{\"schema\":1,\"timestamp\":\"{ts}\",\"hostname\":\"a\",\"gpus\":[]}}"
        )
        .unwrap();
        if i > 0 && i % INDEX_EVERY == 0 {
            writeln!(
                f,
                "{{\"schema\":1,\"index\":true,\"seq\":{i},\"byte_offset\":0}}"
            )
            .unwrap();
        }
    }
    f.flush().unwrap();
}

fn read_to_end(r: &mut Replayer) {
    while r.next().unwrap().is_some() {}
    assert!(r.at_eof());
}

fn decoded() -> usize {
    DECODED_FRAMES.with(|count| count.get())
}

fn opens() -> usize {
    FILE_OPENS.with(|count| count.get())
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// `elapsed()` is measured from frame 0 after more than `FRAME_CACHE_MAX`
/// frames. It used to subtract the cache's front frame, which stops being
/// frame 0 once the cache wraps, so this read about 1024 s short.
#[test]
fn elapsed_is_measured_from_frame_zero_after_the_cache_wraps() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long.ndjson");
    write_fixture(&path, 1500, 1, Some(1000));

    let mut r = Replayer::open(&path).unwrap();
    assert_eq!(r.first_timestamp(), r.current().map(|f| f.timestamp));
    read_to_end(&mut r);
    const { assert!(1500 > FRAME_CACHE_MAX) };
    assert_eq!(r.current().unwrap().seq, 1499);
    assert_eq!(r.elapsed(), Some(secs(1499)));

    let landed = r.seek(secs(1400)).unwrap().expect("frame at 1400 s").seq;
    assert_eq!(landed, 1400);
    assert_eq!(r.elapsed(), Some(secs(1400)));
}

/// A seek to a frame that is already cached decodes nothing and opens no
/// file. It used to re-open and decode from frame 0 every time.
#[test]
fn a_seek_inside_the_cache_does_no_io() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cached.ndjson");
    write_fixture(&path, 1500, 1, Some(1000));
    let mut r = Replayer::open(&path).unwrap();
    read_to_end(&mut r);
    r.seek(secs(1400)).unwrap();

    let (decoded_before, opens_before) = (decoded(), opens());
    for target in [1300, 1499, 600, 1400] {
        let landed = r.seek(secs(target)).unwrap().expect("cached frame").seq;
        assert_eq!(landed, target);
        assert_eq!(r.elapsed(), Some(secs(target)));
    }
    // Past the end, with the whole file read: the last frame, no I/O.
    assert_eq!(r.seek(secs(9_999)).unwrap().unwrap().seq, 1499);
    assert_eq!(decoded() - decoded_before, 0, "no frame decoded");
    assert_eq!(opens() - opens_before, 0, "no file opened");
}

/// A far seek with `interval_ms` in the header and the index frames known
/// decodes at most one index spacing of frames, and `elapsed()` is right
/// after a re-open that skipped ahead from an index frame.
#[test]
fn a_far_seek_uses_the_index_and_keeps_elapsed_correct() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("indexed.ndjson");
    write_fixture(&path, 3500, 1, Some(1000));
    let mut r = Replayer::open(&path).unwrap();
    read_to_end(&mut r);
    assert_eq!(r.index_points_seen(), 3);

    // Back to the start region: before the cache, no index at or before
    // the target, so the scan starts at frame 0 and stops at the target.
    let before = decoded();
    assert_eq!(r.seek(secs(100)).unwrap().unwrap().seq, 100);
    assert_eq!(r.elapsed(), Some(secs(100)));
    assert!(decoded() - before <= 110, "decoded {}", decoded() - before);

    // Far ahead of the cache: skip to the index frame at 3000.
    let before = decoded();
    assert_eq!(r.seek(secs(3400)).unwrap().unwrap().seq, 3400);
    assert_eq!(r.elapsed(), Some(secs(3400)));
    let cost = decoded() - before;
    assert!(
        cost <= INDEX_EVERY as usize + 10,
        "a far seek must decode at most one index spacing, decoded {cost}"
    );

    // Far behind the cache: skip to the index frame at 1000.
    let before = decoded();
    assert_eq!(r.seek(secs(1700)).unwrap().unwrap().seq, 1700);
    assert_eq!(r.elapsed(), Some(secs(1700)));
    let cost = decoded() - before;
    assert!(cost <= INDEX_EVERY as usize + 10, "decoded {cost}");

    // Stepping after an index-assisted seek keeps absolute numbering.
    assert_eq!(r.next().unwrap().unwrap().seq, 1701);
    assert_eq!(r.elapsed(), Some(secs(1701)));
}

/// The header's `interval_ms` is only an estimate. Whether the recording
/// really ran slower or faster than it claims, the seek lands on the first
/// frame at or after the target.
#[test]
fn a_seek_corrects_a_wrong_interval_estimate_in_both_directions() {
    let dir = tempfile::tempdir().unwrap();
    for (name, interval_ms) in [("overshoot", 500), ("undershoot", 2000)] {
        let path = dir.path().join(format!("{name}.ndjson"));
        // Real cadence 1 s whatever the header says.
        write_fixture(&path, 2600, 1, Some(interval_ms));
        let mut r = Replayer::open(&path).unwrap();
        read_to_end(&mut r);
        for target in [100, 1200, 40, 2599, 0] {
            let landed = r.seek(secs(target)).unwrap().expect("frame").seq;
            assert_eq!(landed, target, "{name}: seek to {target} s");
            assert_eq!(r.elapsed(), Some(secs(target)));
        }
    }
}

/// Without a header there is no interval to estimate from: seeks still
/// land correctly, forward from the cache and backward by rescanning.
#[test]
fn seeks_without_interval_ms_fall_back_to_a_linear_scan() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("headerless.ndjson");
    write_fixture(&path, 1300, 1, None);
    let mut r = Replayer::open(&path).unwrap();

    // Forward from a freshly opened file: reads on from the cache, no
    // re-open.
    let opens_before = opens();
    assert_eq!(r.seek(secs(1200)).unwrap().unwrap().seq, 1200);
    assert_eq!(opens() - opens_before, 0);
    assert_eq!(r.elapsed(), Some(secs(1200)));

    // Frame 50 has been evicted (the cache holds 177..=1200).
    assert_eq!(r.seek(secs(50)).unwrap().unwrap().seq, 50);
    assert_eq!(r.elapsed(), Some(secs(50)));

    // Between two frames: the first frame at or after the target.
    let path = dir.path().join("sparse.ndjson");
    write_fixture(&path, 10, 10, None);
    let mut r = Replayer::open(&path).unwrap();
    assert_eq!(r.seek(secs(25)).unwrap().unwrap().seq, 3);
    assert_eq!(r.seek(secs(20)).unwrap().unwrap().seq, 2);
    // Past the end: the last frame, and the call returns.
    assert_eq!(r.seek(secs(500)).unwrap().unwrap().seq, 9);
    assert_eq!(r.seek(Duration::ZERO).unwrap().unwrap().seq, 0);
}

/// `prev()` from the frame right after an index frame steps onto the
/// indexed frame. The re-open used to treat a checkpoint as usable for a
/// target equal to its own frame, which lands one frame late, so the
/// cursor could not move back across a checkpoint.
#[test]
fn prev_steps_back_across_an_index_frame() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("checkpoint.ndjson");
    write_fixture(&path, 2300, 1, Some(1000));
    let mut r = Replayer::open(&path).unwrap();
    read_to_end(&mut r);

    // Index frames follow data frames 1000 and 2000. Re-open straight
    // onto frame 2001, which leaves it alone at the front of the cache.
    r.rewind_and_seek_to(2001).unwrap();
    assert_eq!(r.current().unwrap().seq, 2001);
    assert_eq!(r.cache.front().unwrap().seq, 2001);
    assert_eq!(r.prev().unwrap().unwrap().seq, 2000);
    assert_eq!(r.elapsed(), Some(secs(2000)));
    assert_eq!(r.seek(secs(2000)).unwrap().unwrap().seq, 2000);
    assert_eq!(r.seek(secs(1000)).unwrap().unwrap().seq, 1000);
}

/// A recording that ran slower than its header claims (slow remote
/// cycles, a suspended host) makes the `interval_ms` estimate overshoot.
/// Correcting it re-opens the file once at the index frame before the
/// target. It used to step back with `prev()`, which re-opened the file
/// once per index spacing and skipped every line up to the checkpoint
/// each time.
#[test]
fn an_overshooting_estimate_is_corrected_with_one_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("slow.ndjson");
    // Real cadence 2 s, header claims 1 s: the estimate for any target is
    // twice the real frame number.
    write_fixture(&path, 20_000, 2, Some(1000));

    // Checkpoints known up to frame 11 000 (the one after frame 12 000 is
    // not read yet), cursor back near the start.
    let mut r = Replayer::open(&path).unwrap();
    assert_eq!(r.seek(secs(24_000)).unwrap().unwrap().seq, 12_000);
    assert_eq!(r.seek(secs(200)).unwrap().unwrap().seq, 100);

    // Past every known checkpoint, so the estimate decides: frame 29 999,
    // beyond the end. The landing is the last frame, 4 999 frames past the
    // target; the correction goes back to frame 15 000 with one re-open.
    let (decoded_before, opens_before) = (decoded(), opens());
    assert_eq!(r.seek(secs(30_000)).unwrap().unwrap().seq, 15_000);
    assert_eq!(r.elapsed(), Some(secs(30_000)));
    assert_eq!(opens() - opens_before, 2, "overshoot, then one correction");
    // From checkpoint 11 000 to the end, then at most one index spacing.
    assert!(
        decoded() - decoded_before <= 9_000 + INDEX_EVERY as usize + 10,
        "decoded {}",
        decoded() - decoded_before
    );

    // With every checkpoint known, a seek goes straight to the index
    // frame before the target.
    for (target, frame) in [(4_000, 2_000), (39_000, 19_500), (21_000, 10_500)] {
        let (decoded_before, opens_before) = (decoded(), opens());
        assert_eq!(r.seek(secs(target)).unwrap().unwrap().seq, frame);
        assert!(opens() - opens_before <= 1);
        assert!(
            decoded() - decoded_before <= INDEX_EVERY as usize + 10,
            "seek to {target} s decoded {}",
            decoded() - decoded_before
        );
    }
}

/// Write `frames` data frames one second apart, each padded to at least
/// `padding` bytes, with no header or index frames.
fn write_padded_fixture(path: &Path, frames: u64, padding: usize) {
    let mut f = BufWriter::new(File::create(path).unwrap());
    let error = format!(
        "{{\"section\":\"gpu\",\"kind\":\"error\",\"message\":\"{}\"}}",
        "x".repeat(1000)
    );
    let errors = vec![error; padding.div_ceil(1000)].join(",");
    let start: Timestamp = "2026-04-20T00:00:00Z".parse().unwrap();
    for i in 0..frames {
        let ts = start + SignedDuration::from_secs(i as i64);
        writeln!(
            f,
            "{{\"schema\":1,\"timestamp\":\"{ts}\",\"hostname\":\"a\",\"errors\":[{errors}]}}"
        )
        .unwrap();
    }
    f.flush().unwrap();
}

fn charged(r: &Replayer) -> usize {
    r.cache.iter().map(|frame| frame.charged_bytes).sum()
}

/// The frame cache is limited by memory as well as by count, and stepping and
/// seeking still land on the right frames once frames were evicted for it
/// (issue #577).
#[test]
fn the_frame_cache_stays_within_its_byte_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.ndjson");
    write_padded_fixture(&path, 40, 20_000);

    let mut r = Replayer::open(&path).unwrap();
    assert_eq!(r.max_cache_bytes, FRAME_CACHE_MAX_BYTES);
    r.max_cache_bytes = 100_000;
    for seq in 1..40 {
        assert_eq!(r.next().unwrap().expect("frame").seq, seq);
        assert!(r.cache_bytes <= r.max_cache_bytes, "{}", r.cache_bytes);
        assert_eq!(r.cache_bytes, charged(&r));
    }
    let cached = r.cache.len() as u64;
    assert!((2..=5).contains(&cached), "{cached} frames cached");

    // Back through the cache and past its front, which reads the file again.
    for seq in (30..39).rev() {
        assert_eq!(r.prev().unwrap().expect("frame").seq, seq);
        assert!(r.cache_bytes <= r.max_cache_bytes);
        assert_eq!(r.cache_bytes, charged(&r));
    }
    for target in [3, 35, 0, 20, 39] {
        let landed = r.seek(secs(target)).unwrap().expect("frame").seq;
        assert_eq!(landed, target);
        assert_eq!(r.elapsed(), Some(secs(target)));
        assert_eq!(r.cache_bytes, charged(&r));
    }
}

/// Frames that are each larger than the budget: two stay, so the driver can
/// look at the next frame and step back without reading the file again.
#[test]
fn two_frames_stay_cached_when_each_exceeds_the_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("huge.ndjson");
    write_padded_fixture(&path, 6, 5_000);

    let mut r = Replayer::open(&path).unwrap();
    r.max_cache_bytes = 1;
    let opens_before = opens();
    for seq in 1..6 {
        assert_eq!(r.next().unwrap().expect("frame").seq, seq);
        assert_eq!(r.cache.len(), 2);
        assert_eq!(r.prev().unwrap().expect("frame").seq, seq - 1);
        assert_eq!(r.next().unwrap().expect("frame").seq, seq);
    }
    assert_eq!(opens(), opens_before);
    assert_eq!(r.seek(secs(1)).unwrap().expect("frame").seq, 1);
}

/// A frame that takes more memory decoded than as text is charged for the
/// memory.
#[test]
fn a_frame_is_charged_for_its_decoded_size() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dense.ndjson");
    let detail: Vec<String> = (0..200).map(|i| format!("\"{i}\":\"\"")).collect();
    let line = format!(
        "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:00Z\",\"hostname\":\"a\",\"chassis\":[{{\
         \"host_id\":\"\",\"hostname\":\"\",\"instance\":\"\",\"fan_speeds\":[],\"psu_status\":[],\
         \"detail\":{{{}}},\"time\":\"\"}}]}}",
        detail.join(",")
    );
    std::fs::write(&path, format!("{line}\n")).unwrap();

    let r = Replayer::open(&path).unwrap();
    let frame = r.current().expect("frame");
    let chassis = frame.snapshot.chassis.as_ref().unwrap();
    assert_eq!(chassis[0].detail.len(), 200);
    assert!(
        r.cache_bytes > 3 * line.len(),
        "{} bytes charged for a line of {}",
        r.cache_bytes,
        line.len()
    );
}

/// A step back that has to read the file again goes on when more lines than one
/// call looks at are malformed, and does not stop at the frame before them.
#[test]
fn stepping_back_reads_past_a_long_run_of_malformed_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("damaged.ndjson");
    let mut f = BufWriter::new(File::create(&path).unwrap());
    for i in 0..6 {
        if i == 2 {
            for _ in 0..2 * SCAN_BUDGET_PER_TICK {
                writeln!(f, "not-json").unwrap();
            }
        }
        writeln!(
            f,
            "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:00:0{i}Z\",\"hostname\":\"a\"}}"
        )
        .unwrap();
    }
    f.flush().unwrap();

    let mut r = Replayer::open(&path).unwrap();
    r.max_cache_bytes = 1;
    assert_eq!(r.seek(secs(5)).unwrap().expect("frame").seq, 5);
    let opens_before = opens();
    for seq in (0..5).rev() {
        assert_eq!(r.prev().unwrap().expect("frame").seq, seq);
    }
    assert!(opens() > opens_before, "the cache holds two frames");
}

/// A file can hold an index line after every frame. The checkpoints kept from
/// it are limited, and still spread over all of it.
#[test]
fn the_number_of_checkpoints_is_limited() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("small.ndjson");
    write_fixture(&path, 1, 1, None);
    let mut r = Replayer::open(&path).unwrap();
    let last = 5 * MAX_INDEX_POINTS as u64;
    r.next_disk_seq = last + 1;
    for seq in 1..=last {
        r.line_number = 2 * seq;
        r.record_index_point(seq);
        assert!(r.index_points.len() <= MAX_INDEX_POINTS);
    }
    // Thinned out three times: every eighth is left, from the first on.
    let kept: Vec<u64> = r.index_points.iter().map(|p| p.seq).collect();
    assert!(kept.iter().copied().eq((1..=last).step_by(8)));
}

/// Play a recording of 2000 frames of about 1 MiB each to its end. The number
/// of interest is the peak memory of the process (issue #577):
///
/// ```text
/// cargo test --lib --no-run
/// /usr/bin/time -v <test binary> bench_replay_of_large_frames --ignored --nocapture
/// ```
#[test]
#[ignore = "measurement: run with --ignored --nocapture"]
fn bench_replay_of_large_frames() {
    const FRAMES: usize = 2000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.ndjson.zst");
    let row = |pid: usize| {
        format!(
            "{{\"device_id\":0,\"device_uuid\":\"GPU-0\",\"pid\":{pid},\"process_name\":\"python\",\
             \"used_memory\":1048576,\"cpu_percent\":1.5,\"memory_percent\":0.5,\"memory_rss\":1048576,\
             \"memory_vms\":2097152,\"user\":\"user\",\"state\":\"S\",\"start_time\":\"1770000000\",\
             \"cpu_time\":10,\"command\":\"{}\",\"ppid\":1,\"threads\":1,\"uses_gpu\":true,\
             \"priority\":20,\"nice_value\":0,\"gpu_utilization\":0.0}}",
            "x".repeat(3700)
        )
    };
    let rows = (0..256).map(row).collect::<Vec<_>>().join(",");
    let mut enc = zstd::stream::write::Encoder::new(File::create(&path).unwrap(), 1).unwrap();
    for i in 0..FRAMES {
        writeln!(
            enc,
            "{{\"schema\":1,\"timestamp\":\"2026-04-20T00:{:02}:{:02}Z\",\"hostname\":\"a\",\
             \"processes\":[{rows}]}}",
            i / 60,
            i % 60
        )
        .unwrap();
    }
    enc.finish().unwrap();
    drop(rows);

    let started = std::time::Instant::now();
    let mut r = Replayer::open(&path).unwrap();
    read_to_end(&mut r);
    assert_eq!(r.current().unwrap().seq, FRAMES as u64 - 1);
    println!(
        "{FRAMES} frames in {:?}, {} cached",
        started.elapsed(),
        r.cache.len()
    );
}

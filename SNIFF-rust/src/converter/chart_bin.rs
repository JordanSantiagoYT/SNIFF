use std::{
    fs,
    io::{BufWriter, Write},
    path::Path,
};

use anyhow::{bail, Context, Result};
use rayon::prelude::*;

use super::{
    chart::{resolve_note_timing, ChartNote, Section, PARALLEL_RENDER_CHUNK},
    types::Progress,
};

// Layouts mirror ChartBinary.hx. V5: columnar cells, sustains, BPM events,
// camera-focus events. V3: columnar cells only. V4: varint/run-length streams
// (see `write_v4`). V3 and V4 cannot store sustains or events.
const MAGIC: &[u8; 4] = b"FNC1";
const HEADER_BYTES_V3: u64 = 17;
const HEADER_BYTES_V5: u64 = 29;
const CELL_BYTES: u64 = 13;
const MAX_RUN: usize = 1 << 20;
const SUSTAIN_BYTES: u64 = 8;
const EVENT_BYTES: u64 = 16;

// Unverified: the loader never states the unit of positions, sustain lengths
// or event times. Integer milliseconds is assumed; change this scale if the
// engine expects something finer.
const UNITS_PER_MS: f64 = 1.0;

// Unverified: lanes are absolute (side baked in, since V3/V4 carry no
// mustHitSection state). Which numbers the engine reads as player and
// opponent is assumed; swap these two if sides come out reversed.
const OPPONENT_LANE_BASE: u8 = 0;
const PLAYER_LANE_BASE: u8 = 4;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CellKey {
    position: i32,
    lane: u8,
    sustain: i32,
}

fn pack_key(position: i32, lane: u8, sustain: i32) -> u128 {
    (((position as i64 + (1 << 31)) as u128) << 40)
        | ((lane as u128) << 32)
        | (sustain as u32 as u128)
}

fn unpack_key(key: u128) -> CellKey {
    CellKey {
        position: ((key >> 40) as i64 - (1 << 31)) as i32,
        lane: (key >> 32) as u8,
        sustain: key as u32 as i32,
    }
}

fn section_keys(section: &mut Section, keeps_sustains: bool) -> Result<Vec<u128>> {
    let notes = std::mem::take(&mut section.notes);
    let mut keys = Vec::with_capacity(notes.len());
    for note in &notes {
        let (time, sustain, _) = resolve_note_timing(
            note,
            section.must_hit_section,
            section.start_time_ms,
            section.start_tick,
            section.ms_per_pulse,
            section.ms_per_step,
            section.threshold_ms,
        );
        let lane = note.direction
            + if note.player {
                PLAYER_LANE_BASE
            } else {
                OPPONENT_LANE_BASE
            };
        let sustain = if keeps_sustains { to_i32(sustain)? } else { 0 };
        keys.push(pack_key(to_i32(time)?, lane, sustain));
    }
    Ok(keys)
}

#[derive(Default)]
struct Cells {
    positions: Vec<i32>,
    lanes: Vec<u8>,
    counts: Vec<u64>,
    sustains: Vec<(i32, i32)>,
    last: Option<CellKey>,
    total: u64,
}

impl Cells {
    fn push_many(&mut self, key: CellKey, copies: u64) {
        self.total += copies;
        if self.last == Some(key) {
            *self.counts.last_mut().expect("last key implies a cell") += copies;
            return;
        }
        if key.sustain > 0 {
            self.sustains
                .push((self.positions.len() as i32, key.sustain));
        }
        self.positions.push(key.position);
        self.lanes.push(key.lane);
        self.counts.push(copies);
        self.last = Some(key);
    }

    fn push(&mut self, key: CellKey) {
        self.total += 1;
        if self.last == Some(key) {
            *self.counts.last_mut().expect("last key implies a cell") += 1;
            return;
        }
        if key.sustain > 0 {
            self.sustains
                .push((self.positions.len() as i32, key.sustain));
        }
        self.positions.push(key.position);
        self.lanes.push(key.lane);
        self.counts.push(1);
        self.last = Some(key);
    }
}

fn to_units(ms: f64) -> f64 {
    ms * UNITS_PER_MS
}

fn to_i32(ms: f64) -> Result<i32> {
    let units = to_units(ms).round();
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&units) {
        bail!("time {ms} ms does not fit in Chart.bin's 32-bit position range");
    }
    Ok(units as i32)
}

fn write_events(writer: &mut impl Write, events: &[(f64, f64)]) -> std::io::Result<()> {
    for (time, value) in events {
        writer.write_all(&time.to_le_bytes())?;
        writer.write_all(&value.to_le_bytes())?;
    }
    Ok(())
}

fn write_cell_columns(writer: &mut impl Write, cells: &Cells) -> std::io::Result<()> {
    for position in &cells.positions {
        writer.write_all(&position.to_le_bytes())?;
    }
    writer.write_all(&cells.lanes)?;
    for count in &cells.counts {
        writer.write_all(&count.to_le_bytes())?;
    }
    Ok(())
}

fn write_total(writer: &mut impl Write, total: u64) -> std::io::Result<()> {
    writer.write_all(&(total as u32).to_le_bytes())?;
    writer.write_all(&((total >> 32) as u32).to_le_bytes())
}

fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[n] = c;
        n += 1;
    }
    table
};

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |crc, &b| {
        CRC_TABLE[((crc ^ b as u32) & 0xff) as usize] ^ (crc >> 8)
    })
}

/// Encoder for the loader's `V4Stream.item()` run scheme: an odd header is
/// `(n - 2) << 1 | 1` followed by one value repeated n times; an even header
/// is `(n - 1) << 1` followed by n literal values. `raw` streams store each
/// value as a single byte instead of a varint.
struct RunStream {
    raw: bool,
    out: Vec<u8>,
    literal: Vec<u64>,
    repeat: Option<(u64, usize)>,
}

impl RunStream {
    fn new(raw: bool) -> Self {
        Self {
            raw,
            out: Vec::new(),
            literal: Vec::new(),
            repeat: None,
        }
    }

    fn push_value(&mut self, value: u64) {
        if self.raw {
            self.out.push(value as u8);
        } else {
            push_varint(&mut self.out, value);
        }
    }

    fn flush_repeat(&mut self) {
        if let Some((value, count)) = self.repeat.take() {
            push_varint(&mut self.out, (((count - 2) << 1) | 1) as u64);
            self.push_value(value);
        }
    }

    fn flush_literal(&mut self) {
        if self.literal.is_empty() {
            return;
        }
        push_varint(&mut self.out, ((self.literal.len() - 1) << 1) as u64);
        for value in std::mem::take(&mut self.literal) {
            self.push_value(value);
        }
    }

    fn push(&mut self, value: u64) {
        if let Some((repeated, count)) = self.repeat.as_mut() {
            if *repeated == value {
                *count += 1;
                if *count == MAX_RUN {
                    self.flush_repeat();
                }
                return;
            }
            self.flush_repeat();
        }
        if self.literal.last() == Some(&value) {
            self.literal.pop();
            self.flush_literal();
            self.repeat = Some((value, 2));
            return;
        }
        self.literal.push(value);
        if self.literal.len() == MAX_RUN {
            self.flush_literal();
        }
    }

    fn finish(mut self) -> Vec<u8> {
        self.flush_repeat();
        self.flush_literal();
        self.out
    }
}

fn write_v3(writer: &mut impl Write, cells: &Cells) -> Result<()> {
    let required = HEADER_BYTES_V3 + cells.positions.len() as u64 * CELL_BYTES;
    if required > i32::MAX as u64 {
        bail!("Chart.bin would be {required} bytes; the loader rejects files over 2 GB");
    }
    writer.write_all(MAGIC)?;
    writer.write_all(&[3])?;
    writer.write_all(&(cells.positions.len() as i32).to_le_bytes())?;
    write_total(writer, cells.total)?;
    write_cell_columns(writer, cells)?;
    Ok(())
}

fn write_v4(writer: &mut impl Write, cells: &Cells) -> Result<()> {
    const BIAS: i64 = 1 << 31;
    let mut deltas = RunStream::new(false);
    let mut masks = RunStream::new(true);
    let mut counts = RunStream::new(false);
    let mut groups = 0u64;
    let mut mask = 0u8;
    let mut previous: Option<i32> = None;

    for index in 0..cells.positions.len() {
        let position = cells.positions[index];
        if previous != Some(position) {
            if let Some(previous) = previous {
                if position < previous {
                    bail!("cell positions are not in ascending order");
                }
                masks.push(mask as u64);
                deltas.push((position as i64 - previous as i64 - 1) as u64);
            }
            mask = 0;
            groups += 1;
            previous = Some(position);
        }
        mask |= 1 << cells.lanes[index];
        counts.push(cells.counts[index] - 1);
    }
    masks.push(mask as u64);

    let first_time = (cells.positions[0] as i64 + BIAS) as u64;
    let (d, m, c) = (deltas.finish(), masks.finish(), counts.finish());

    let mut header = Vec::with_capacity(64);
    header.extend_from_slice(MAGIC);
    header.push(4);
    push_varint(&mut header, cells.positions.len() as u64);
    push_varint(&mut header, groups);
    push_varint(&mut header, cells.total);
    push_varint(&mut header, first_time);
    for stream in [&d, &m, &c] {
        push_varint(&mut header, stream.len() as u64);
    }
    for stream in [&d, &m, &c] {
        header.extend_from_slice(&crc32(stream).to_le_bytes());
    }

    let required = header.len() as u64 + (d.len() + m.len() + c.len()) as u64;
    if required > i32::MAX as u64 {
        bail!("Chart.bin would be {required} bytes; the loader rejects files over 2 GB");
    }
    writer.write_all(&header)?;
    writer.write_all(&d)?;
    writer.write_all(&m)?;
    writer.write_all(&c)?;
    Ok(())
}

/// Writes `sections` (timing and mustHit already resolved) as a Chart.bin of
/// the given `version` (3, 4 or 5) and returns the number of notes written.
/// Drains each section's notes.
///
/// Lanes are absolute: direction plus the player or opponent lane base.
/// V5 also carries mustHitSection as camera-focus events. Notes sharing
/// position and lane (and, in V5, sustain) collapse into one counted cell.
pub(crate) fn write_chart_bin(
    path: &Path,
    sections: &mut [Section],
    version: u8,
    progress: &mut dyn FnMut(Progress),
) -> Result<u64> {
    let keeps_sustains = version >= 5;
    let any_bpm_change = sections.iter().any(|s| s.bpm_change);
    let total_notes: usize = sections.iter().map(|s| s.notes.len()).sum();

    let mut bpm_events: Vec<(f64, f64)> = Vec::new();
    let mut focus_events: Vec<(f64, f64)> = Vec::new();
    let mut previous_focus: Option<bool> = None;
    for (index, section) in sections.iter().enumerate() {
        let event_time = to_units(section.start_time_ms);
        if any_bpm_change && (index == 0 || section.bpm_change) {
            bpm_events.push((event_time, section.chart_bpm));
        }
        if previous_focus != Some(section.must_hit_section) {
            previous_focus = Some(section.must_hit_section);
            focus_events.push((event_time, if section.must_hit_section { 1.0 } else { 0.0 }));
        }
    }

    let mut keys: Vec<u128> = Vec::with_capacity(total_notes);
    for chunk in sections.chunks_mut(PARALLEL_RENDER_CHUNK) {
        let parts: Vec<Vec<u128>> = chunk
            .par_iter_mut()
            .map(|section| section_keys(section, keeps_sustains))
            .collect::<Result<_>>()?;
        for part in parts {
            keys.extend(part);
        }
        if total_notes > 0 {
            progress(Progress::Notes {
                done: keys.len(),
                total: total_notes,
            });
        }
    }

    progress(Progress::Stage("Sorting notes"));
    keys.par_sort_unstable();

    let mut cells = Cells::default();
    for key in keys {
        cells.push(unpack_key(key));
    }

    if cells.total == 0 {
        bail!("no playable notes to write");
    }
    if cells.positions.len() > i32::MAX as usize {
        bail!(
            "{} cells exceeds Chart.bin's 32-bit cell count",
            cells.positions.len()
        );
    }

    let file = fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut writer = BufWriter::with_capacity(16 * 1024 * 1024, file);

    match version {
        3 => write_v3(&mut writer, &cells)?,
        4 => write_v4(&mut writer, &cells)?,
        _ => write_v5(&mut writer, &cells, &bpm_events, &focus_events)?,
    }

    writer
        .flush()
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(cells.total)
}

fn write_v5(
    writer: &mut impl Write,
    cells: &Cells,
    bpm_events: &[(f64, f64)],
    focus_events: &[(f64, f64)],
) -> Result<()> {
    let required = HEADER_BYTES_V5
        + cells.positions.len() as u64 * CELL_BYTES
        + cells.sustains.len() as u64 * SUSTAIN_BYTES
        + (bpm_events.len() + focus_events.len()) as u64 * EVENT_BYTES;
    if required > i32::MAX as u64 {
        bail!("Chart.bin would be {required} bytes; the loader rejects files over 2 GB");
    }

    writer.write_all(MAGIC)?;
    writer.write_all(&[5])?;
    writer.write_all(&(cells.positions.len() as i32).to_le_bytes())?;
    write_total(writer, cells.total)?;
    writer.write_all(&(cells.sustains.len() as i32).to_le_bytes())?;
    writer.write_all(&(bpm_events.len() as i32).to_le_bytes())?;
    writer.write_all(&(focus_events.len() as i32).to_le_bytes())?;

    write_cell_columns(writer, cells)?;
    for (index, length) in &cells.sustains {
        writer.write_all(&index.to_le_bytes())?;
        writer.write_all(&length.to_le_bytes())?;
    }
    write_events(writer, bpm_events)?;
    write_events(writer, focus_events)?;
    Ok(())
}

const STREAM_PARALLEL_MIN: usize = 16_384;

pub(crate) fn weighted_section_keys(
    section: &Section,
    notes: &[(ChartNote, u32)],
    keeps_sustains: bool,
) -> Result<Vec<(u128, u64)>> {
    let key_of = |&(ref note, copies): &(ChartNote, u32)| -> Result<(u128, u64)> {
        let (time, sustain, _) = resolve_note_timing(
            note,
            section.must_hit_section,
            section.start_time_ms,
            section.start_tick,
            section.ms_per_pulse,
            section.ms_per_step,
            section.threshold_ms,
        );
        let lane = note.direction
            + if note.player {
                PLAYER_LANE_BASE
            } else {
                OPPONENT_LANE_BASE
            };
        let sustain = if keeps_sustains { to_i32(sustain)? } else { 0 };
        Ok((pack_key(to_i32(time)?, lane, sustain), u64::from(copies)))
    };
    let keys: Vec<(u128, u64)> = if notes.len() >= STREAM_PARALLEL_MIN {
        notes.par_iter().map(key_of).collect::<Result<_>>()?
    } else {
        let mut keys = Vec::with_capacity(notes.len());
        for entry in notes {
            keys.push(key_of(entry)?);
        }
        keys
    };
    Ok(order_keys(keys))
}

const MAX_KEY_RUNS: usize = 16;

fn key_position(entry: &(u128, u64)) -> i32 {
    unpack_key(entry.0).position
}

fn sort_ties(run: &mut [(u128, u64)]) {
    let mut start = 0;
    while start < run.len() {
        let position = key_position(&run[start]);
        let mut end = start + 1;
        while end < run.len() && key_position(&run[end]) == position {
            end += 1;
        }
        let group = &mut run[start..end];
        if !group.windows(2).all(|pair| pair[0].0 <= pair[1].0) {
            group.sort_unstable_by_key(|entry| entry.0);
        }
        start = end;
    }
}

fn merge_two(first: Vec<(u128, u64)>, second: &[(u128, u64)]) -> Vec<(u128, u64)> {
    let mut merged = Vec::with_capacity(first.len() + second.len());
    let (mut a, mut b) = (0, 0);
    while a < first.len() && b < second.len() {
        if second[b].0 < first[a].0 {
            merged.push(second[b]);
            b += 1;
        } else {
            merged.push(first[a]);
            a += 1;
        }
    }
    merged.extend_from_slice(&first[a..]);
    merged.extend_from_slice(&second[b..]);
    merged
}

/// Sorts keys by (position, lane, sustain). Time is monotonic in tick, so keys
/// built from tick-ordered notes only disagree with the full order inside
/// groups that round to the same millisecond; those groups are sorted in
/// place and the few position-ordered runs are merged. Anything with more
/// than `MAX_KEY_RUNS` runs falls back to a full sort.
fn order_keys(mut keys: Vec<(u128, u64)>) -> Vec<(u128, u64)> {
    let mut starts = vec![0usize];
    let mut previous = match keys.first() {
        Some(entry) => key_position(entry),
        None => return keys,
    };
    for index in 1..keys.len() {
        let position = key_position(&keys[index]);
        if position < previous {
            starts.push(index);
            if starts.len() > MAX_KEY_RUNS {
                if keys.len() >= STREAM_PARALLEL_MIN {
                    keys.par_sort_unstable_by_key(|entry| entry.0);
                } else {
                    keys.sort_unstable_by_key(|entry| entry.0);
                }
                return keys;
            }
        }
        previous = position;
    }
    starts.push(keys.len());
    for bounds in starts.windows(2) {
        sort_ties(&mut keys[bounds[0]..bounds[1]]);
    }
    if starts.len() == 2 {
        return keys;
    }
    let mut merged = keys[starts[0]..starts[1]].to_vec();
    for bounds in starts[1..].windows(2) {
        merged = merge_two(merged, &keys[bounds[0]..bounds[1]]);
    }
    merged
}

pub(crate) struct ChartBinStream {
    version: u8,
    cells: Cells,
    carry: Vec<(u128, u64)>,
    bpm_events: Vec<(f64, f64)>,
    focus_events: Vec<(f64, f64)>,
}

impl ChartBinStream {
    pub(crate) fn new(version: u8, sections: &[Section]) -> Self {
        let any_bpm_change = sections.iter().any(|s| s.bpm_change);
        let mut bpm_events = Vec::new();
        let mut focus_events = Vec::new();
        let mut previous_focus: Option<bool> = None;
        for (index, section) in sections.iter().enumerate() {
            let event_time = to_units(section.start_time_ms);
            if any_bpm_change && (index == 0 || section.bpm_change) {
                bpm_events.push((event_time, section.chart_bpm));
            }
            if previous_focus != Some(section.must_hit_section) {
                previous_focus = Some(section.must_hit_section);
                focus_events.push((event_time, if section.must_hit_section { 1.0 } else { 0.0 }));
            }
        }
        Self {
            version,
            cells: Cells::default(),
            carry: Vec::new(),
            bpm_events,
            focus_events,
        }
    }

    pub(crate) fn keeps_sustains(&self) -> bool {
        self.version >= 5
    }

    pub(crate) fn absorb(&mut self, mut keys: Vec<(u128, u64)>) {
        if keys.is_empty() {
            return;
        }
        if let Some(&(first, _)) = self.carry.first() {
            let carry_position = unpack_key(first).position;
            let tied = keys.partition_point(|&(key, _)| unpack_key(key).position <= carry_position);
            if tied > 0 {
                self.carry.extend(keys.drain(..tied));
                self.carry.sort_unstable_by_key(|entry| entry.0);
            }
            if keys.is_empty() {
                return;
            }
            for (key, copies) in std::mem::take(&mut self.carry) {
                self.cells.push_many(unpack_key(key), copies);
            }
        }
        let last_position = unpack_key(keys[keys.len() - 1].0).position;
        let settled = keys.partition_point(|&(key, _)| unpack_key(key).position < last_position);
        for &(key, copies) in &keys[..settled] {
            self.cells.push_many(unpack_key(key), copies);
        }
        self.carry = keys.split_off(settled);
    }

    pub(crate) fn finish(mut self, path: &Path) -> Result<u64> {
        for (key, copies) in std::mem::take(&mut self.carry) {
            self.cells.push_many(unpack_key(key), copies);
        }
        let cells = &self.cells;
        if cells.total == 0 {
            bail!("no playable notes to write");
        }
        if cells.positions.len() > i32::MAX as usize {
            bail!(
                "{} cells exceeds Chart.bin's 32-bit cell count",
                cells.positions.len()
            );
        }
        let file =
            fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut writer = BufWriter::with_capacity(16 * 1024 * 1024, file);
        match self.version {
            3 => write_v3(&mut writer, cells)?,
            4 => write_v4(&mut writer, cells)?,
            _ => write_v5(&mut writer, cells, &self.bpm_events, &self.focus_events)?,
        }
        writer
            .flush()
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(cells.total)
    }
}

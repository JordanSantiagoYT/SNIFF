use std::{
    collections::VecDeque,
    fs,
    io::{BufWriter, Cursor, Seek, Write},
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
};

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde_json::json;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

use super::{
    chart::{
        is_alt_animation, resolve_note_timing, round_num, ChartNote, Section, SongMetadata,
    },
};

const NOTES_MAGIC: u32 = 0x4E4C_4254;
const SECTIONS_MAGIC: u32 = 0x534C_4254;
const FORMAT_VERSION: u16 = 1;
const NOTE_BYTES: usize = 16;
const SECTION_BYTES: usize = 40;
const NOTES_PER_FILE: usize = 1 << 22;
const MAX_FILES_IN_FLIGHT: usize = 6;
const FILTER_BLOCK: usize = 1 << 16;

const NOTES_FILTERED: i32 = 1;
const NOTES_IN_PLAY_ORDER: i32 = 2;

const SEC_MUST: i32 = 1;
const SEC_CHANGE_BPM: i32 = 2;
const SEC_ALT: i32 = 4;
// has mustHit, changeBPM, altAnim, gfSection, sectionBeats and bpm
const SEC_ALL_PRESENT: i32 = 0x3F0;

const KEY_COUNT: u16 = 4;

type NoteRecord = [u8; NOTE_BYTES];
type Run = (NoteRecord, u32);

/// Notes held as runs of identical records, cut at filter block boundaries.
#[derive(Default)]
struct Pending {
    runs: Vec<Run>,
    block_ends: Vec<usize>,
    notes: usize,
}

impl Pending {
    fn block_room(&self) -> usize {
        FILTER_BLOCK - self.notes % FILTER_BLOCK
    }

    fn add(&mut self, record: NoteRecord, copies: usize) {
        let continues_block = self.notes % FILTER_BLOCK != 0;
        match self.runs.last_mut() {
            Some(run) if continues_block && run.0 == record => run.1 += copies as u32,
            _ => self.runs.push((record, copies as u32)),
        }
        self.notes += copies;
        if self.notes % FILTER_BLOCK == 0 {
            self.block_ends.push(self.runs.len());
        }
    }

    fn blocks(&self) -> Vec<&[Run]> {
        let mut start = 0;
        let mut blocks: Vec<&[Run]> = self
            .block_ends
            .iter()
            .map(|&end| {
                let block = &self.runs[start..end];
                start = end;
                block
            })
            .collect();
        if start < self.runs.len() {
            blocks.push(&self.runs[start..]);
        }
        blocks
    }

    fn clear(&mut self) {
        self.runs.clear();
        self.block_ends.clear();
        self.notes = 0;
    }
}

fn header(magic: u32, record_bytes: usize, count: usize, first: usize, flags: i32) -> [u8; 32] {
    let mut out = [0; 32];
    out[0..4].copy_from_slice(&magic.to_le_bytes());
    out[4..6].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    out[6..8].copy_from_slice(&(record_bytes as u16).to_le_bytes());
    out[8..16].copy_from_slice(&(count as f64).to_le_bytes());
    out[16..24].copy_from_slice(&(first as f64).to_le_bytes());
    out[24..28].copy_from_slice(&flags.to_le_bytes());
    out
}

/// The first record of a run carries the time delta; the rest repeat its time, so theirs is zero.
fn split_run(record: &NoteRecord, previous_time: &mut u64) -> (u128, u128) {
    let value = u128::from_le_bytes(*record);
    let time = value as u64;
    let delta = time.wrapping_sub(*previous_time);
    *previous_time = time;
    let repeat = value >> 64 << 64;
    (repeat | u128::from(delta), repeat)
}

/// Columns are filled one at a time: written together, their 64 KiB spacing thrashes the cache.
fn filter_block(columns: &mut [u8], runs: &[Run]) {
    let count = columns.len() / NOTE_BYTES;
    let mut previous = 0u64;
    if runs.len() * 8 < count {
        let split: Vec<(u128, u128, usize)> = runs
            .iter()
            .map(|(record, copies)| {
                let (first, repeat) = split_run(record, &mut previous);
                (first, repeat, *copies as usize)
            })
            .collect();
        for (k, column) in columns.chunks_exact_mut(count).enumerate() {
            let mut at = 0;
            for &(first, repeat, copies) in &split {
                column[at] = (first >> (8 * k)) as u8;
                column[at + 1..at + copies].fill((repeat >> (8 * k)) as u8);
                at += copies;
            }
        }
    } else {
        let mut deltas = Vec::with_capacity(count);
        for (record, copies) in runs {
            let (first, repeat) = split_run(record, &mut previous);
            deltas.push(first);
            for _ in 1..*copies {
                deltas.push(repeat);
            }
        }
        for (k, column) in columns.chunks_exact_mut(count).enumerate() {
            for (byte, delta) in column.iter_mut().zip(&deltas) {
                *byte = (delta >> (8 * k)) as u8;
            }
        }
    }
}

/// Inverse of `ThrChart.unfilter`: per block, delta the time bits, then store byte columns.
fn filter(pending: &Pending) -> Vec<u8> {
    let mut out = vec![0; pending.notes * NOTE_BYTES];
    out.par_chunks_mut(FILTER_BLOCK * NOTE_BYTES)
        .zip(pending.blocks().into_par_iter())
        .for_each(|(columns, runs)| filter_block(columns, runs));
    out
}

fn note_record(note: &ChartNote, section: &Section, precision: f64) -> NoteRecord {
    let (time, sustain, _) = resolve_note_timing(
        note,
        section.must_hit_section,
        section.start_time_ms,
        section.start_tick,
        section.ms_per_pulse,
        section.ms_per_step,
        section.threshold_ms,
    );
    // psych_v1 lanes are absolute: the player is always 0-3.
    let lane = u16::from(note.direction) + if note.player { 0 } else { KEY_COUNT };
    let kind = u16::from(is_alt_animation(note, section.alt));
    let mut record = [0; NOTE_BYTES];
    record[0..8].copy_from_slice(&round_num(time, precision).to_le_bytes());
    record[8..12].copy_from_slice(&(round_num(sustain, precision) as f32).to_le_bytes());
    record[12..14].copy_from_slice(&lane.to_le_bytes());
    record[14..16].copy_from_slice(&kind.to_le_bytes());
    record
}

fn options(method: CompressionMethod) -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(method)
}

fn write_entry(
    zip: &mut ZipWriter<impl Write + Seek>,
    name: &str,
    method: CompressionMethod,
    parts: &[&[u8]],
) -> Result<()> {
    let bytes: usize = parts.iter().map(|part| part.len()).sum();
    zip.start_file(name, options(method).large_file(bytes >= u32::MAX as usize))?;
    for part in parts {
        zip.write_all(part)?;
    }
    Ok(())
}

/// A note file compressed on its own thread, as a one-entry zip ready to be copied across.
struct PackedFile {
    zip: Vec<u8>,
    spent: Pending,
}

fn pack(name: String, first: usize, pending: Pending) -> Result<PackedFile> {
    let head = header(
        NOTES_MAGIC,
        NOTE_BYTES,
        pending.notes,
        first,
        NOTES_FILTERED | NOTES_IN_PLAY_ORDER,
    );
    let body = filter(&pending);
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    write_entry(&mut zip, &name, CompressionMethod::Zstd, &[&head, &body])?;
    Ok(PackedFile {
        zip: zip.finish()?.into_inner(),
        spent: pending,
    })
}

struct NoteFiles {
    pending: Pending,
    in_flight: VecDeque<JoinHandle<Result<PackedFile>>>,
    spare: Vec<Pending>,
    limit: usize,
    files: usize,
    written: usize,
}

impl NoteFiles {
    fn new() -> Self {
        Self {
            pending: Pending::default(),
            in_flight: VecDeque::new(),
            spare: Vec::new(),
            limit: thread::available_parallelism()
                .map_or(1, |n| n.get())
                .min(MAX_FILES_IN_FLIGHT),
            files: 0,
            written: 0,
        }
    }

    fn push(
        &mut self,
        zip: &mut ZipWriter<impl Write + Seek>,
        record: NoteRecord,
        mut copies: usize,
    ) -> Result<()> {
        while copies > 0 {
            let take = copies.min(self.pending.block_room());
            self.pending.add(record, take);
            copies -= take;
            if self.pending.notes == NOTES_PER_FILE {
                self.dispatch(zip)?;
            }
        }
        Ok(())
    }

    fn dispatch(&mut self, zip: &mut ZipWriter<impl Write + Seek>) -> Result<()> {
        if self.in_flight.len() == self.limit {
            self.collect_oldest(zip)?;
        }
        let pending = std::mem::replace(&mut self.pending, self.spare.pop().unwrap_or_default());
        let name = format!("notes/notes-{:05}.bin", self.files);
        let first = self.written;
        self.written += pending.notes;
        self.files += 1;
        self.in_flight
            .push_back(thread::spawn(move || pack(name, first, pending)));
        Ok(())
    }

    fn collect_oldest(&mut self, zip: &mut ZipWriter<impl Write + Seek>) -> Result<()> {
        let Some(handle) = self.in_flight.pop_front() else {
            return Ok(());
        };
        let Ok(packed) = handle.join() else {
            bail!("note file compression thread panicked");
        };
        let mut packed = packed?;
        let mut archive = ZipArchive::new(Cursor::new(packed.zip))?;
        zip.raw_copy_file(archive.by_index_raw(0)?)?;
        packed.spent.clear();
        self.spare.push(packed.spent);
        Ok(())
    }

    fn flush(&mut self, zip: &mut ZipWriter<impl Write + Seek>) -> Result<()> {
        if self.pending.notes > 0 {
            self.dispatch(zip)?;
        }
        while !self.in_flight.is_empty() {
            self.collect_oldest(zip)?;
        }
        Ok(())
    }
}

/// Writes a single-part `.thr` one section at a time, in play order.
/// Layout follows the engine's `ThrChart.hx` and a chart saved by Threadripper Engine.
pub(crate) struct ThrWriter {
    zip: ZipWriter<BufWriter<fs::File>>,
    path: PathBuf,
    precision: f64,
    notes: NoteFiles,
    table: Vec<u8>,
    sections: usize,
    total: u64,
    max_lane: u16,
    first_time: Option<f64>,
    last_time: f64,
}

impl ThrWriter {
    pub(crate) fn create(path: &Path, precision: f64) -> Result<Self> {
        let file =
            fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        Ok(Self {
            zip: ZipWriter::new(BufWriter::with_capacity(1 << 20, file)),
            path: path.to_path_buf(),
            precision,
            notes: NoteFiles::new(),
            table: Vec::new(),
            sections: 0,
            total: 0,
            max_lane: 0,
            first_time: None,
            last_time: 0.0,
        })
    }

    pub(crate) fn total(&self) -> u64 {
        self.total
    }

    /// `notes` pairs each note with the number of times it is stacked.
    pub(crate) fn push_section(
        &mut self,
        section: &Section,
        notes: &[(ChartNote, u32)],
    ) -> Result<()> {
        let mut count = 0u64;
        for (note, copies) in notes {
            let record = note_record(note, section, self.precision);
            self.observe(&record);
            count += u64::from(*copies);
            self.notes
                .push(&mut self.zip, record, *copies as usize)?;
        }
        self.end_section(section, count);
        Ok(())
    }

    fn observe(&mut self, record: &NoteRecord) {
        let time = f64::from_le_bytes(record[..8].try_into().unwrap());
        self.first_time.get_or_insert(time);
        self.last_time = self.last_time.max(time);
        self.max_lane = self
            .max_lane
            .max(u16::from_le_bytes([record[12], record[13]]));
    }

    fn end_section(&mut self, section: &Section, count: u64) {
        let flags = SEC_ALL_PRESENT
            | if section.must_hit_section { SEC_MUST } else { 0 }
            | if section.bpm_change { SEC_CHANGE_BPM } else { 0 }
            | if section.alt_anim { SEC_ALT } else { 0 };
        self.table
            .extend_from_slice(&(self.total as f64).to_le_bytes());
        self.table.extend_from_slice(&(count as u32).to_le_bytes());
        self.table.extend_from_slice(&flags.to_le_bytes());
        self.table.extend_from_slice(&4.0f64.to_le_bytes());
        self.table
            .extend_from_slice(&section.chart_bpm.to_le_bytes());
        self.table
            .extend_from_slice(&((count >> 32) as u32).to_le_bytes());
        self.table.extend_from_slice(&[0; 4]);
        self.sections += 1;
        self.total += count;
    }

    pub(crate) fn finish(mut self, metadata: &SongMetadata<'_>) -> Result<u64> {
        if self.total == 0 {
            bail!("no playable notes to write");
        }
        self.notes.flush(&mut self.zip)?;
        let stem = self
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("chart");

        let head = header(SECTIONS_MAGIC, SECTION_BYTES, self.sections, 0, 0);
        write_entry(
            &mut self.zip,
            "notes/sections.bin",
            CompressionMethod::Zstd,
            &[&head, &self.table],
        )?;

        let events = serde_json::to_vec(&json!({ "song": { "events": [] } }))?;
        write_entry(
            &mut self.zip,
            &format!("{stem}-events.json"),
            CompressionMethod::Stored,
            &[&events],
        )?;

        let mut song = serde_json::to_value(metadata)?;
        song["keyCount"] = json!(KEY_COUNT);
        song["format"] = json!("psych_v1_convert");
        let meta = serde_json::to_vec(&json!({
            "tbl": {
                "format": 1,
                "minReader": 1,
                "madeBy": "SNIFF",
                "method": "Zstd",
                "compression": "Normal",
                "filter": true,
                "parts": [{
                    "name": stem,
                    "prefix": "",
                    "keyCount": KEY_COUNT,
                    "noteCount": self.total,
                    "sectionCount": self.sections,
                    "noteFiles": self.notes.files,
                    "notesPerFile": NOTES_PER_FILE,
                    "playOrder": true,
                    "types": [null, "Alt Animation"],
                    "maxLane": self.max_lane,
                    "firstTime": self.first_time.unwrap_or(0.0),
                    "lastTime": self.last_time,
                    "extras": 0,
                    "exactLengths": 0,
                }],
            },
            "song": song,
        }))?;
        write_entry(
            &mut self.zip,
            &format!("{stem}-metadata.json"),
            CompressionMethod::Deflated,
            &[&meta],
        )?;

        self.zip
            .finish()?
            .flush()
            .with_context(|| format!("writing {}", self.path.display()))?;
        Ok(self.total)
    }

    /// Renders whole sections in parallel, then writes them in order.
    pub(crate) fn push_sections(&mut self, sections: &mut [Section]) -> Result<()> {
        let precision = self.precision;
        let rendered: Vec<Vec<NoteRecord>> = sections
            .par_iter_mut()
            .map(|section| {
                std::mem::take(&mut section.notes)
                    .iter()
                    .map(|note| note_record(note, section, precision))
                    .collect()
            })
            .collect();
        for (section, records) in sections.iter().zip(rendered) {
            for record in &records {
                self.observe(record);
                self.notes.push(&mut self.zip, *record, 1)?;
            }
            self.end_section(section, records.len() as u64);
        }
        Ok(())
    }
}

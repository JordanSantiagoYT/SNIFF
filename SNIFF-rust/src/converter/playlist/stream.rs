use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{bail, Context, Result};
use memmap2::Mmap;
use num_format::{Locale, ToFormattedString};
use rayon::prelude::*;
use serde::Serialize;

use super::{effective_period, pick_lane, pitch_homes, shuffled_homes, taken, Owner, Playlist, CLIP_MUTED};
use crate::converter::{
    chart_bin::{weighted_section_keys, ChartBinStream},
    chart::{
        build_note_json, build_pitch_lookup, resolve_must_hit_sections, resolve_section_timing,
        round_num, ChartNote, Section, SectionJson, SongMetadata, BPM_SPEED_PRECISION,
    },
    flp::{
        FlNote, PITCH_ALT_ANIM, PITCH_BPM_CHANGE, PITCH_MUST_HIT_FALSE, PITCH_MUST_HIT_TRUE,
    },
    thr::ThrWriter,
    types::{
        ChannelInfo, ChannelRole, ConversionPreset, OutputFormat, PlaylistInfo, Progress, Side, Stats,
        PROGRESS_BATCH,
    },
};

#[derive(Clone, Copy, Debug, Default)]
pub struct StreamOptions {
    pub trim_overlaps: bool,
    pub dedupe_stacked: bool,
}

const SNIFF: usize = 0;
const BF: usize = 1;
const OPP: usize = 2;

#[derive(Clone, Copy)]
struct Weighted {
    note: FlNote,
    count: u32,
}

trait Positioned {
    fn position(&self) -> u32;
}

impl Positioned for FlNote {
    fn position(&self) -> u32 {
        self.position
    }
}

impl Positioned for Weighted {
    fn position(&self) -> u32 {
        self.note.position
    }
}

fn collapse(mut notes: Vec<FlNote>) -> Vec<Weighted> {
    notes.sort_unstable_by_key(|n| (n.position, n.key, n.length, n.velocity, n.portamento));
    let mut collapsed: Vec<Weighted> = Vec::new();
    for note in notes {
        match collapsed.last_mut() {
            Some(last)
                if last.note.position == note.position
                    && last.note.key == note.key
                    && last.note.length == note.length
                    && last.note.velocity == note.velocity
                    && last.note.portamento == note.portamento =>
            {
                last.count += 1
            }
            _ => collapsed.push(Weighted { note, count: 1 }),
        }
    }
    collapsed
}

const BIN_BATCH_NOTES: usize = 1 << 18;
const BIN_BATCH_SECTIONS: usize = 1024;

fn chart_pairs(
    weighted: &[Weighted],
    section: &Section,
    lookup: &[Option<(u8, bool)>; 256],
    alt_marker_pitch: u8,
    dedupe_stacked: bool,
    sorted: bool,
) -> Vec<(ChartNote, u32)> {
    let mut pairs: Vec<(ChartNote, u32)> = Vec::with_capacity(weighted.len());
    for entry in weighted {
        let note = &entry.note;
        if is_marker(note.key, alt_marker_pitch) {
            continue;
        }
        let Some((direction, player)) = lookup[note.key as usize] else {
            continue;
        };
        pairs.push((
            ChartNote {
                position: note.position,
                length: note.length,
                direction,
                player,
                portamento: note.portamento,
                force_sustain: note.velocity < 64,
            },
            entry.count,
        ));
    }
    let must_hit = section.must_hit_section;
    let data_of = |n: &ChartNote| n.direction + if n.player != must_hit { 4 } else { 0 };
    if dedupe_stacked {
        let identity = |entry: &(ChartNote, u32)| {
            let n = &entry.0;
            (n.position, data_of(n), n.length, n.portamento, n.force_sustain)
        };
        pairs.par_sort_unstable_by_key(identity);
        pairs.dedup_by_key(|entry| identity(entry));
        for entry in &mut pairs {
            entry.1 = 1;
        }
    } else if sorted {
        pairs.par_sort_unstable_by(|a, b| {
            a.0.position
                .cmp(&b.0.position)
                .then(data_of(&a.0).cmp(&data_of(&b.0)))
        });
    }
    pairs
}

const SLICE_NOTES: usize = 32_768;
const SLICES_PER_GROUP: usize = 64;

struct PreparedPattern {
    period: u64,
    explicit_length: bool,
    notes: [Vec<Weighted>; 3],
    prefix: [Vec<u64>; 3],
    markers: Vec<Weighted>,
    pitches: [BTreeSet<u8>; 3],
}

fn is_marker(key: u8, alt_marker_pitch: u8) -> bool {
    key == alt_marker_pitch
        || matches!(
            key,
            PITCH_BPM_CHANGE | PITCH_ALT_ANIM | PITCH_MUST_HIT_TRUE | PITCH_MUST_HIT_FALSE
        )
}

impl PreparedPattern {
    fn build(
        playlist: &Playlist<'_>,
        id: u16,
        role_of: &impl Fn(u16) -> ChannelRole,
        alt_marker_pitch: u8,
    ) -> Result<Self> {
        let source = playlist.pattern_notes(id)?;
        let mut raw: [Vec<FlNote>; 3] = Default::default();
        for (channel, list) in source.channels {
            let slot = match role_of(channel) {
                ChannelRole::Sniff => SNIFF,
                ChannelRole::Bf => BF,
                ChannelRole::Opponent => OPP,
                ChannelRole::Skip => continue,
            };
            raw[slot].extend(list);
        }
        let pitches = std::array::from_fn(|slot| raw[slot].iter().map(|n| n.key).collect());
        let notes: [Vec<Weighted>; 3] = raw.map(collapse);
        let prefix = std::array::from_fn(|slot| {
            let mut running = 0u64;
            let mut sums = Vec::with_capacity(notes[slot].len() + 1);
            sums.push(0);
            for weighted in &notes[slot] {
                running += u64::from(weighted.count);
                sums.push(running);
            }
            sums
        });
        let markers = notes[SNIFF]
            .iter()
            .copied()
            .filter(|w| is_marker(w.note.key, alt_marker_pitch))
            .collect();
        Ok(Self {
            period: source.period,
            explicit_length: source.explicit_length,
            notes,
            prefix,
            markers,
            pitches,
        })
    }

    fn is_empty(&self) -> bool {
        self.notes.iter().all(Vec::is_empty)
    }

    fn period_for(&self, clip: &TimelineClip) -> u64 {
        effective_period(self.period, self.explicit_length, clip.length())
    }
}

#[derive(Clone, Copy)]
struct TimelineClip {
    position: u64,
    window_start: u64,
    window_end: u64,
    pattern: u16,
}

impl TimelineClip {
    fn length(&self) -> u64 {
        self.window_end - self.window_start
    }

    fn end(&self) -> u64 {
        self.position + self.length()
    }
}

fn trim_overlaps(clips: Vec<TimelineClip>) -> Vec<TimelineClip> {
    let mut by_pattern: HashMap<u16, Vec<TimelineClip>> = HashMap::new();
    for clip in clips {
        by_pattern.entry(clip.pattern).or_default().push(clip);
    }
    let mut trimmed = Vec::new();
    for (_, mut list) in by_pattern {
        list.sort_by(|a, b| {
            a.position
                .cmp(&b.position)
                .then(b.length().cmp(&a.length()))
        });
        let mut cursor: Option<u64> = None;
        for clip in list {
            let end = clip.end();
            let effective = cursor.map_or(clip.position, |c| c.max(clip.position));
            if end > effective {
                trimmed.push(TimelineClip {
                    position: effective,
                    window_start: clip.window_start + (effective - clip.position),
                    ..clip
                });
            }
            cursor = Some(cursor.map_or(end, |c| c.max(end)));
        }
    }
    trimmed
}

struct Sweep {
    clips: Vec<TimelineClip>,
    next: usize,
    active: Vec<usize>,
}

impl Sweep {
    fn new(mut clips: Vec<TimelineClip>) -> Self {
        clips.sort_by_key(|clip| clip.position);
        Self {
            clips,
            next: 0,
            active: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.next = 0;
        self.active.clear();
    }

    fn advance(&mut self, start: u64, end: u64) {
        while self.next < self.clips.len() && self.clips[self.next].position < end {
            self.active.push(self.next);
            self.next += 1;
        }
        let clips = &self.clips;
        self.active.retain(|&index| clips[index].end() > start);
    }
}

fn repeats(
    clip: &TimelineClip,
    period: u64,
    start: u64,
    end: u64,
) -> impl DoubleEndedIterator<Item = (u64, u64, u64)> {
    let low = start.max(clip.position);
    let high = end.min(clip.end());
    let (window_low, window_high) = if period > 0 && low < high {
        (
            clip.window_start + (low - clip.position),
            clip.window_start + (high - clip.position),
        )
    } else {
        (0, 0)
    };
    let first = if period > 0 {
        window_low / period * period
    } else {
        0
    };
    let count = if window_high > first {
        (window_high - first).div_ceil(period.max(1))
    } else {
        0
    };
    (0..count).map(move |index| {
        let repeat_start = first + index * period;
        (
            repeat_start,
            window_low.saturating_sub(repeat_start),
            window_high - repeat_start,
        )
    })
}

fn window_range<T: Positioned>(notes: &[T], low: u64, high: u64) -> (usize, usize) {
    let from = notes.partition_point(|note| u64::from(note.position()) < low);
    let to = notes.partition_point(|note| u64::from(note.position()) < high);
    (from, to)
}

fn window_slice<T: Positioned>(notes: &[T], low: u64, high: u64) -> &[T] {
    let (from, to) = window_range(notes, low, high);
    &notes[from..to]
}

fn timeline_position(clip: &TimelineClip, repeat_start: u64, note: &FlNote) -> u64 {
    clip.position + repeat_start + u64::from(note.position) - clip.window_start
}

fn last_note_position(pattern: &PreparedPattern, clip: &TimelineClip) -> Option<u64> {
    let mut best = None;
    for notes in &pattern.notes {
        if notes.is_empty() {
            continue;
        }
        for (repeat_start, low, high) in
            repeats(clip, pattern.period_for(clip), clip.position, clip.end()).rev()
        {
            if let Some(weighted) = window_slice(notes, low, high).last() {
                best = best.max(Some(timeline_position(clip, repeat_start, &weighted.note)));
                break;
            }
        }
    }
    best
}

fn expand_into(
    pattern: &PreparedPattern,
    slot: usize,
    clip: &TimelineClip,
    start: u64,
    end: u64,
    out: &mut Vec<Weighted>,
) -> Result<()> {
    for (repeat_start, low, high) in repeats(clip, pattern.period_for(clip), start, end) {
        for weighted in window_slice(&pattern.notes[slot], low, high) {
            let note = &weighted.note;
            let local = repeat_start + u64::from(note.position);
            let position = u32::try_from(timeline_position(clip, repeat_start, note))
                .context("a playlist note lands past the 32-bit tick range")?;
            let length = u64::from(note.length).min(clip.window_end - local) as u32;
            out.push(Weighted {
                note: FlNote {
                    position,
                    length,
                    ..*note
                },
                count: weighted.count,
            });
        }
    }
    Ok(())
}

fn count_in(pattern: &PreparedPattern, slot: usize, clip: &TimelineClip, start: u64, end: u64) -> usize {
    repeats(clip, pattern.period_for(clip), start, end)
        .map(|(_, low, high)| {
            let (from, to) = window_range(&pattern.notes[slot], low, high);
            (pattern.prefix[slot][to] - pattern.prefix[slot][from]) as usize
        })
        .sum()
}

struct LaneState {
    owners: [Option<Owner>; 4],
    previous: Vec<(u8, u8)>,
    current: Vec<(u8, u8)>,
}

impl LaneState {
    fn new() -> Self {
        Self {
            owners: [None; 4],
            previous: Vec::new(),
            current: Vec::new(),
        }
    }

    fn assign(
        &mut self,
        notes: &mut [Weighted],
        lane_pitches: [u8; 4],
        homes: &[u8; 256],
        hold_ticks: u32,
    ) {
        notes.sort_unstable_by_key(|w| (w.note.position, w.note.key));
        let mut owners = self.owners;
        let mut previous = std::mem::take(&mut self.previous);
        let mut current = std::mem::take(&mut self.current);

        for chord in notes.chunk_by_mut(|a, b| a.note.position == b.note.position) {
            let position = chord[0].note.position;
            let held = |owner: &Option<Owner>, lane: u8| {
                owner.filter(|o| taken(&previous, lane) || position - o.last_hit <= hold_ticks)
            };

            current.clear();
            for note in chord.iter() {
                let owned = (0..4u8).find(|&lane| {
                    held(&owners[usize::from(lane)], lane).is_some_and(|o| o.pitch == note.note.key)
                });
                if let Some(lane) = owned {
                    if !current.contains(&(note.note.key, lane)) {
                        current.push((note.note.key, lane));
                    }
                }
            }
            for note in chord.iter_mut() {
                let pitch = note.note.key;
                let lane = match current.iter().find(|(used, _)| *used == pitch) {
                    Some(&(_, lane)) => lane,
                    None => {
                        let active: [Option<Owner>; 4] =
                            std::array::from_fn(|lane| held(&owners[lane], lane as u8));
                        let home = homes[usize::from(pitch)];
                        let lane = pick_lane(pitch, home, &current, &previous, &active);
                        current.push((pitch, lane));
                        lane
                    }
                };
                note.note.key = lane_pitches[usize::from(lane)];
            }

            for &(pitch, lane) in &current {
                for owner in &mut owners {
                    if owner.is_some_and(|o| o.pitch == pitch) {
                        *owner = None;
                    }
                }
                owners[usize::from(lane)] = Some(Owner {
                    pitch,
                    last_hit: position,
                });
            }
            std::mem::swap(&mut previous, &mut current);
        }

        self.owners = owners;
        self.previous = previous;
        self.current = current;
    }
}

#[derive(Serialize)]
struct Header<'a> {
    song: &'a str,
    bpm: f64,
    speed: f64,
    #[serde(rename = "needsVoices")]
    needs_voices: bool,
    player1: &'a str,
    player2: &'a str,
    #[serde(rename = "gfVersion")]
    gf_version: &'a str,
    #[serde(rename = "songCredit", skip_serializing_if = "str::is_empty")]
    song_creator: &'a str,
    stage: &'a str,
    #[serde(rename = "validScore")]
    valid_score: bool,
}

struct OutputNames {
    directory: PathBuf,
    stem: String,
    extension: String,
}

impl OutputNames {
    fn new(output: &Path) -> Self {
        Self {
            directory: output.parent().map(Path::to_path_buf).unwrap_or_default(),
            stem: output
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("chart")
                .to_owned(),
            extension: output
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("json")
                .to_owned(),
        }
    }

    fn path(&self, kind: &str, file_index: usize) -> PathBuf {
        let split = if file_index == 0 {
            String::new()
        } else {
            format!("_{}", file_index + 1)
        };
        self.directory
            .join(format!("{}{kind}{split}.{}", self.stem, self.extension))
    }
}

struct OpenFile {
    writer: BufWriter<fs::File>,
    wrote_section: bool,
    notes: u64,
}

struct SongInfo<'a> {
    song: &'a str,
    speed: f64,
    preset: &'a ConversionPreset,
}

fn open_file(
    names: &OutputNames,
    file_index: usize,
    first_section_bpm: f64,
    info: &SongInfo<'_>,
) -> Result<OpenFile> {
    let preset = info.preset;
    let bpm = round_num(first_section_bpm, BPM_SPEED_PRECISION);
    let speed = round_num(info.speed, BPM_SPEED_PRECISION);

    let chart_path = if preset.split_metadata {
        names.path("-chart", file_index)
    } else {
        names.path("", file_index)
    };
    let file = fs::File::create(&chart_path)
        .with_context(|| format!("creating {}", chart_path.display()))?;
    let mut writer = BufWriter::with_capacity(16 * 1024 * 1024, file);

    if preset.split_metadata {
        let metadata_path = names.path("-metadata", file_index);
        let metadata_file = fs::File::create(&metadata_path)
            .with_context(|| format!("creating {}", metadata_path.display()))?;
        let mut metadata_writer = BufWriter::new(metadata_file);
        let metadata = SongMetadata {
            song: info.song,
            bpm,
            speed,
            needs_voices: preset.needs_voices,
            player1: &preset.player1,
            player2: &preset.player2,
            gf_version: &preset.gf_version,
            song_creator: &preset.song_creator,
            stage: &preset.stage,
            valid_score: true,
        };
        serde_json::to_writer(&mut metadata_writer, &[metadata])?;
        metadata_writer
            .flush()
            .with_context(|| format!("writing {}", metadata_path.display()))?;
        writer.write_all(b"[{\"notes\":[")?;
    } else {
        let header = Header {
            song: info.song,
            bpm,
            speed,
            needs_voices: preset.needs_voices,
            player1: &preset.player1,
            player2: &preset.player2,
            gf_version: &preset.gf_version,
            song_creator: &preset.song_creator,
            stage: &preset.stage,
            valid_score: true,
        };
        let mut text = serde_json::to_string(&header)?;
        text.pop();
        writer.write_all(b"{\"song\":")?;
        writer.write_all(text.as_bytes())?;
        writer.write_all(b",\"notes\":[")?;
    }

    Ok(OpenFile {
        writer,
        wrote_section: false,
        notes: 0,
    })
}

fn close_file(mut file: OpenFile, preset: &ConversionPreset) -> Result<()> {
    file.writer.write_all(if preset.split_metadata {
        b"]}]"
    } else {
        b"]}}"
    })?;
    file.writer.flush().context("writing chart output")?;
    Ok(())
}

fn section_frame(section: &Section) -> Result<(String, String)> {
    let text = serde_json::to_string(&SectionJson {
        section_notes: Vec::new(),
        length_in_steps: 16,
        must_hit_section: section.must_hit_section,
        change_bpm: section.bpm_change.then_some(true),
        bpm: section.bpm_change.then_some(section.chart_bpm),
        alt_anim: section.alt_anim.then_some(true),
    })?;
    let split = text.find("[]").context("unexpected section JSON shape")? + 1;
    Ok((text[..split].to_owned(), text[split..].to_owned()))
}

fn write_section(
    file: &mut OpenFile,
    section: &Section,
    notes: &[ChartNote],
    trim_sustains: bool,
    precision: f64,
) -> Result<()> {
    let (prefix, suffix) = section_frame(section)?;
    if file.wrote_section {
        file.writer.write_all(b",")?;
    }
    file.wrote_section = true;
    file.writer.write_all(prefix.as_bytes())?;

    let alt = section.alt;
    let must_hit = section.must_hit_section;
    let start_time_ms = section.start_time_ms;
    let start_tick = section.start_tick;
    let ms_per_pulse = section.ms_per_pulse;
    let ms_per_step = section.ms_per_step;
    let threshold_ms = section.threshold_ms;

    let mut wrote_slice = false;
    for group in notes.chunks(SLICE_NOTES * SLICES_PER_GROUP) {
        let rendered: Vec<Vec<u8>> = group
            .par_chunks(SLICE_NOTES)
            .map(|slice| -> Result<Vec<u8>> {
                let mut buffer = Vec::with_capacity(slice.len() * 28);
                for (index, note) in slice.iter().enumerate() {
                    if index > 0 {
                        buffer.push(b',');
                    }
                    let json = build_note_json(
                        ChartNote {
                            position: note.position,
                            length: note.length,
                            direction: note.direction,
                            player: note.player,
                            portamento: note.portamento,
                            force_sustain: note.force_sustain,
                        },
                        alt,
                        must_hit,
                        trim_sustains,
                        precision,
                        start_time_ms,
                        start_tick,
                        ms_per_pulse,
                        ms_per_step,
                        threshold_ms,
                    );
                    serde_json::to_writer(&mut buffer, &json)?;
                }
                Ok(buffer)
            })
            .collect::<Result<_>>()?;
        for part in rendered {
            if wrote_slice {
                file.writer.write_all(b",")?;
            }
            wrote_slice = true;
            file.writer.write_all(&part)?;
        }
    }

    file.writer.write_all(suffix.as_bytes())?;
    file.notes += notes.len() as u64;
    Ok(())
}

fn lane_pitches_for(preset: &ConversionPreset, side: Side) -> Result<[u8; 4]> {
    let mut lanes = [0u8; 4];
    for (direction, pitch) in lanes.iter_mut().enumerate() {
        *pitch = preset
            .mapping
            .iter()
            .find(|m| m.side == side && usize::from(m.direction) == direction)
            .with_context(|| format!("pitch mapping has no {side:?} direction {direction}"))?
            .pitch;
    }
    Ok(lanes)
}

struct ChannelWindows {
    notes: Vec<FlNote>,
    bpm_markers: Vec<FlNote>,
}

pub(super) fn inspect_playlist_lazy(
    path: &Path,
    skip_muted: bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<PlaylistInfo> {
    progress(Progress::Stage("Reading FLP"));
    let file = fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let bytes = unsafe { Mmap::map(&file) }
        .with_context(|| format!("mapping {}", path.display()))?;
    let playlist = Playlist::parse_reporting(&bytes, progress)?;
    progress(Progress::Stage("Counting channel notes"));
    playlist_info(&playlist, skip_muted, progress)
}

fn payload_bytes(playlist: &Playlist<'_>, pattern: u16) -> u64 {
    playlist.patterns.get(&pattern).map_or(0, |pattern| {
        pattern.payloads.iter().map(|p| p.len() as u64).sum()
    })
}

pub(super) fn playlist_info(
    playlist: &Playlist<'_>,
    skip_muted: bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<PlaylistInfo> {
    let is_skipped = |clip: &super::Clip| {
        skip_muted && (clip.flags & CLIP_MUTED != 0 || playlist.muted_tracks.contains(&clip.track))
    };
    let wanted: BTreeSet<u16> = playlist
        .clips
        .iter()
        .filter(|clip| !is_skipped(clip))
        .map(|clip| clip.pattern)
        .collect();
    let total_bytes: u64 = wanted.iter().map(|&id| payload_bytes(playlist, id)).sum();
    let mut counted_bytes = 0u64;
    progress(Progress::Bytes {
        done: 0,
        total: total_bytes,
    });

    let mut patterns: HashMap<u16, (u64, bool, BTreeMap<u16, ChannelWindows>)> = HashMap::new();
    let mut totals: BTreeMap<u16, (usize, usize)> = BTreeMap::new();
    for clip in &playlist.clips {
        let muted = clip.flags & CLIP_MUTED != 0 || playlist.muted_tracks.contains(&clip.track);
        if skip_muted && muted {
            continue;
        }
        if !patterns.contains_key(&clip.pattern) {
            let source = playlist.pattern_notes(clip.pattern)?;
            let channels = source
                .channels
                .into_iter()
                .map(|(channel, mut notes)| {
                    notes.sort_by_key(|note| note.position);
                    let bpm_markers = notes
                        .iter()
                        .copied()
                        .filter(|note| note.key == PITCH_BPM_CHANGE)
                        .collect();
                    (channel, ChannelWindows { notes, bpm_markers })
                })
                .collect();
            patterns.insert(clip.pattern, (source.period, source.explicit_length, channels));
            counted_bytes += payload_bytes(playlist, clip.pattern);
            progress(Progress::Bytes {
                done: counted_bytes,
                total: total_bytes,
            });
        }
        let (period, explicit_length, channels) = &patterns[&clip.pattern];
        let window_start = u64::from(clip.start_offset);
        let timeline = TimelineClip {
            position: u64::from(clip.position),
            window_start,
            window_end: window_start + u64::from(clip.length),
            pattern: clip.pattern,
        };
        for (channel, windows) in channels {
            let entry = totals.entry(*channel).or_default();
            for (_, low, high) in repeats(
                &timeline,
                effective_period(*period, *explicit_length, timeline.length()),
                timeline.position,
                timeline.end(),
            ) {
                entry.0 += window_slice(&windows.notes, low, high).len();
                entry.1 += window_slice(&windows.bpm_markers, low, high).len();
            }
        }
    }

    let channels = totals
        .into_iter()
        .filter(|(_, (notes, _))| *notes > 0)
        .map(|(id, (notes, bpm_markers))| ChannelInfo {
            id,
            name: playlist
                .channels
                .get(&id)
                .map_or_else(|| format!("Channel {id}"), |names| names.pick(id)),
            notes,
            bpm_markers,
        })
        .collect();
    let mut clip_flags: Vec<u16> = playlist.clips.iter().map(|c| c.flags).collect();
    clip_flags.sort_unstable();
    clip_flags.dedup();
    Ok(PlaylistInfo {
        arrangement: playlist.arrangement_name.clone(),
        bpm: playlist.bpm,
        clip_flags,
        skip_muted,
        channels,
    })
}

fn flush_bin_batch(
    builder: &mut ChartBinStream,
    pending: &mut Vec<(usize, Vec<Weighted>)>,
    sections: &[Section],
    lookup: &[Option<(u8, bool)>; 256],
    alt_marker_pitch: u8,
    dedupe_stacked: bool,
    total_written: &mut u64,
) -> Result<()> {
    let keeps_sustains = builder.keeps_sustains();
    let results: Vec<Result<(u64, Vec<(u128, u64)>)>> = pending
        .par_iter()
        .map(|(index, weighted)| {
            let section = &sections[*index];
            let pairs = chart_pairs(weighted, section, lookup, alt_marker_pitch, dedupe_stacked, false);
            let count = pairs.iter().map(|entry| u64::from(entry.1)).sum();
            Ok((count, weighted_section_keys(section, &pairs, keeps_sustains)?))
        })
        .collect();
    pending.clear();
    for result in results {
        let (count, keys) = result?;
        builder.absorb(keys);
        *total_written += count;
    }
    Ok(())
}

pub fn convert_playlist_streaming(
    input: &Path,
    output: &Path,
    preset: &ConversionPreset,
    options: &StreamOptions,
    split_threshold: Option<u64>,
    progress: &mut dyn FnMut(Progress),
) -> Result<Stats> {
    let started = Instant::now();
    if !preset.bpm_multiplier.is_finite() || preset.bpm_multiplier <= 0.0 {
        bail!("BPM multiplier must be a positive number");
    }

    progress(Progress::Stage("Reading FLP"));
    let file = fs::File::open(input).with_context(|| format!("opening {}", input.display()))?;
    let bytes = unsafe { Mmap::map(&file) }
        .with_context(|| format!("mapping {}", input.display()))?;
    let playlist = Playlist::parse_reporting(&bytes, progress)?;
    let flp_bpm = playlist
        .bpm
        .or(preset.base_bpm_override)
        .context("No tempo event found — enable 'Override starting BPM' and set a BPM")?;
    let ppq = playlist.ppq;
    let section_ticks = u64::from(ppq) * 4;
    let hold_ticks = u32::from(ppq);

    let role_of = |channel: u16| {
        preset
            .channel_roles
            .iter()
            .find(|(c, _)| *c == channel)
            .map_or(ChannelRole::Skip, |(_, role)| *role)
    };

    let is_skipped = |clip: &super::Clip| {
        preset.skip_muted
            && (clip.flags & CLIP_MUTED != 0 || playlist.muted_tracks.contains(&clip.track))
    };
    let wanted: BTreeSet<u16> = playlist
        .clips
        .iter()
        .filter(|clip| !is_skipped(clip))
        .map(|clip| clip.pattern)
        .collect();
    let prepare_total: u64 = wanted.iter().map(|&id| payload_bytes(&playlist, id)).sum();
    let mut prepared_bytes = 0u64;
    progress(Progress::Stage("Preparing patterns"));
    progress(Progress::Bytes {
        done: 0,
        total: prepare_total,
    });

    let mut patterns: HashMap<u16, PreparedPattern> = HashMap::new();
    let mut clips = Vec::new();
    let mut has_sniff = false;
    for clip in &playlist.clips {
        let muted = clip.flags & CLIP_MUTED != 0 || playlist.muted_tracks.contains(&clip.track);
        if preset.skip_muted && muted {
            continue;
        }
        if !patterns.contains_key(&clip.pattern) {
            let prepared =
                PreparedPattern::build(&playlist, clip.pattern, &role_of, preset.alt_marker_pitch)?;
            patterns.insert(clip.pattern, prepared);
            prepared_bytes += payload_bytes(&playlist, clip.pattern);
            progress(Progress::Bytes {
                done: prepared_bytes,
                total: prepare_total,
            });
        }
        let pattern = &patterns[&clip.pattern];
        has_sniff |= !pattern.notes[SNIFF].is_empty();
        let window_start = u64::from(clip.start_offset);
        let window_end = window_start + u64::from(clip.length);
        if pattern.period == 0 || window_end == window_start || pattern.is_empty() {
            continue;
        }
        clips.push(TimelineClip {
            position: u64::from(clip.position),
            window_start,
            window_end,
            pattern: clip.pattern,
        });
    }
    if options.trim_overlaps {
        clips = trim_overlaps(clips);
    }
    let auto_camera = !has_sniff;

    let mut last_position = None;
    for clip in &clips {
        last_position = last_position.max(last_note_position(&patterns[&clip.pattern], clip));
    }
    let Some(last_position) = last_position else {
        bail!("no notes: give at least one channel a role other than Skip");
    };
    u32::try_from(last_position).context("a playlist note lands past the 32-bit tick range")?;
    let section_count = (last_position / section_ticks + 1) as usize;

    progress(Progress::Stage("Scanning markers"));
    let mut sections: Vec<Section> = Vec::new();
    sections.resize_with(section_count, Section::default);

    for clip in &clips {
        let pattern = &patterns[&clip.pattern];
        for (repeat_start, low, high) in repeats(clip, pattern.period_for(clip), clip.position, clip.end()) {
            for weighted in window_slice(&pattern.markers, low, high) {
                let note = &weighted.note;
                let position = u32::try_from(timeline_position(clip, repeat_start, note))
                    .context("a playlist note lands past the 32-bit tick range")?;
                let section = &mut sections[(u64::from(position) / section_ticks) as usize];
                match note.key {
                    key if key == preset.alt_marker_pitch => section.alt = true,
                    PITCH_BPM_CHANGE => section.bpm_change = true,
                    PITCH_ALT_ANIM => section.alt_anim = true,
                    PITCH_MUST_HIT_TRUE => section.record_must_hit_marker(position, true),
                    PITCH_MUST_HIT_FALSE => section.record_must_hit_marker(position, false),
                    _ => {}
                }
            }
        }
    }

    let mut sweep = Sweep::new(clips);
    let mut total_raw_notes = 0usize;
    let mut on_bf = false;
    for (index, section) in sections.iter_mut().enumerate() {
        let start = index as u64 * section_ticks;
        let end = start + section_ticks;
        sweep.advance(start, end);
        let mut counts = [0usize; 3];
        for &active in &sweep.active {
            let clip = &sweep.clips[active];
            let pattern = &patterns[&clip.pattern];
            for (slot, count) in counts.iter_mut().enumerate() {
                *count += count_in(pattern, slot, clip, start, end);
            }
        }
        total_raw_notes += counts.iter().sum::<usize>();
        if auto_camera {
            let (bf, opponent) = (counts[BF], counts[OPP]);
            if bf != opponent && (bf > opponent) != on_bf {
                on_bf = bf > opponent;
                section.record_must_hit_marker(start as u32, on_bf);
            }
        }
    }

    let base_bpm = preset.base_bpm_override.unwrap_or(flp_bpm);
    let chart_bpm = base_bpm * preset.bpm_multiplier;
    let speed = preset.speed.unwrap_or(chart_bpm / 50.0);
    let precision = 10_f64.powi(preset.decimals.min(13) as i32);
    let pulses_per_section = ppq as f64 * 4.0;

    resolve_must_hit_sections(&mut sections);
    resolve_section_timing(
        &mut sections,
        pulses_per_section,
        ppq,
        base_bpm,
        preset.bpm_multiplier,
        preset.sustain_threshold_steps,
        &preset.bpm_changes,
    )?;

    sweep.reset();
    let has_forced = patterns.values().any(|p| !p.notes[BF].is_empty() || !p.notes[OPP].is_empty());
    let homes = if !has_forced {
        pitch_homes()
    } else if preset.random_lanes {
        let mut used: BTreeSet<u8> = BTreeSet::new();
        for clip in &sweep.clips {
            let pattern = &patterns[&clip.pattern];
            for slot in [BF, OPP] {
                for (_, low, high) in repeats(clip, pattern.period_for(clip), clip.position, clip.end()) {
                    let slice = window_slice(&pattern.notes[slot], low, high);
                    if slice.len() == pattern.notes[slot].len() {
                        used.extend(&pattern.pitches[slot]);
                    } else {
                        used.extend(slice.iter().map(|w| w.note.key));
                    }
                }
            }
        }
        let representatives: Vec<FlNote> = used
            .into_iter()
            .map(|key| FlNote {
                position: 0,
                length: 0,
                key,
                velocity: 100,
                portamento: false,
            })
            .collect();
        shuffled_homes(representatives.iter(), preset.lane_seed)
    } else {
        pitch_homes()
    };
    let bf_lanes = if patterns.values().any(|p| !p.notes[BF].is_empty()) {
        lane_pitches_for(preset, Side::Player)?
    } else {
        [0; 4]
    };
    let opp_lanes = if patterns.values().any(|p| !p.notes[OPP].is_empty()) {
        lane_pitches_for(preset, Side::Opponent)?
    } else {
        [0; 4]
    };

    let pitch_lookup = build_pitch_lookup(preset);
    let song = if preset.song_name.trim().is_empty() {
        input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("untitled")
            .to_owned()
    } else {
        preset.song_name.clone()
    };
    let info = SongInfo {
        song: &song,
        speed,
        preset,
    };
    let names = OutputNames::new(output);

    let bin_version = preset.output_format.bin_version();
    let mut bin = bin_version.map(|version| ChartBinStream::new(version, &sections));
    let mut thr = match preset.output_format {
        OutputFormat::Thr => Some(ThrWriter::create(output, precision)?),
        _ => None,
    };
    progress(Progress::Stage(match preset.output_format {
        OutputFormat::Json => "Writing chart JSON",
        OutputFormat::Thr => "Writing THR",
        _ => "Writing Chart.bin",
    }));
    let mut sniff_notes: Vec<Weighted> = Vec::new();
    let mut bf_notes: Vec<Weighted> = Vec::new();
    let mut opp_notes: Vec<Weighted> = Vec::new();
    let mut bf_state = LaneState::new();
    let mut opp_state = LaneState::new();
    let mut combined: Vec<Weighted> = Vec::new();
    let mut pending: Vec<(usize, Vec<Weighted>)> = Vec::new();
    let mut pending_notes = 0usize;

    let mut open: Option<OpenFile> = None;
    let mut file_index = 0usize;
    let mut files_written = 0usize;
    let mut total_written = 0u64;
    let mut oversized: Vec<usize> = Vec::new();
    let mut reported = 0usize;

    for index in 0..section_count {
        let start = index as u64 * section_ticks;
        let end = start + section_ticks;
        sweep.advance(start, end);

        sniff_notes.clear();
        bf_notes.clear();
        opp_notes.clear();
        for &active in &sweep.active {
            let clip = &sweep.clips[active];
            let pattern = &patterns[&clip.pattern];
            expand_into(pattern, SNIFF, clip, start, end, &mut sniff_notes)?;
            expand_into(pattern, BF, clip, start, end, &mut bf_notes)?;
            expand_into(pattern, OPP, clip, start, end, &mut opp_notes)?;
        }
        bf_state.assign(&mut bf_notes, bf_lanes, &homes, hold_ticks);
        opp_state.assign(&mut opp_notes, opp_lanes, &homes, hold_ticks);

        let section = &sections[index];
        combined.clear();
        combined.extend(sniff_notes.iter().chain(&bf_notes).chain(&opp_notes).copied());

        if let Some(builder) = bin.as_mut() {
            pending_notes += combined.len();
            pending.push((index, std::mem::take(&mut combined)));
            if pending_notes >= BIN_BATCH_NOTES || pending.len() >= BIN_BATCH_SECTIONS {
                flush_bin_batch(
                    builder,
                    &mut pending,
                    &sections,
                    &pitch_lookup,
                    preset.alt_marker_pitch,
                    options.dedupe_stacked,
                    &mut total_written,
                )?;
                pending_notes = 0;
            }
        } else if let Some(writer) = thr.as_mut() {
            let chart_notes = chart_pairs(
                &combined,
                section,
                &pitch_lookup,
                preset.alt_marker_pitch,
                options.dedupe_stacked,
                true,
            );
            writer.push_section(section, &chart_notes)?;
            total_written = writer.total();
        } else {
            let chart_notes = chart_pairs(
                &combined,
                section,
                &pitch_lookup,
                preset.alt_marker_pitch,
                options.dedupe_stacked,
                true,
            );
            let count: u64 = chart_notes.iter().map(|entry| u64::from(entry.1)).sum();
            if let Some(threshold) = split_threshold {
                let current = open.as_ref().map_or(0, |f| f.notes);
                if current > 0 && current + count > threshold {
                    if let Some(finished) = open.take() {
                        close_file(finished, preset)?;
                    }
                    file_index += 1;
                }
                if count > threshold {
                    oversized.push(index);
                }
            }
            let target = match &mut open {
                Some(file) => file,
                None => {
                    files_written += 1;
                    open.insert(open_file(&names, file_index, section.chart_bpm, &info)?)
                }
            };
            let mut expanded: Vec<ChartNote> = Vec::with_capacity(count as usize);
            for (note, copies) in &chart_notes {
                for _ in 0..*copies {
                    expanded.push(ChartNote {
                        position: note.position,
                        length: note.length,
                        direction: note.direction,
                        player: note.player,
                        portamento: note.portamento,
                        force_sustain: note.force_sustain,
                    });
                }
            }
            write_section(target, section, &expanded, preset.trim_sustains, precision)?;
            total_written += count;
        }

        if total_raw_notes > 0 && total_written as usize - reported >= PROGRESS_BATCH {
            reported = total_written as usize;
            progress(Progress::Notes {
                done: reported.min(total_raw_notes),
                total: total_raw_notes,
            });
        }
    }
    if let Some(builder) = bin.as_mut() {
        flush_bin_batch(
            builder,
            &mut pending,
            &sections,
            &pitch_lookup,
            preset.alt_marker_pitch,
            options.dedupe_stacked,
            &mut total_written,
        )?;
    }
    if let Some(finished) = open.take() {
        close_file(finished, preset)?;
    }
    let mut bin_notes = None;
    if let Some(builder) = bin.take() {
        let stem = output
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("chart");
        let extension = output.extension().and_then(|s| s.to_str()).unwrap_or("bin");
        let path = output.with_file_name(format!("{stem}.{extension}"));
        bin_notes = Some(builder.finish(&path)?);
        files_written = 1;
    }
    if let Some(writer) = thr.take() {
        writer.finish(&SongMetadata {
            song: &song,
            bpm: round_num(sections[0].chart_bpm, BPM_SPEED_PRECISION),
            speed: round_num(speed, BPM_SPEED_PRECISION),
            needs_voices: preset.needs_voices,
            player1: &preset.player1,
            player2: &preset.player2,
            gf_version: &preset.gf_version,
            song_creator: &preset.song_creator,
            stage: &preset.stage,
            valid_score: true,
        })?;
        files_written = 1;
    }
    progress(Progress::Notes {
        done: total_raw_notes,
        total: total_raw_notes,
    });

    let mut warnings = String::new();
    if !oversized.is_empty() {
        let plural = if oversized.len() == 1 { "" } else { "s" };
        warnings = format!(
            " Warning: {} section{plural} exceeded the split threshold and could not be split (section{plural} {}).",
            oversized.len(),
            oversized
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    if let Some(version) = bin_version {
        if split_threshold.is_some() || preset.split_metadata {
            warnings.push_str(" Note: split options do not apply to Chart.bin output.");
        }
        if version < 5 {
            warnings.push_str(&format!(
                " Note: IUTK v{version} stores no sustains, BPM changes or camera focus."
            ));
        }
    } else if preset.output_format == OutputFormat::Thr {
        if split_threshold.is_some() || preset.split_metadata {
            warnings.push_str(" Note: split options do not apply to THR output.");
        }
    } else if preset.pretty_json {
        warnings.push_str(" Note: pretty print is not supported in streaming mode.");
    }

    Ok(Stats {
        notes: bin_notes.unwrap_or(total_written).to_formatted_string(&Locale::en),
        sections: section_count.to_formatted_string(&Locale::en),
        time: started.elapsed().as_micros() as f64 / 1000.0,
        files: if preset.split_metadata && preset.output_format == OutputFormat::Json {
            files_written * 2
        } else {
            files_written
        },
        warnings,
    })
}

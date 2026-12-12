use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

use anyhow::{bail, Context, Result};

use super::flp::{
    decode_fl_text, open_flp, parse_notes, FlEvent, FlNote, EVENT_FINE_TEMPO, EVENT_NEW_PATTERN,
    EVENT_PATTERN_NOTES, NOTE_RECORD_SIZE, PITCH_MUST_HIT_FALSE,
    PITCH_MUST_HIT_TRUE,
};
use super::types::{ConversionPreset, PlaylistInfo, Side, ChannelRole};

mod stream;
pub use stream::{convert_playlist_streaming, StreamOptions};

const EVENT_NEW_CHANNEL: u8 = 64;
const EVENT_NEW_ARRANGEMENT: u8 = 99;
const EVENT_CURRENT_ARRANGEMENT: u8 = 100;
const EVENT_PATTERN_LENGTH: u8 = 164;
const EVENT_RECORD_FORMAT_FLAGS: u8 = 169;
const EVENT_CHANNEL_NAME_LEGACY: u8 = 192;
const EVENT_FL_VERSION: u8 = 199;
const EVENT_PLUGIN_INTERNAL_NAME: u8 = 201;
const EVENT_PLUGIN_NAME: u8 = 203;
const EVENT_PLAYLIST: u8 = 233;
const EVENT_MIXER_INSERT: u8 = 236;
const EVENT_TRACK_DATA: u8 = 238;
const EVENT_ARRANGEMENT_NAME: u8 = 241;

const PATTERN_CLIP_BASE: u16 = 20480;
const LAST_TRACK_REVERSED_INDEX: u16 = 499;
// Not documented by FL or PyFLP; inferred from real projects in Ka1-S/LYNX-SHARE issue #110.
const CLIP_MUTED: u16 = 0x2000;

#[derive(Default)]
struct Pattern<'a> {
    payloads: Vec<&'a [u8]>,
    length: u32,
}

struct Clip {
    position: u32,
    pattern: u16,
    length: u32,
    track: u16,
    flags: u16,
    start_offset: u32,
}

#[derive(Default)]
struct ChannelName {
    plugin: Option<String>,
    legacy: Option<String>,
    internal: Option<String>,
}

impl ChannelName {
    fn pick(&self, channel: u16) -> String {
        [&self.plugin, &self.legacy, &self.internal]
            .into_iter()
            .flatten()
            .find(|name| !name.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| format!("Channel {channel}"))
    }
}

#[derive(Default)]
struct Arrangement<'a> {
    id: u16,
    name: String,
    playlist: &'a [u8],
    muted_tracks: Vec<u16>,
}

#[derive(Default)]
struct PatternNotes {
    channels: BTreeMap<u16, Vec<FlNote>>,
    period: u64,
}

pub(crate) struct Playlist<'a> {
    pub ppq: u16,
    pub bpm: Option<f64>,
    arrangement_name: String,
    patterns: HashMap<u16, Pattern<'a>>,
    clips: Vec<Clip>,
    muted_tracks: Vec<u16>,
    channels: HashMap<u16, ChannelName>,
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

// Item sizes by FL version, from stemhub-org/PyFLP_v2 PR #3; the payload length alone is ambiguous.
fn playlist_item_size(version: &str, format_flags: Option<u32>) -> usize {
    // FL Studio 21+ uses event 169 to select the playlist record layout.
    // Bit 1 clear = 60 bytes; otherwise bit 3 clear = 80 bytes; otherwise 88.
    if let Some(flags) = format_flags {
        return if flags & 0x2 == 0 {
            60
        } else if flags & 0x8 == 0 {
            80
        } else {
            88
        };
    }

    // Older projects do not carry event 169. Fall back to the version string.
    let mut parts = version.split('.').map(|part| part.parse::<u32>().unwrap_or(0));
    let release = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    if release < (20, 99, 0) {
        32
    } else if release < (24, 2, 0) {
        60
    } else if release >= (25, 2, 99) {
        88
    } else {
        80
    }
}

fn item_layout_fits(payload: &[u8], item_size: usize) -> bool {
    payload.len() % item_size == 0
        && payload
            .chunks_exact(item_size)
            .all(|item| u16_at(item, 4) == PATTERN_CLIP_BASE)
}

fn detect_item_size(payload: &[u8]) -> Option<usize> {
    [88usize, 80, 60, 32]
        .into_iter()
        .chain((36..=256).step_by(4))
        .find(|&size| item_layout_fits(payload, size))
}

// An FL 12.9.1+ item: position, 20480, item index, length, reversed track, ..., flags @18, offsets @24.
fn parse_clips(payload: &[u8], item_size: usize, version: &str) -> Result<Vec<Clip>> {
    let mismatch = || {
        format!(
            "playlist data ({} bytes) does not match the {item_size}-byte items expected from FL {version:?}",
            payload.len()
        )
    };
    if payload.len() % item_size != 0 {
        bail!(mismatch());
    }
    let mut clips = Vec::new();
    for item in payload.chunks_exact(item_size) {
        if u16_at(item, 4) != PATTERN_CLIP_BASE {
            bail!(mismatch());
        }
        let Some(pattern @ 1..) = u16_at(item, 6).checked_sub(PATTERN_CLIP_BASE) else {
            continue;
        };
        let Some(track) = LAST_TRACK_REVERSED_INDEX.checked_sub(u16_at(item, 12)) else {
            continue;
        };
        let (start_offset, length) = if item_size >= 88 {
            // FL Studio 2026 stores an optional visible window at 24..32 as
            // integer ticks (start, end). In real FL 26 projects, an unset
            // window is encoded as FFFFFFFF FFFFFFFF; in that case the clip
            // uses its ordinary length at offset 8 and starts at pattern tick 0.
            let start = u32_at(item, 24);
            let end = u32_at(item, 28);
            if start == u32::MAX && end == u32::MAX {
                (0, u32_at(item, 8))
            } else {
                (start, end.saturating_sub(start))
            }
        } else {
            // Earlier versions store the clip start offset at 24.
            ((u32_at(item, 24) as i32).max(0) as u32, u32_at(item, 8))
        };
        clips.push(Clip {
            position: u32_at(item, 0),
            pattern,
            length,
            track: track + 1,
            flags: u16_at(item, 18),
            start_offset,
        });
    }
    Ok(clips)
}

impl<'a> Playlist<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let (ppq, mut events) = open_flp(bytes)?;
        if ppq == 0 {
            bail!("FLP has PPQ 0");
        }
        let mut bpm = None;
        let mut version = String::new();
        let mut playlist_format_flags = None;
        let mut patterns: HashMap<u16, Pattern<'a>> = HashMap::new();
        let mut current_pattern = None;
        let mut arrangements: Vec<Arrangement<'a>> = vec![Arrangement::default()];
        let mut current_arrangement = 0;
        let mut channels: HashMap<u16, ChannelName> = HashMap::new();
        let mut current_channel = None;

        while let Some(event) = events.next()? {
            let arrangement = arrangements.last_mut().expect("never empty");
            match event {
                FlEvent::Data(EVENT_FL_VERSION, text) => {
                    version = String::from_utf8_lossy(text).trim_end_matches('\0').to_owned();
                }
                FlEvent::Dword(EVENT_FINE_TEMPO, value) => bpm = Some(value as f64 / 1000.0),
                FlEvent::Dword(EVENT_RECORD_FORMAT_FLAGS, value) => {
                    playlist_format_flags = Some(value);
                }
                FlEvent::Word(EVENT_NEW_PATTERN, id) => current_pattern = Some(id),
                FlEvent::Data(EVENT_PATTERN_NOTES, payload) => {
                    if let Some(id) = current_pattern {
                        patterns.entry(id).or_default().payloads.push(payload);
                    }
                }
                FlEvent::Dword(EVENT_PATTERN_LENGTH, length) => {
                    if let Some(id) = current_pattern {
                        patterns.entry(id).or_default().length = length;
                    }
                }
                FlEvent::Word(EVENT_NEW_CHANNEL, id) => current_channel = Some(id),
                FlEvent::Data(
                    id @ (EVENT_CHANNEL_NAME_LEGACY | EVENT_PLUGIN_INTERNAL_NAME | EVENT_PLUGIN_NAME),
                    text,
                ) => {
                    if let Some(channel) = current_channel {
                        let names = channels.entry(channel).or_default();
                        let slot = match id {
                            EVENT_PLUGIN_NAME => &mut names.plugin,
                            EVENT_PLUGIN_INTERNAL_NAME => &mut names.internal,
                            _ => &mut names.legacy,
                        };
                        *slot = Some(decode_fl_text(text));
                    }
                }
                FlEvent::Word(EVENT_NEW_ARRANGEMENT, id) => {
                    current_channel = None;
                    arrangements.push(Arrangement { id, ..Default::default() });
                }
                // Mixer slots reuse the plugin name events, so channel context has to end here.
                FlEvent::Data(EVENT_MIXER_INSERT, _) => current_channel = None,
                FlEvent::Word(EVENT_CURRENT_ARRANGEMENT, id) => current_arrangement = id,
                FlEvent::Data(EVENT_ARRANGEMENT_NAME, text) => arrangement.name = decode_fl_text(text),
                FlEvent::Data(EVENT_PLAYLIST, payload) => {
                    current_channel = None;
                    arrangement.playlist = payload;
                }
                FlEvent::Data(EVENT_TRACK_DATA, data) if data.len() > 12 && data[12] == 0 => {
                    arrangement.muted_tracks.push(u32_at(data, 0) as u16);
                }
                _ => {}
            }
        }

        let chosen = arrangements
            .iter()
            .position(|a| a.id == current_arrangement && !a.playlist.is_empty())
            .or_else(|| arrangements.iter().position(|a| !a.playlist.is_empty()))
            .context("this file has no playlist clips")?;
        let arrangement = arrangements.swap_remove(chosen);
        let expected_size = playlist_item_size(&version, playlist_format_flags);
        let item_size = if item_layout_fits(arrangement.playlist, expected_size) {
            expected_size
        } else {
            detect_item_size(arrangement.playlist).unwrap_or(expected_size)
        };
        let clips = parse_clips(arrangement.playlist, item_size, &version)?;

        Ok(Self {
            ppq,
            bpm,
            arrangement_name: arrangement.name,
            patterns,
            clips,
            muted_tracks: arrangement.muted_tracks,
            channels,
        })
    }

    fn pattern_notes(&self, id: u16) -> Result<PatternNotes> {
        let mut result = PatternNotes::default();
        let Some(pattern) = self.patterns.get(&id) else {
            return Ok(result);
        };
        let mut end = 0;
        for payload in &pattern.payloads {
            let mut notes = Vec::new();
            parse_notes(payload, &mut notes, &mut |_| {})?;
            for (record, note) in payload.chunks_exact(NOTE_RECORD_SIZE).zip(notes) {
                end = end.max(u64::from(note.position) + u64::from(note.length.max(1)));
                result.channels.entry(u16_at(record, 6)).or_default().push(note);
            }
        }
        let bar = u64::from(self.ppq) * 4;
        result.period = if pattern.length > 0 {
            u64::from(pattern.length)
        } else {
            end.div_ceil(bar) * bar
        };
        Ok(result)
    }

    fn expand_clip(clip: &Clip, notes: &[FlNote], period: u64, out: &mut Vec<FlNote>) -> Result<()> {
        if period == 0 {
            return Ok(());
        }
        let window_start = u64::from(clip.start_offset);
        let window_end = window_start + u64::from(clip.length);
        let mut repeat_start = window_start / period * period;
        while repeat_start < window_end {
            for note in notes {
                let local = repeat_start + u64::from(note.position);
                if local < window_start || local >= window_end {
                    continue;
                }
                let position = u32::try_from(u64::from(clip.position) + local - window_start)
                    .context("a playlist note lands past the 32-bit tick range")?;
                let length = u64::from(note.length).min(window_end - local) as u32;
                out.push(FlNote { position, length, ..*note });
            }
            repeat_start += period;
        }
        Ok(())
    }

    fn notes_by_channel(
        &self,
        skip_muted: bool,
        wanted: impl Fn(u16) -> bool,
    ) -> Result<BTreeMap<u16, Vec<FlNote>>> {
        let mut cache: HashMap<u16, PatternNotes> = HashMap::new();
        let mut out: BTreeMap<u16, Vec<FlNote>> = BTreeMap::new();
        for clip in self.clips.iter() {
            let muted = clip.flags & CLIP_MUTED != 0 || self.muted_tracks.contains(&clip.track);
            if skip_muted && muted {
                continue;
            }
            if !cache.contains_key(&clip.pattern) {
                cache.insert(clip.pattern, self.pattern_notes(clip.pattern)?);
            }
            let pattern = &cache[&clip.pattern];
            for (&channel, notes) in pattern.channels.iter().filter(|(&c, _)| wanted(c)) {
                Self::expand_clip(clip, notes, pattern.period, out.entry(channel).or_default())?;
            }
        }
        Ok(out)
    }

    pub fn flatten(&self, preset: &ConversionPreset) -> Result<Vec<FlNote>> {
        let role_of = |channel: u16| {
            preset
                .channel_roles
                .iter()
                .find(|(c, _)| *c == channel)
                .map_or(ChannelRole::Skip, |(_, role)| *role)
        };
        let mut by_channel = self
            .notes_by_channel(preset.skip_muted, |c| role_of(c) != ChannelRole::Skip)?;
        let auto_camera = !by_channel.keys().any(|&c| role_of(c) == ChannelRole::Sniff);
        let mut take_role = |role: ChannelRole| {
            let mut notes = Vec::new();
            for (_, channel_notes) in by_channel.iter_mut().filter(|(&c, _)| role_of(c) == role) {
                notes.append(channel_notes);
            }
            notes
        };
        let mut out = take_role(ChannelRole::Sniff);
        let forced = [
            (take_role(ChannelRole::Bf), Side::Player),
            (take_role(ChannelRole::Opponent), Side::Opponent),
        ];
        let homes = if preset.random_lanes {
            shuffled_homes(forced.iter().flat_map(|(notes, _)| notes), preset.lane_seed)
        } else {
            pitch_homes()
        };
        for (mut notes, side) in forced {
            if notes.is_empty() {
                continue;
            }
            let mut lane_pitches = [0u8; 4];
            for (direction, pitch) in lane_pitches.iter_mut().enumerate() {
                *pitch = preset
                    .mapping
                    .iter()
                    .find(|m| m.side == side && usize::from(m.direction) == direction)
                    .with_context(|| format!("pitch mapping has no {side:?} direction {direction}"))?
                    .pitch;
            }
            assign_forced_lanes(&mut notes, lane_pitches, &homes, u32::from(self.ppq));
            out.append(&mut notes);
        }
        if out.is_empty() {
            bail!("no notes: give at least one channel a role other than Skip");
        }
        if auto_camera {
            add_camera_markers(&mut out, u32::from(self.ppq) * 4, preset);
        }
        Ok(out)
    }
}

pub fn inspect_playlist(path: &Path, skip_muted: bool) -> Result<PlaylistInfo> {
    stream::inspect_playlist_lazy(path, skip_muted)
}

fn add_camera_markers(notes: &mut Vec<FlNote>, section_ticks: u32, preset: &ConversionPreset) {
    let mut counts: BTreeMap<u32, (usize, usize)> = BTreeMap::new();
    for note in notes.iter() {
        let Some(mapping) = preset.mapping.iter().find(|m| m.pitch == note.key) else {
            continue;
        };
        let (bf, opponent) = counts.entry(note.position / section_ticks).or_default();
        match mapping.side {
            Side::Player => *bf += 1,
            Side::Opponent => *opponent += 1,
        }
    }

    let mut on_bf = false;
    for (section, (bf, opponent)) in counts {
        if bf == opponent || (bf > opponent) == on_bf {
            continue;
        }
        on_bf = bf > opponent;
        notes.push(FlNote {
            position: section * section_ticks,
            length: 0,
            key: if on_bf { PITCH_MUST_HIT_TRUE } else { PITCH_MUST_HIT_FALSE },
            velocity: 100,
            portamento: false,
        });
    }
}

#[derive(Clone, Copy)]
struct Owner {
    pitch: u8,
    last_hit: u32,
}

// A pitch keeps its lane while it keeps playing, even with other pitches hit in between.
fn assign_forced_lanes(
    notes: &mut [FlNote],
    lane_pitches: [u8; 4],
    homes: &[u8; 256],
    hold_ticks: u32,
) {
    notes.sort_unstable_by_key(|note| (note.position, note.key));
    let mut owners: [Option<Owner>; 4] = [None; 4];
    let mut previous: Vec<(u8, u8)> = Vec::new();
    let mut current: Vec<(u8, u8)> = Vec::new();

    for chord in notes.chunk_by_mut(|a, b| a.position == b.position) {
        let position = chord[0].position;
        let held = |owner: &Option<Owner>, lane: u8| {
            owner.filter(|o| taken(&previous, lane) || position - o.last_hit <= hold_ticks)
        };

        current.clear();
        // Established pitches claim their lanes first, or a lower new pitch in the chord can steal one.
        for note in chord.iter() {
            let owned = (0..4u8)
                .find(|&lane| held(&owners[usize::from(lane)], lane).is_some_and(|o| o.pitch == note.key));
            if let Some(lane) = owned {
                if !current.contains(&(note.key, lane)) {
                    current.push((note.key, lane));
                }
            }
        }
        for note in chord.iter_mut() {
            let pitch = note.key;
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
            note.key = lane_pitches[usize::from(lane)];
        }

        for &(pitch, lane) in &current {
            for owner in &mut owners {
                if owner.is_some_and(|o| o.pitch == pitch) {
                    *owner = None;
                }
            }
            owners[usize::from(lane)] = Some(Owner { pitch, last_hit: position });
        }
        std::mem::swap(&mut previous, &mut current);
    }
}

// SplitMix64: seeded, so converting the same file twice gives the same chart.
fn next_random(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

// Kept below a million so the GUI's number box, which edits through f64, shows it exactly.
pub fn random_seed() -> u64 {
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64);
    next_random(&mut state) % 1_000_000
}

fn pitch_homes() -> [u8; 256] {
    std::array::from_fn(|pitch| (pitch % 4) as u8)
}

// Dealt four at a time, so the first four pitches never share a lane.
fn shuffled_homes<'n>(notes: impl Iterator<Item = &'n FlNote>, seed: u64) -> [u8; 256] {
    let pitches: BTreeSet<u8> = notes.map(|note| note.key).collect();
    let mut homes = pitch_homes();
    let mut state = seed;
    let mut deck = [0, 1, 2, 3];
    for (index, pitch) in pitches.into_iter().enumerate() {
        if index % 4 == 0 {
            for last in (1..4).rev() {
                deck.swap(last, (next_random(&mut state) % (last as u64 + 1)) as usize);
            }
        }
        homes[usize::from(pitch)] = deck[index % 4];
    }
    homes
}

// A shifted note moves the way the melody moves, and turns back at the edge instead of wrapping.
fn lanes_by_preference(
    pitch: u8,
    home: u8,
    active: &[Option<Owner>; 4],
) -> impl Iterator<Item = u8> + Clone {
    let occupant = active[usize::from(home)];
    let step: i8 = if occupant.is_some_and(|o| pitch < o.pitch) { -1 } else { 1 };
    [0, 1, -1, 2, -2, 3, -3]
        .into_iter()
        .map(move |offset| home as i8 + offset * step)
        .filter_map(|lane| u8::try_from(lane).ok().filter(|&lane| lane < 4))
}

fn pick_lane(
    pitch: u8,
    home: u8,
    current: &[(u8, u8)],
    previous: &[(u8, u8)],
    active: &[Option<Owner>; 4],
) -> u8 {
    let order = lanes_by_preference(pitch, home, active);
    let open = |lane: &u8| !taken(current, *lane) && !taken(previous, *lane);
    order
        .clone()
        .find(|lane| open(lane) && active[usize::from(*lane)].is_none())
        // More pitches than lanes: take over one that has been quiet longest, never a busy one.
        .or_else(|| {
            order
                .clone()
                .filter(open)
                .min_by_key(|&lane| active[usize::from(lane)].map(|o| o.last_hit))
        })
        .or_else(|| order.clone().find(|&lane| !taken(current, lane)))
        .unwrap_or(home)
}

fn taken(set: &[(u8, u8)], lane: u8) -> bool {
    set.iter().any(|&(_, used)| used == lane)
}
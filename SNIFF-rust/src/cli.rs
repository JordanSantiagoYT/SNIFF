// cli.rs
// Command-line interface for SNIFF.
//
// Direction is auto-detected from the first input file's extension:
//   .json        -> ToScore (Chart JSON -> FSC)
//   .flp / .fsc  -> ToChart (FLP/FSC -> Chart JSON)
//
// Mode defaults to Single when one input is given, Merge when multiple
// inputs are given and --mode is not specified. --mode always wins if
// provided explicitly.
//
// Pattern resolution: --pattern does a case-insensitive exact match against
// the FLP's pattern names. If no match is found, an error is printed and
// the process exits.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process;

use anyhow::Context;
use clap::Parser;

use crate::converter::{
    convert_file, convert_json_to_fsc, convert_playlist_streaming, inspect, StreamOptions, inspect_playlist, ConversionMode, ChannelRole, ConversionPreset, OutputFormat,
    Progress,
};

// ---------------------------------------------------------------------------
// Argument definition
// ---------------------------------------------------------------------------

#[derive(Parser, Debug)]
#[command(
    name = "sniff",
    about = "SNIFF — FL Studio project/score to Friday Night Funkin' chart converter",
    long_about = None,
)]
pub struct Cli {
    /// Input file(s). FLP/FSC -> Chart JSON, or a single JSON -> FSC.
    /// Direction is auto-detected from the first file's extension.
    #[arg(required = true)]
    pub inputs: Vec<PathBuf>,

    /// Output file (Chart JSON or FSC) or output directory (batch mode).
    #[arg(short = 'o', long, required_unless_present = "list_channels")]
    pub output: Option<PathBuf>,

    /// Pipeline mode. Defaults to 'single' for one input, 'merge' for multiple.
    /// Accepted values: single, merge, split, batch, playlist.
    /// Ignored when converting JSON -> FSC (always single input).
    #[arg(long, value_name = "MODE")]
    pub mode: Option<String>,

    /// Pattern name to use (case-insensitive exact match). FLP/FSC only.
    /// Defaults to the first pattern in the file if omitted.
    #[arg(long, value_name = "NAME")]
    pub pattern: Option<String>,

    /// Chart a channel (plugin): NAME or ID, then =bf, =opp or =sniff. Repeatable.
    #[arg(long, value_name = "CHANNEL=ROLE")]
    pub channel: Vec<String>,

    /// Print the channels that play notes in the playlist, then exit.
    #[arg(long)]
    pub list_channels: bool,

    /// Also chart muted playlist clips and muted tracks.
    #[arg(long)]
    pub include_muted: bool,

    /// Seed for the random pitch-to-lane layout shared by bf and opp. Default: 0.
    #[arg(long, value_name = "N")]
    pub seed: Option<u64>,

    /// Use pitch % 4 for bf/opp lanes instead of a random layout.
    #[arg(long)]
    pub pitch_lanes: bool,

    /// Song name embedded in the output JSON.
    #[arg(long, value_name = "NAME")]
    pub song: Option<String>,

    /// Override the starting BPM instead of reading it from the FLP.
    /// Required when the input is an FSC (which has no tempo event).
    #[arg(long, value_name = "BPM")]
    pub bpm: Option<f64>,

    /// New BPM for each BPM-change marker, in timeline order, e.g. 180,200.
    #[arg(long, value_name = "BPM,...", value_delimiter = ',')]
    pub bpm_changes: Vec<f64>,

    /// BPM multiplier applied on top of the base BPM. Default: 1.0.
    #[arg(long, value_name = "MULT")]
    pub mult: Option<f64>,

    /// Player 1 (BF) character name. Default: bf.
    #[arg(long, value_name = "NAME")]
    pub p1: Option<String>,

    /// Player 2 (opponent) character name. Default: dad.
    #[arg(long, value_name = "NAME")]
    pub p2: Option<String>,

    /// Girlfriend character name. Default: gf.
    #[arg(long, value_name = "NAME")]
    pub gf: Option<String>,

    /// Stage name. Default: stage.
    #[arg(long, value_name = "NAME")]
    pub stage: Option<String>,

    /// Song creator / credit string embedded in the output JSON.
    #[arg(long, value_name = "STRING")]
    pub credit: Option<String>,

    /// Include a voices track (needsVoices: true). Default: false.
    #[arg(long, default_value_t = false)]
    pub voices: bool,

    /// Trim zero-length sustains from output (omit the sustain field entirely).
    /// Default: false.
    #[arg(long, default_value_t = false)]
    pub trimsus: bool,

    /// Write indented (pretty-printed) JSON instead of compact JSON.
    /// Default: false.
    #[arg(long, default_value_t = false)]
    pub prettyprint: bool,

    /// Write chart notes and song metadata to two separate files
    /// (`{stem}-chart.{ext}` / `{stem}-metadata.{ext}`) instead of one
    /// combined file. Default: false.
    #[arg(long, default_value_t = false)]
    pub split_metadata: bool,

    /// Write an engine Chart.bin (FNC1) of the given version (3, 4 or 5)
    /// instead of chart JSON. Split options are ignored.
    #[arg(long, value_name = "VERSION", value_parser = clap::value_parser!(u8).range(3..=5))]
    pub bin: Option<u8>,

    /// Write a Threadripper Engine .thr chart instead of chart JSON.
    /// Split options are ignored.
    #[arg(long, conflicts_with = "bin")]
    pub thr: bool,

    /// Experimental: convert playlist mode one section at a time instead of
    /// expanding every clip into memory first. Playlist mode only.
    #[arg(long)]
    pub stream: bool,

    /// With --stream: clips of the same pattern that overlap play once, as in
    /// FL Studio; the overlapped part of the later clip is dropped.
    #[arg(long)]
    pub trim_overlaps: bool,

    /// With --stream: drop notes that are exact duplicates of another note at
    /// the same time on the same lane.
    #[arg(long)]
    pub dedupe_stacked: bool,

    /// Do not print progress to stderr.
    #[arg(short = 'q', long)]
    pub quiet: bool,

    /// Split output into multiple files when note count exceeds this threshold.
    /// Omit to write everything to a single file.
    #[arg(long, value_name = "NOTES")]
    pub split: Option<u64>,
}

struct ProgressPrinter {
    enabled: bool,
    interactive: bool,
    line_open: bool,
    last_percent: Option<u32>,
}

impl ProgressPrinter {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            interactive: std::io::stderr().is_terminal(),
            line_open: false,
            last_percent: None,
        }
    }

    fn update(&mut self, progress: Progress) {
        if !self.enabled {
            return;
        }
        match progress {
            Progress::Stage(name) => {
                self.end_line();
                self.last_percent = None;
                eprintln!("{name}...");
            }
            Progress::Notes { done, total } => {
                let counts = format!(
                    "{} / {} notes",
                    crate::format_count(done),
                    crate::format_count(total)
                );
                self.bar(done as f64, total as f64, counts);
            }
            Progress::Bytes { done, total } => {
                let counts = format!(
                    "{} / {}",
                    crate::format_bytes(done as usize),
                    crate::format_bytes(total as usize)
                );
                self.bar(done as f64, total as f64, counts);
            }
        }
    }

    fn bar(&mut self, done: f64, total: f64, counts: String) {
        if total <= 0.0 {
            return;
        }
        let percent = ((done / total) * 100.0).clamp(0.0, 100.0) as u32;
        if self.last_percent == Some(percent) {
            return;
        }
        self.last_percent = Some(percent);
        if self.interactive {
            eprint!("\r  {percent:>3}%  {counts}\x1b[K");
            let _ = std::io::stderr().flush();
            self.line_open = true;
        } else if percent % 10 == 0 {
            eprintln!("  {percent:>3}%  {counts}");
        }
    }

    fn end_line(&mut self) {
        if self.line_open {
            eprintln!();
            self.line_open = false;
        }
    }
}

impl Cli {
    fn output(&self) -> &Path {
        self.output.as_deref().unwrap_or(Path::new(""))
    }
}

fn resolve_channels(cli: &Cli) -> anyhow::Result<Vec<(u16, ChannelRole)>> {
    let info = inspect_playlist(&cli.inputs[0], !cli.include_muted)?;
    let mut roles = Vec::new();
    for spec in &cli.channel {
        let (wanted, role) = spec
            .rsplit_once('=')
            .with_context(|| format!("--channel {spec:?} should look like NAME=bf"))?;
        let role = match role.to_lowercase().as_str() {
            "bf" => ChannelRole::Bf,
            "opp" => ChannelRole::Opponent,
            "sniff" => ChannelRole::Sniff,
            other => anyhow::bail!("unknown channel role {other:?} — use bf, opp or sniff"),
        };
        let before = roles.len();
        roles.extend(
            info.channels
                .iter()
                .filter(|c| c.name.eq_ignore_ascii_case(wanted) || wanted.parse() == Ok(c.id))
                .map(|c| (c.id, role)),
        );
        if roles.len() == before {
            anyhow::bail!("no channel with notes matches {wanted:?} (see --list-channels)");
        }
    }
    Ok(roles)
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Runs the CLI pipeline. Prints a result line to stdout on success, or an
/// error to stderr and exits with code 1 on failure.
pub fn run_cli() {
    let cli = Cli::parse();

    if let Err(e) = run(&cli) {
        eprintln!("error: {e:#}");
        process::exit(1);
    }
}

fn run(cli: &Cli) -> anyhow::Result<()> {
    let first = cli.inputs.first().expect("clap ensures at least one input");

    // Auto-detect direction from the first input's extension.
    let is_to_score = first
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("json"))
        .unwrap_or(false);

    if cli.list_channels {
        let info = inspect_playlist(first, !cli.include_muted)?;
        println!("Arrangement: {:?}  clip_flags={:04X?}", info.arrangement, info.clip_flags);
        for c in &info.channels {
            println!(
                "{:>3}  {:?}  notes={} bpm_markers={}",
                c.id, c.name, c.notes, c.bpm_markers
            );
        }
        return Ok(());
    }

    if is_to_score {
        run_to_score(cli, first)
    } else {
        run_to_chart(cli)
    }
}

// ---------------------------------------------------------------------------
// ToScore: JSON -> FSC
// ---------------------------------------------------------------------------

fn run_to_score(cli: &Cli, input: &PathBuf) -> anyhow::Result<()> {
    if cli.inputs.len() > 1 {
        anyhow::bail!("JSON -> FSC conversion only accepts a single input file");
    }

    let mut printer = ProgressPrinter::new(!cli.quiet);
    let stats = convert_json_to_fsc(input, cli.output(), &mut |p| printer.update(p))?;
    printer.end_line();

    println!(
        "Wrote {} notes in {} sections to {} in {:.1} ms",
        stats.notes,
        stats.sections,
        cli.output().display(),
        stats.time,
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// ToChart: FLP/FSC -> Chart JSON
// ---------------------------------------------------------------------------

fn run_to_chart(cli: &Cli) -> anyhow::Result<()> {
    // Build the preset from defaults, then overlay CLI flags.
    let mut preset = ConversionPreset::default();

    if let Some(s) = &cli.song {
        preset.song_name = s.clone();
    }
    if let Some(s) = &cli.p1 {
        preset.player1 = s.clone();
    }
    if let Some(s) = &cli.p2 {
        preset.player2 = s.clone();
    }
    if let Some(s) = &cli.gf {
        preset.gf_version = s.clone();
    }
    if let Some(s) = &cli.stage {
        preset.stage = s.clone();
    }
    if let Some(s) = &cli.credit {
        preset.song_creator = s.clone();
    }
    if let Some(b) = cli.bpm {
        preset.base_bpm_override = Some(b);
    }
    preset.bpm_changes.clone_from(&cli.bpm_changes);
    if let Some(m) = cli.mult {
        preset.bpm_multiplier = m;
    }
    if cli.voices {
        preset.needs_voices = true;
    }
    if cli.trimsus {
        preset.trim_sustains = true;
    }
    if cli.prettyprint {
        preset.pretty_json = true;
    }
    if cli.split_metadata {
        preset.split_metadata = true;
    }
    if let Some(version) = cli.bin {
        preset.output_format = match version {
            3 => OutputFormat::ChartBinV3,
            4 => OutputFormat::ChartBinV4,
            _ => OutputFormat::ChartBin,
        };
    }

    if cli.thr {
        preset.output_format = OutputFormat::Thr;
    }

    preset.skip_muted = !cli.include_muted;
    preset.random_lanes = !cli.pitch_lanes;
    if let Some(seed) = cli.seed {
        preset.lane_seed = seed;
    }

    // Resolve pipeline mode.
    let mode = resolve_mode(cli)?;

    // Resolve pattern ID from name if --pattern was given.
    let first = &cli.inputs[0];
    if let Some(ref name) = cli.pattern {
        let info = inspect(first)?;
        let lower = name.to_lowercase();
        let pattern = info
            .patterns
            .iter()
            .find(|p| p.name.to_lowercase() == lower)
            .ok_or_else(|| {
                // List available names to help the user.
                let available = info
                    .patterns
                    .iter()
                    .map(|p| format!("  \"{}\"", p.name))
                    .collect::<Vec<_>>()
                    .join("\n");
                anyhow::anyhow!(
                    "no pattern named {:?} found in {}\nAvailable patterns:\n{}",
                    name,
                    first.display(),
                    available,
                )
            })?;
        preset.pattern_id = pattern.id;
    }

    if !cli.channel.is_empty() {
        preset.channel_roles = resolve_channels(cli)?;
    }

    // Split primary from extras.
    let (primary, extra) = cli.inputs.split_first().expect("at least one input");
    let extra: Vec<PathBuf> = extra.to_vec();

    let mut printer = ProgressPrinter::new(!cli.quiet);
    let stats = if cli.stream {
        anyhow::ensure!(
            mode == ConversionMode::Playlist,
            "--stream only applies to playlist mode"
        );
        let options = StreamOptions {
            trim_overlaps: cli.trim_overlaps,
            dedupe_stacked: cli.dedupe_stacked,
        };
        convert_playlist_streaming(primary, cli.output(), &preset, &options, cli.split, &mut |p| {
            printer.update(p)
        })?
    } else {
        convert_file(
            primary,
            &extra,
            cli.output(),
            &preset,
            &mode,
            cli.split,
            |p| printer.update(p),
        )?
    };
    printer.end_line();

    let file_suffix = if stats.files > 1 {
        format!(" across {} files", stats.files)
    } else {
        String::new()
    };
    println!(
        "Wrote {} notes in {} sections to {}{} in {:.1} ms{}",
        stats.notes,
        stats.sections,
        cli.output().display(),
        file_suffix,
        stats.time,
        stats.warnings,
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Mode resolution
// ---------------------------------------------------------------------------

fn resolve_mode(cli: &Cli) -> anyhow::Result<ConversionMode> {
    match cli.mode.as_deref() {
        Some(m) => match m.to_lowercase().as_str() {
            "single" => Ok(ConversionMode::Single),
            "merge" => Ok(ConversionMode::Merge),
            "split" => Ok(ConversionMode::SplitDifficulties),
            "batch" => Ok(ConversionMode::Batch),
            "playlist" => Ok(ConversionMode::Playlist),
            other => anyhow::bail!(
                "unknown mode {:?} — accepted values: single, merge, split, batch, playlist",
                other
            ),
        },
        // Default: single for one input, merge for multiple.
        None if !cli.channel.is_empty() => Ok(ConversionMode::Playlist),
        None => {
            if cli.inputs.len() > 1 {
                Ok(ConversionMode::Merge)
            } else {
                Ok(ConversionMode::Single)
            }
        }
    }
}

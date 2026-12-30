// mod.rs
// Module root for the converter crate.
//
// Submodules:
//   types      — shared public data types (ConversionPreset, Stats, Progress, …)
//   flp        — raw FLP/FSC binary parsing (event reader, note parser, byte helpers)
//   inspect    — lightweight FLP/FSC query API (inspect, find_difficulty_patterns, …)
//   chart      — in-memory chart model and JSON serialization
//   chart_bin  — in-memory chart model -> engine Chart.bin (FNC1 v5)
//   pipeline   — FLP/FSC -> chart JSON orchestration (convert_file)
//   fsc_export — chart JSON -> FSC orchestration (convert_json_to_fsc)

mod chart;
mod chart_bin;
mod flp;
mod fsc_export;
mod inspect;
mod pipeline;
mod playlist;
mod thr;
mod types;

// Re-export everything main.rs references directly.
pub use fsc_export::convert_json_to_fsc;
pub use inspect::{inspect, inspect_reporting, scan_merge_inputs_reporting};
pub use pipeline::convert_file;
pub use playlist::{
    convert_playlist_streaming, inspect_playlist, inspect_playlist_reporting, random_seed, StreamOptions,
};
pub use types::{
    ChannelRole, ConversionMode, ConversionPreset, FlpInfo, OutputFormat, PatternInfo, PlaylistInfo,
    Progress, Side, Stats,
};

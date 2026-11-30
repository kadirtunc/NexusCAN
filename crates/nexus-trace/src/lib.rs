//! `nexus-trace`: platform-independent CAN / CAN-FD trace-file parsers shared by the NexusCAN
//! desktop (`nexus-hal` re-exports everything at its historical paths) and the NexusCANCloud
//! ingestion worker (compiled to `wasm32-unknown-unknown`).
//!
//! Supported inputs: PCAN-View `.trc` (v1.1 – v2.x), Vector `.asc` (CAN & CANFD, also Vector
//! `.log` files with ASC content), Linux `candump .log`, NexusCAN `.csv`, Vector `.blf` and
//! ASAM `.mf4` (cargo feature `mf4`, on by default).
//!
//! The only dependency besides `nexus-core` is `flate2` (BLF `LOG_CONTAINER` zlib) and, with the
//! `mf4` feature, `falcon_mdf`. No filesystem, threads, clocks or OS APIs are used.

#![forbid(unsafe_code)]

pub mod blf;
pub mod mf4;
mod text;

use nexus_core::RawCanFrame;

pub use blf::{encode_blf_bytes, is_blf_bytes, parse_blf_bytes};
pub use mf4::{is_mf4_bytes, parse_mf4_bytes, parse_mf4_bytes_with_limit, MAX_MF4_FRAMES};
pub use text::{parse_trace_text, parse_trace_text_detected};

/// Positive monotonic baseline (`1.0 s`) added when projecting normalized trace entries
/// back into `ChronologicalFrameDto` rows for `TraceView`.
pub const SYNTHETIC_TRACE_ORIGIN_US: u64 = 1_000_000;

/// SocketCAN general bus error class (`CAN_ERR_BUSERROR = 0x0000_0080`), used as the error mask
/// for error lines that carry no explicit class. Same value as `nexus_hal::error_frame`.
pub const CAN_ERR_BUSERROR: u32 = 0x0000_0080;

/// Fixed 88-byte, `Copy`, zero-allocation pre-compiled replay entry (`8B rel_us + 80B RawCanFrame`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompiledReplayEntry {
    /// Microsecond offset relative to the first frame in the trace (`0..=duration_us`).
    pub rel_us: u64,
    /// Pre-packed 80-byte zero-allocation CAN / CAN-FD frame.
    pub frame: RawCanFrame,
}

const _: () = {
    assert!(std::mem::size_of::<CompiledReplayEntry>() == 88);
    assert!(std::mem::align_of::<CompiledReplayEntry>() == 8);
};
const fn _assert_replay_entry_traits<T: Copy + Clone + Send + Sync + Sized>() {}
const _: () = _assert_replay_entry_traits::<CompiledReplayEntry>();

/// Crate-local parser error. `nexus-hal` maps every variant onto `HalError::InvalidInput`
/// with the identical message, so desktop error strings are unchanged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TraceError {
    /// Malformed / truncated / out-of-range input (all historical parser errors).
    #[error("{0}")]
    InvalidInput(String),
    /// The detected format is not compiled into this build (MF4 without the `mf4` feature).
    #[error("{0}")]
    Unsupported(String),
}

impl TraceError {
    /// The human-readable message (identical to the `Display` output).
    pub fn message(&self) -> &str {
        match self {
            Self::InvalidInput(msg) | Self::Unsupported(msg) => msg,
        }
    }
}

/// Trace file format actually used to parse a file.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TraceFormat {
    /// PEAK PCAN-View / PCAN-Explorer `.trc` (v1.1 – v2.x). Also the content-less default.
    Trc = 0,
    /// Vector ASCII (`.asc`, and Vector `.log` files whose content is ASC).
    Asc = 1,
    /// Linux `candump -l` `.log`.
    Log = 2,
    /// NexusCAN desktop `.csv` export.
    Csv = 3,
    /// Vector Binary Logging Format `.blf`.
    Blf = 4,
    /// ASAM MDF 4 `.mf4`.
    Mf4 = 5,
}

impl TraceFormat {
    /// All formats in `code()` order.
    pub const ALL: [TraceFormat; 6] = [
        TraceFormat::Trc,
        TraceFormat::Asc,
        TraceFormat::Log,
        TraceFormat::Csv,
        TraceFormat::Blf,
        TraceFormat::Mf4,
    ];

    /// Lower-case tag: `"trc" | "asc" | "log" | "csv" | "blf" | "mf4"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trc => "trc",
            Self::Asc => "asc",
            Self::Log => "log",
            Self::Csv => "csv",
            Self::Blf => "blf",
            Self::Mf4 => "mf4",
        }
    }

    /// Stable numeric code (`0..=5`, see the enum discriminants) for FFI / WASM.
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Inverse of [`TraceFormat::code`].
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Trc),
            1 => Some(Self::Asc),
            2 => Some(Self::Log),
            3 => Some(Self::Csv),
            4 => Some(Self::Blf),
            5 => Some(Self::Mf4),
            _ => None,
        }
    }
}

impl std::fmt::Display for TraceFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Splits a trace file name into `(stem, canonical_ext)`; unknown or missing extensions map to
/// `"trc"` with the whole (trimmed) name as stem. Used by `nexus-hal` file-name sanitizing.
pub fn split_supported_trace_ext(segment: &str) -> (&str, &'static str) {
    let s = segment.trim();
    if let Some((stem, ext_raw)) = s.rsplit_once('.') {
        if ext_raw.eq_ignore_ascii_case("trc") {
            return (stem, "trc");
        }
        if ext_raw.eq_ignore_ascii_case("asc") {
            return (stem, "asc");
        }
        if ext_raw.eq_ignore_ascii_case("log") {
            return (stem, "log");
        }
        if ext_raw.eq_ignore_ascii_case("csv") {
            return (stem, "csv");
        }
        if ext_raw.eq_ignore_ascii_case("blf") {
            return (stem, "blf");
        }
        if ext_raw.eq_ignore_ascii_case("mf4") {
            return (stem, "mf4");
        }
    }
    (s, "trc")
}

/// Returns the canonical format tag (`"trc"`, `"asc"`, `"log"`, `"csv"`, `"blf"`, or `"mf4"`) for a trace file name.
pub fn trace_format_from_filename(file_name: &str) -> &'static str {
    split_supported_trace_ext(file_name).1
}

/// Container routing used by [`parse_trace_entries_from_bytes`]: `"blf"` / `"mf4"` when the
/// magic bytes say so, otherwise the file-name extension tag (text formats are refined by
/// content sniffing inside [`parse_trace_text`]). This is the `format` the desktop reports in
/// `TraceFileSummaryDto`.
#[inline]
pub fn effective_trace_format(file_name: &str, raw_bytes: &[u8]) -> &'static str {
    if blf::is_blf_bytes(raw_bytes) {
        "blf"
    } else if mf4::is_mf4_bytes(raw_bytes) {
        "mf4"
    } else {
        trace_format_from_filename(file_name)
    }
}

/// Parser options for the format-returning entry points.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceParseOptions {
    /// Maximum MF4 frames per file ([`MAX_MF4_FRAMES`] = desktop default).
    pub max_mf4_frames: usize,
}

impl Default for TraceParseOptions {
    fn default() -> Self {
        Self {
            max_mf4_frames: MAX_MF4_FRAMES,
        }
    }
}

/// Parse result with the format whose parser produced the entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedTrace {
    /// Format actually parsed (magic bytes for BLF / MF4, content sniffing for text, extension
    /// as the text fallback). A Vector `.log` with ASC content reports [`TraceFormat::Asc`].
    pub format: TraceFormat,
    /// Origin-normalized (`rel_us` starts at `0`), chronologically sorted entries.
    pub entries: Vec<CompiledReplayEntry>,
}

/// Routes BLF and MF4 to binary readers and text formats to [`parse_trace_text`].
pub fn parse_trace_entries_from_bytes(
    file_name: &str,
    raw_bytes: &[u8],
) -> Result<Vec<CompiledReplayEntry>, TraceError> {
    parse_trace_bytes_detected(file_name, raw_bytes).map(|parsed| parsed.entries)
}

/// [`parse_trace_entries_from_bytes`] that also returns the detected [`TraceFormat`].
pub fn parse_trace_bytes_detected(
    file_name: &str,
    raw_bytes: &[u8],
) -> Result<ParsedTrace, TraceError> {
    parse_trace_bytes_detected_with_options(file_name, raw_bytes, &TraceParseOptions::default())
}

/// [`parse_trace_bytes_detected`] with explicit [`TraceParseOptions`].
pub fn parse_trace_bytes_detected_with_options(
    file_name: &str,
    raw_bytes: &[u8],
    options: &TraceParseOptions,
) -> Result<ParsedTrace, TraceError> {
    match effective_trace_format(file_name, raw_bytes) {
        "blf" => blf::parse_blf_bytes(raw_bytes).map(|entries| ParsedTrace {
            format: TraceFormat::Blf,
            entries,
        }),
        "mf4" => {
            mf4::parse_mf4_bytes_with_limit(raw_bytes, options.max_mf4_frames).map(|entries| {
                ParsedTrace {
                    format: TraceFormat::Mf4,
                    entries,
                }
            })
        }
        _ => {
            let content = String::from_utf8_lossy(raw_bytes);
            parse_trace_text_detected(file_name, &content)
                .map(|(format, entries)| ParsedTrace { format, entries })
        }
    }
}

/// Format [`parse_trace_bytes_detected`] would use, without parsing (text formats sniff the
/// first 32 non-empty lines of the lossy-UTF-8 content).
pub fn detect_trace_format(file_name: &str, raw_bytes: &[u8]) -> TraceFormat {
    match effective_trace_format(file_name, raw_bytes) {
        "blf" => TraceFormat::Blf,
        "mf4" => TraceFormat::Mf4,
        _ => {
            let content = String::from_utf8_lossy(raw_bytes);
            text::detect_format(file_name, content.trim_start_matches('\u{feff}'))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_codes_roundtrip_and_tags() {
        for fmt in TraceFormat::ALL {
            assert_eq!(TraceFormat::from_code(fmt.code()), Some(fmt));
            assert_eq!(fmt.to_string(), fmt.as_str());
        }
        assert_eq!(TraceFormat::from_code(6), None);
    }

    #[test]
    fn detected_format_matches_parser_used() {
        let asc = "date Sun Nov 08 12:00:00.000 2026\nbase hex  timestamps absolute\n   0.100000 1  101             Rx   d 2 10 20\n";
        // Vector `.log` with ASC content is parsed (and reported) as ASC.
        let parsed = parse_trace_bytes_detected("vector.log", asc.as_bytes()).unwrap();
        assert_eq!(parsed.format, TraceFormat::Asc);
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(
            detect_trace_format("vector.log", asc.as_bytes()),
            TraceFormat::Asc
        );

        let candump = "(1700000000.100000) vcan0 123#DEADBEEF\n";
        let parsed = parse_trace_bytes_detected("x.txt", candump.as_bytes()).unwrap();
        assert_eq!(parsed.format, TraceFormat::Log);

        // Empty text falls back to the extension.
        let parsed = parse_trace_bytes_detected("empty.csv", b"").unwrap();
        assert_eq!(parsed.format, TraceFormat::Csv);
        assert!(parsed.entries.is_empty());

        let blf = encode_blf_bytes(&parse_trace_text("x.log", candump).unwrap()).unwrap();
        let parsed = parse_trace_bytes_detected("renamed.trc", &blf).unwrap();
        assert_eq!(parsed.format, TraceFormat::Blf);
        assert_eq!(parsed.entries.len(), 1);
    }

    #[test]
    fn entries_api_equals_detected_api() {
        let inputs: [(&str, &[u8]); 4] = [
            ("a.trc", b";$FILEVERSION=1.1\n1)       5.000  Rx         0101  2  01 02\n"),
            ("b.log", b"(1.0) can0 123#00\n(0.5) can1 456##1AABB\n"),
            ("c.csv", b"Index,Time_s,Bus,Protocol,ID_Hex,Direction,DLC,Symbol,Data_Hex,Decoded_Signals\n1,0.0,1,CC,0x101,Rx,1,\"\",\"AA\",\"\"\n"),
            ("d.mf4", b"plain text"),
        ];
        for (name, bytes) in inputs {
            let a = parse_trace_entries_from_bytes(name, bytes);
            let b = parse_trace_bytes_detected(name, bytes).map(|p| p.entries);
            assert_eq!(a, b, "{name}");
        }
    }
}

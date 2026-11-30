//! Persistent `./traces/` file storage, multi-format CAN / CAN-FD trace parser
//! (`.trc` v1.1/v2.1, Vector `.asc`, Vector `.blf`, ASAM `.mf4`, Linux `candump .log`, NexusCAN `.csv`),
//! and deterministic zero-allocation ID-filtered Restbus `nexus-trace-replay` worker engine.

use super::{blf, ConnectedBusHandle, TxDispatchRequest};
use crate::dto::{
    ChronologicalFrameDto, LoadedTraceFileDto, StartTraceReplayArgsDto, TraceFileSummaryDto,
    TraceReplayControlArgsDto, TraceReplayStatusDto, TraceStorageInfoDto,
};
use crate::error::{AdapterError, HalError};
use crate::error_frame::decode_can_error_summary;
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use nexus_core::{
    now_monotonic_us, BusId, CanIdKey, RawCanFrame, EXT_CAN_ID_MASK, FLAG_ERROR, FLAG_TX,
    MAX_CAN_FD_DLC, MAX_CLASSICAL_CAN_DLC, STD_CAN_ID_MASK,
};
use parking_lot::{Mutex, RwLock};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// Trace-file parsing lives in the platform-independent `nexus-trace` crate (shared with the
// NexusCANCloud WASM ingestion worker); re-exported here so every historical path is unchanged.
use nexus_trace::{effective_trace_format, split_supported_trace_ext};
pub use nexus_trace::{trace_format_from_filename, CompiledReplayEntry, SYNTHETIC_TRACE_ORIGIN_US};

const STATE_IDLE: u8 = 0;
const STATE_PLAYING: u8 = 1;
const STATE_PAUSED: u8 = 2;
const STATE_COMPLETED: u8 = 3;
const NO_BUS_OVERRIDE: u16 = u16::MAX;

// The parsers use their own copy of the SocketCAN bus-error class for error lines.
const _: () = assert!(nexus_trace::CAN_ERR_BUSERROR == crate::error_frame::CAN_ERR_BUSERROR);

/// Maps a `nexus-trace` parser error onto [`HalError::InvalidInput`] with the identical message.
#[inline]
pub(crate) fn trace_err(err: nexus_trace::TraceError) -> HalError {
    match err {
        nexus_trace::TraceError::InvalidInput(msg) | nexus_trace::TraceError::Unsupported(msg) => {
            HalError::InvalidInput(msg)
        }
    }
}

/// Validates and normalizes a user-supplied trace file name, preserving `.trc`, `.asc`,
/// `.log`, `.csv`, `.blf`, or `.mf4` extensions (defaulting to `.trc`; extension lower-cased).
///
/// WP-8 / HIGH-09: path-like input (separators, `..`, leading `.`, `:`, control characters)
/// and names that normalize to nothing or to a Windows reserved device name are **errors**;
/// they are never rewritten into a different / shared default name. The only normalization is
/// whitespace and single interior dots -> `_` and dropping other punctuation; callers get the
/// final name back in the returned summary.
pub fn sanitize_trace_filename(raw: &str) -> Result<String, HalError> {
    crate::storage::reject_path_like_name("trace file name", raw)?;
    let base_segment = raw.trim();

    let (raw_stem, ext) = split_supported_trace_ext(base_segment);

    let mut clean_stem = String::with_capacity(raw_stem.len().min(120));
    let mut last_underscore = false;
    for ch in raw_stem.chars() {
        if clean_stem.len() >= 120 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            clean_stem.push(ch);
            last_underscore = ch == '_';
        } else if (ch.is_whitespace() || ch == '.') && !last_underscore && !clean_stem.is_empty() {
            clean_stem.push('_');
            last_underscore = true;
        }
    }

    let final_stem = clean_stem.trim_matches(|c| c == '_' || c == '-');
    if final_stem.is_empty() {
        return Err(HalError::InvalidInput(format!(
            "Invalid trace file name '{}': use letters, digits, '-' or '_'",
            raw.trim()
        )));
    }
    if crate::storage::is_windows_reserved_stem(final_stem) {
        return Err(HalError::InvalidInput(format!(
            "Invalid trace file name '{final_stem}': reserved device name"
        )));
    }

    Ok(format!("{final_stem}.{ext}"))
}

/// Strict variant for names that must already exist on disk (load / delete / replay): the
/// name must be exactly what [`sanitize_trace_filename`] produces, so nothing is rewritten.
pub fn validate_existing_trace_filename(raw: &str) -> Result<String, HalError> {
    let safe = sanitize_trace_filename(raw)?;
    if safe != raw.trim() {
        return Err(HalError::InvalidInput(format!(
            "Invalid trace file name '{}': expected '{safe}'",
            raw.trim().escape_debug()
        )));
    }
    Ok(safe)
}

/// Display-only name for stateless parsing of in-memory content (never used for disk paths).
fn trace_display_name(raw: &str) -> String {
    sanitize_trace_filename(raw)
        .unwrap_or_else(|_| format!("untitled_trace.{}", trace_format_from_filename(raw)))
}

fn is_supported_trace_file(file_name: &str) -> bool {
    if let Some((_, ext_raw)) = file_name.rsplit_once('.') {
        ext_raw.eq_ignore_ascii_case("trc")
            || ext_raw.eq_ignore_ascii_case("asc")
            || ext_raw.eq_ignore_ascii_case("log")
            || ext_raw.eq_ignore_ascii_case("csv")
            || ext_raw.eq_ignore_ascii_case("blf")
            || ext_raw.eq_ignore_ascii_case("mf4")
    } else {
        false
    }
}

/// Routes BLF and MF4 to binary readers and text formats to [`parse_trace_text`].
pub fn parse_trace_entries_from_bytes(
    file_name: &str,
    raw_bytes: &[u8],
) -> Result<Vec<CompiledReplayEntry>, HalError> {
    nexus_trace::parse_trace_entries_from_bytes(file_name, raw_bytes).map_err(trace_err)
}

fn canonical_path_string(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

fn system_time_to_iso8601_utc(st: SystemTime) -> String {
    let dur = st.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let rem_secs = total_secs % 86_400;
    let hour = rem_secs / 3_600;
    let minute = (rem_secs % 3_600) / 60;
    let second = rem_secs % 60;

    // Howard Hinnant civil-from-days (proleptic Gregorian calendar, UTC)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// In-memory frame-count / duration cache for traces this engine has saved, loaded or
/// replayed. `cmd_list_traces` never parses file bodies; it reports cached stats when the
/// file's size + mtime still match, else `frameCount = 0`, `durationUs = 0`,
/// `statsKnown = false`.
#[derive(Default)]
pub struct TraceStatsCache {
    inner: Mutex<BTreeMap<String, CachedTraceStats>>,
}

#[derive(Clone, Copy)]
struct CachedTraceStats {
    size_bytes: u64,
    modified: Option<SystemTime>,
    frame_count: usize,
    duration_us: u64,
}

impl TraceStatsCache {
    /// Records stats for `file_name` against the file's current size + mtime.
    pub fn record(
        &self,
        file_name: &str,
        meta: &fs::Metadata,
        frame_count: usize,
        duration_us: u64,
    ) {
        let mut inner = self.inner.lock();
        if inner.len() >= crate::storage::MAX_LISTED_ENTRIES && !inner.contains_key(file_name) {
            inner.clear();
        }
        inner.insert(
            file_name.to_string(),
            CachedTraceStats {
                size_bytes: meta.len(),
                modified: meta.modified().ok(),
                frame_count,
                duration_us,
            },
        );
    }

    fn lookup(&self, file_name: &str, meta: &fs::Metadata) -> Option<(usize, u64)> {
        let inner = self.inner.lock();
        let c = inner.get(file_name)?;
        (c.size_bytes == meta.len() && c.modified == meta.modified().ok())
            .then_some((c.frame_count, c.duration_us))
    }

    pub fn forget(&self, file_name: &str) {
        self.inner.lock().remove(file_name);
    }
}

/// Lists all persistent `.trc`, `.asc`, `.log`, `.csv`, `.blf`, and `.mf4` trace files in `traces_dir`
/// (creating `traces_dir` if absent), sorted newest-first.
///
/// WP-8 / HIGH-10: metadata only (name, size, mtime, format from the extension + a BLF header
/// sniff of the first bytes). File bodies are never read or parsed; symlinks and non-regular
/// entries are skipped.
pub fn list_trace_files(
    traces_dir: &Path,
    stats: Option<&TraceStatsCache>,
) -> Result<TraceStorageInfoDto, HalError> {
    crate::storage::create_private_dir_all(traces_dir)
        .map_err(|e| HalError::Adapter(AdapterError::Io(e)))?;
    let canonical_dir = canonical_path_string(traces_dir);
    let canonical_base = fs::canonicalize(traces_dir).unwrap_or_else(|_| traces_dir.to_path_buf());

    let dir_entries =
        fs::read_dir(traces_dir).map_err(|e| HalError::Adapter(AdapterError::Io(e)))?;

    let mut files = Vec::new();
    for entry in dir_entries
        .flatten()
        .take(crate::storage::MAX_LISTED_ENTRIES)
    {
        // `DirEntry::file_type` does not follow symlinks.
        match entry.file_type() {
            Ok(ft) if ft.is_file() => {}
            _ => continue,
        }
        let raw_name = entry.file_name().to_string_lossy().to_string();
        if raw_name.starts_with('.') || !is_supported_trace_file(&raw_name) {
            continue;
        }
        // Only list names that load / delete accept verbatim (no rewriting on the way back).
        if validate_existing_trace_filename(&raw_name).is_err() {
            continue;
        }
        let path = canonical_base.join(&raw_name);
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => m,
            _ => continue,
        };
        let format = if trace_format_from_filename(&raw_name) == "blf" {
            "blf"
        } else {
            // A BLF stream saved with a text extension is still reported as BLF.
            let prefix = crate::storage::read_regular_file_prefix(&path, blf::BLF_FILE_HEADER_SIZE)
                .unwrap_or_default();
            effective_trace_format(&raw_name, &prefix)
        };
        let updated_at = meta
            .modified()
            .map(system_time_to_iso8601_utc)
            .unwrap_or_else(|_| "1970-01-01T00:00:00.000Z".to_string());
        let cached = stats.and_then(|c| c.lookup(&raw_name, &meta));

        files.push(TraceFileSummaryDto {
            file_name: raw_name.clone(),
            file_path: path.to_string_lossy().to_string(),
            format: format.to_string(),
            size_bytes: meta.len(),
            frame_count: cached.map_or(0, |c| c.0),
            duration_us: cached.map_or(0, |c| c.1),
            updated_at,
            stats_known: cached.is_some(),
        });
    }

    files.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.file_name.cmp(&b.file_name))
    });

    Ok(TraceStorageInfoDto {
        traces_dir: canonical_dir,
        files,
    })
}

/// Sanitizes `file_name`, validates binary `.blf` / `.mf4` or text trace `raw_bytes`, writes them
/// (temp file + rename, symlinks refused) to `traces_dir/<safe_name>`, and returns its
/// [`TraceFileSummaryDto`].
pub fn save_trace_file_bytes(
    traces_dir: &Path,
    file_name: &str,
    raw_bytes: &[u8],
) -> Result<TraceFileSummaryDto, HalError> {
    save_trace_file_bytes_cached(traces_dir, file_name, raw_bytes, None)
}

pub(crate) fn save_trace_file_bytes_cached(
    traces_dir: &Path,
    file_name: &str,
    raw_bytes: &[u8],
    stats: Option<&TraceStatsCache>,
) -> Result<TraceFileSummaryDto, HalError> {
    let safe_name = sanitize_trace_filename(file_name)?;
    let entries = parse_trace_entries_from_bytes(&safe_name, raw_bytes)?;
    let duration_us = entries.last().map_or(0, |e| e.rel_us);

    let target_path = crate::storage::resolve_in_dir(traces_dir, &safe_name)?;
    crate::storage::write_regular_file_atomic(&target_path, raw_bytes)?;

    let meta = fs::symlink_metadata(&target_path).ok();
    if let (Some(cache), Some(meta)) = (stats, meta.as_ref()) {
        cache.record(&safe_name, meta, entries.len(), duration_us);
    }
    let updated_at = meta
        .and_then(|m| m.modified().ok())
        .map(system_time_to_iso8601_utc)
        .unwrap_or_else(|| system_time_to_iso8601_utc(SystemTime::now()));

    Ok(TraceFileSummaryDto {
        file_name: safe_name.clone(),
        file_path: target_path.to_string_lossy().to_string(),
        format: effective_trace_format(&safe_name, raw_bytes).to_string(),
        size_bytes: raw_bytes.len() as u64,
        frame_count: entries.len(),
        duration_us,
        updated_at,
        stats_known: true,
    })
}

/// Sanitizes `file_name`, writes text `content` to `traces_dir/<safe_name>`, and returns its [`TraceFileSummaryDto`].
pub fn save_trace_file(
    traces_dir: &Path,
    file_name: &str,
    content: &str,
) -> Result<TraceFileSummaryDto, HalError> {
    save_trace_file_bytes(traces_dir, file_name, content.as_bytes())
}

/// Resolves + reads `traces_dir/<safe_name>` (regular file only, size-capped).
pub(crate) fn read_trace_file_bytes(
    traces_dir: &Path,
    file_name: &str,
) -> Result<(String, std::path::PathBuf, Vec<u8>), HalError> {
    let safe_name = validate_existing_trace_filename(file_name)?;
    let target_path = crate::storage::resolve_in_dir(traces_dir, &safe_name)?;
    if !crate::storage::is_regular_file(&target_path) {
        return Err(HalError::InvalidInput(format!(
            "Trace file '{safe_name}' does not exist in traces directory"
        )));
    }
    let raw_bytes =
        crate::storage::read_regular_file(&target_path, crate::storage::MAX_TRACE_FILE_BYTES)?;
    Ok((safe_name, target_path, raw_bytes))
}

/// Loads and parses `traces_dir/<safe_name>` (binary `.blf` / `.mf4` or text trace) into a [`LoadedTraceFileDto`].
pub fn load_trace_file(traces_dir: &Path, file_name: &str) -> Result<LoadedTraceFileDto, HalError> {
    load_trace_file_cached(traces_dir, file_name, None)
}

pub(crate) fn load_trace_file_cached(
    traces_dir: &Path,
    file_name: &str,
    stats: Option<&TraceStatsCache>,
) -> Result<LoadedTraceFileDto, HalError> {
    let (safe_name, target_path, raw_bytes) = read_trace_file_bytes(traces_dir, file_name)?;
    let meta =
        fs::symlink_metadata(&target_path).map_err(|e| HalError::Adapter(AdapterError::Io(e)))?;
    let entries = parse_trace_entries_from_bytes(&safe_name, &raw_bytes)?;
    let duration_us = entries.last().map_or(0, |e| e.rel_us);
    if let Some(cache) = stats {
        cache.record(&safe_name, &meta, entries.len(), duration_us);
    }
    let updated_at = meta
        .modified()
        .map(system_time_to_iso8601_utc)
        .unwrap_or_else(|_| system_time_to_iso8601_utc(SystemTime::now()));

    let summary = TraceFileSummaryDto {
        file_name: safe_name.clone(),
        file_path: target_path.to_string_lossy().to_string(),
        format: effective_trace_format(&safe_name, &raw_bytes).to_string(),
        size_bytes: raw_bytes.len() as u64,
        frame_count: entries.len(),
        duration_us,
        updated_at,
        stats_known: true,
    };
    let frames = entries_to_chronological_dtos(&entries);

    Ok(LoadedTraceFileDto { summary, frames })
}

/// Deletes `traces_dir/<safe_name>` (regular files only; symlinks are refused).
pub fn delete_trace_file(traces_dir: &Path, file_name: &str) -> Result<(), HalError> {
    let safe_name = validate_existing_trace_filename(file_name)?;
    let target_path = crate::storage::resolve_in_dir(traces_dir, &safe_name)?;
    if !crate::storage::is_regular_file(&target_path) {
        return Err(HalError::InvalidInput(format!(
            "Trace file '{safe_name}' does not exist in traces directory"
        )));
    }
    crate::storage::remove_regular_file(&target_path)
}

/// Statelessly parses binary `.blf` / `.mf4` or text (`.trc`, `.asc`, `.log`, `.csv`) bytes without writing to disk.
pub fn parse_trace_bytes(
    file_name: &str,
    raw_bytes: &[u8],
) -> Result<LoadedTraceFileDto, HalError> {
    let safe_name = trace_display_name(file_name);
    let entries = parse_trace_entries_from_bytes(&safe_name, raw_bytes)?;
    let duration_us = entries.last().map_or(0, |e| e.rel_us);

    let summary = TraceFileSummaryDto {
        file_name: safe_name.clone(),
        file_path: String::new(),
        format: effective_trace_format(&safe_name, raw_bytes).to_string(),
        size_bytes: raw_bytes.len() as u64,
        frame_count: entries.len(),
        duration_us,
        updated_at: system_time_to_iso8601_utc(SystemTime::now()),
        stats_known: true,
    };
    let frames = entries_to_chronological_dtos(&entries);

    Ok(LoadedTraceFileDto { summary, frames })
}

/// Statelessly parses raw text trace content (`.trc`, `.asc`, `.log`, `.csv`) without writing to disk.
pub fn parse_trace_content(file_name: &str, content: &str) -> Result<LoadedTraceFileDto, HalError> {
    parse_trace_bytes(file_name, content.as_bytes())
}

/// Converts normalized [`CompiledReplayEntry`] records into [`ChronologicalFrameDto`] rows
/// anchored at [`SYNTHETIC_TRACE_ORIGIN_US`] (`1,000,000 us`) so relative deltas are preserved verbatim.
pub fn entries_to_chronological_dtos(
    entries: &[CompiledReplayEntry],
) -> Vec<ChronologicalFrameDto> {
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let f = &entry.frame;
        if f.is_error() {
            let err_mask = f.arb_id & EXT_CAN_ID_MASK;
            let payload = f.payload();
            out.push(ChronologicalFrameDto {
                timestamp_us: SYNTHETIC_TRACE_ORIGIN_US.saturating_add(entry.rel_us),
                bus_id: f.bus_id,
                message_key: format!("ERR:0x{err_mask:08X}"),
                arb_id: err_mask,
                is_extended: f.is_extended(),
                is_fd: f.is_fd(),
                is_brs: f.is_brs(),
                is_tx: f.is_tx(),
                is_error: true,
                error_summary: Some(decode_can_error_summary(err_mask, payload)),
                dlc: f.dlc,
                raw_bytes: payload.to_vec(),
            });
        } else {
            let can_id = f.can_id_key();
            out.push(ChronologicalFrameDto {
                timestamp_us: SYNTHETIC_TRACE_ORIGIN_US.saturating_add(entry.rel_us),
                bus_id: f.bus_id,
                message_key: can_id.schema_key(),
                arb_id: can_id.raw_id(),
                is_extended: f.is_extended(),
                is_fd: f.is_fd(),
                is_brs: f.is_brs(),
                is_tx: f.is_tx(),
                is_error: false,
                error_summary: None,
                dlc: f.dlc,
                raw_bytes: f.payload().to_vec(),
            });
        }
    }
    out
}

/// Compiles in-memory [`ChronologicalFrameDto`] frames into origin-normalized, stably-sorted [`CompiledReplayEntry`] records.
pub fn compile_chronological_frames(frames: &[ChronologicalFrameDto]) -> Vec<CompiledReplayEntry> {
    if frames.is_empty() {
        return Vec::new();
    }

    let mut raw: Vec<(u64, RawCanFrame)> = Vec::with_capacity(frames.len());
    for dto in frames {
        if dto.is_error || dto.message_key.starts_with("ERR:") {
            let mut frame = RawCanFrame::zeroed();
            frame.timestamp_us = dto.timestamp_us;
            frame.bus_id = dto.bus_id;
            frame.arb_id = dto.arb_id & EXT_CAN_ID_MASK;
            let len = dto.raw_bytes.len().min(MAX_CLASSICAL_CAN_DLC);
            frame.dlc = dto.dlc.min(MAX_CLASSICAL_CAN_DLC as u8).max(len as u8);
            frame.data[..len].copy_from_slice(&dto.raw_bytes[..len]);
            frame.flags = FLAG_ERROR | if dto.is_tx { FLAG_TX } else { 0 };
            raw.push((dto.timestamp_us, frame));
            continue;
        }

        let can_id = CanIdKey::new_masked(dto.arb_id, dto.is_extended);
        let len = dto.raw_bytes.len().min(MAX_CAN_FD_DLC);
        let slice = &dto.raw_bytes[..len];
        let use_fd = dto.is_fd || len > MAX_CLASSICAL_CAN_DLC;

        let frame_res = if use_fd {
            RawCanFrame::new_fd(dto.bus_id, can_id, slice, dto.is_brs, dto.timestamp_us)
        } else {
            RawCanFrame::new_classical(dto.bus_id, can_id, slice, dto.timestamp_us)
        };

        if let Ok(mut frame) = frame_res {
            if dto.is_tx {
                frame.flags |= FLAG_TX;
            }
            raw.push((dto.timestamp_us, frame));
        }
    }

    raw.sort_by_key(|(ts, _)| *ts);
    let Some(&(origin_us, _)) = raw.first() else {
        return Vec::new();
    };

    raw.into_iter()
        .map(|(ts, mut frame)| {
            let rel_us = ts.saturating_sub(origin_us);
            frame.timestamp_us = SYNTHETIC_TRACE_ORIGIN_US.saturating_add(rel_us);
            CompiledReplayEntry { rel_us, frame }
        })
        .collect()
}

// =============================================================================
// MULTI-FORMAT TRACE PARSER (.trc v1.1 & v2.1, Vector .asc, candump .log, .csv) -> `nexus-trace`
// =============================================================================

/// Parses `.trc` (v1.1 & v2.1), Vector `.asc` (CAN & CANFD), Linux `candump .log`, or NexusCAN `.csv`
/// into origin-normalized (`rel_us` starting at `0`) [`CompiledReplayEntry`] records.
pub fn parse_trace_text(
    file_name: &str,
    content: &str,
) -> Result<Vec<CompiledReplayEntry>, HalError> {
    nexus_trace::parse_trace_text(file_name, content).map_err(trace_err)
}

// =============================================================================
// DETERMINISTIC ZERO-ALLOCATION REPLAY WORKER (`nexus-trace-replay`)
// =============================================================================

/// Restbus ID filter mode applied in `O(log N)` without heap allocations on the replay hot path.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayFilterMode {
    /// Pass all CAN IDs (`"all"`).
    All = 0,
    /// Pass ONLY frames whose `CanIdKey` is in `compiled_filter_keys` (`"include"`).
    Include = 1,
    /// Pass all frames EXCEPT those whose `CanIdKey` is in `compiled_filter_keys` (`"exclude"`).
    Exclude = 2,
}

impl ReplayFilterMode {
    pub fn from_str_checked(raw: &str) -> Result<Self, HalError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
            Ok(Self::All)
        } else if trimmed.eq_ignore_ascii_case("include") {
            Ok(Self::Include)
        } else if trimmed.eq_ignore_ascii_case("exclude") {
            Ok(Self::Exclude)
        } else {
            Err(HalError::InvalidInput(format!(
                "Unsupported replay filterMode '{trimmed}' (expected 'all', 'include', or 'exclude')"
            )))
        }
    }

    #[inline]
    fn from_u8(code: u8) -> Self {
        match code {
            1 => Self::Include,
            2 => Self::Exclude,
            _ => Self::All,
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Include => "include",
            Self::Exclude => "exclude",
        }
    }
}

/// Direction filter (`"all"` | `"rx"` | `"tx"`) evaluated against each trace entry's recorded direction.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectionFilter {
    /// Replay both RX and TX frames (`"all"`).
    All = 0,
    /// Replay only RX frames (`!frame.is_tx()`, `"rx"`).
    RxOnly = 1,
    /// Replay only TX frames (`frame.is_tx()`, `"tx"`).
    TxOnly = 2,
}

impl DirectionFilter {
    pub fn from_str_checked(raw: &str) -> Result<Self, HalError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
            Ok(Self::All)
        } else if trimmed.eq_ignore_ascii_case("rx") {
            Ok(Self::RxOnly)
        } else if trimmed.eq_ignore_ascii_case("tx") {
            Ok(Self::TxOnly)
        } else {
            Err(HalError::InvalidInput(format!(
                "Unsupported replay directionFilter '{trimmed}' (expected 'all', 'rx', or 'tx')"
            )))
        }
    }

    #[inline]
    fn from_u8(code: u8) -> Self {
        match code {
            1 => Self::RxOnly,
            2 => Self::TxOnly,
            _ => Self::All,
        }
    }

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::RxOnly => "rx",
            Self::TxOnly => "tx",
        }
    }
}

/// Parses canonical CAN ID filter keys (e.g. `"STD:0x101"`, `"EXT:0x18FF50E5"`, case-insensitive)
/// into a sorted, deduplicated `Box<[CanIdKey]>` for zero-allocation `binary_search` on the hot path
/// alongside normalized canonical strings (`CanIdKey::schema_key()`).
pub fn compile_filter_keys(
    raw_keys: &[String],
) -> Result<(Box<[CanIdKey]>, Vec<String>), HalError> {
    let mut keys = Vec::with_capacity(raw_keys.len());
    for raw in raw_keys {
        if let Some(key) = parse_single_filter_key(raw)? {
            keys.push(key);
        }
    }
    keys.sort_unstable();
    keys.dedup();
    let normalized = keys.iter().copied().map(CanIdKey::schema_key).collect();
    Ok((keys.into_boxed_slice(), normalized))
}

fn parse_single_filter_key(raw: &str) -> Result<Option<CanIdKey>, HalError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    if let Some((prefix_raw, rest_raw)) = trimmed.split_once(':') {
        let prefix = prefix_raw.trim();
        let rest = rest_raw.trim();
        let after_0x = rest
            .strip_prefix("0x")
            .or_else(|| rest.strip_prefix("0X"))
            .unwrap_or(rest);
        let hex_digits = after_0x.strip_suffix(['x', 'X']).unwrap_or(after_0x).trim();
        if hex_digits.is_empty() {
            return Err(HalError::InvalidInput(format!(
                "Invalid CAN ID filter key '{trimmed}'"
            )));
        }
        let parsed = u32::from_str_radix(hex_digits, 16).map_err(|_| {
            HalError::InvalidInput(format!("Invalid hex CAN ID in filter key '{trimmed}'"))
        })?;

        if prefix.eq_ignore_ascii_case("STD") {
            let key = u16::try_from(parsed)
                .ok()
                .and_then(CanIdKey::new_standard)
                .ok_or_else(|| {
                    HalError::InvalidInput(format!(
                        "Standard 11-bit CAN ID filter key '{trimmed}' exceeds 0x7FF"
                    ))
                })?;
            Ok(Some(key))
        } else if prefix.eq_ignore_ascii_case("EXT") {
            let key = CanIdKey::new_extended(parsed).ok_or_else(|| {
                HalError::InvalidInput(format!(
                    "Extended 29-bit CAN ID filter key '{trimmed}' exceeds 0x1FFFFFFF"
                ))
            })?;
            Ok(Some(key))
        } else {
            Err(HalError::InvalidInput(format!(
                "Unsupported CAN ID filter key prefix '{prefix}' in '{trimmed}' (expected 'STD:' or 'EXT:')"
            )))
        }
    } else {
        let after_0x = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or(trimmed);
        let (hex_digits, explicit_ext) = match after_0x.strip_suffix(['x', 'X']) {
            Some(s) => (s.trim(), true),
            None => (after_0x.trim(), false),
        };
        if hex_digits.is_empty() {
            return Err(HalError::InvalidInput(format!(
                "Invalid CAN ID filter key '{trimmed}'"
            )));
        }
        let parsed = u32::from_str_radix(hex_digits, 16).map_err(|_| {
            HalError::InvalidInput(format!("Invalid hex CAN ID in filter key '{trimmed}'"))
        })?;
        if explicit_ext || parsed > STD_CAN_ID_MASK || hex_digits.len() == 8 {
            let key = CanIdKey::new_extended(parsed).ok_or_else(|| {
                HalError::InvalidInput(format!(
                    "Extended 29-bit CAN ID filter key '{trimmed}' exceeds 0x1FFFFFFF"
                ))
            })?;
            Ok(Some(key))
        } else {
            let key = CanIdKey::new_standard(parsed as u16).ok_or_else(|| {
                HalError::InvalidInput(format!(
                    "Standard 11-bit CAN ID filter key '{trimmed}' exceeds 0x7FF"
                ))
            })?;
            Ok(Some(key))
        }
    }
}

#[inline]
fn clamp_replay_speed(raw: f64) -> f64 {
    if !raw.is_finite() || raw <= 0.0 {
        1.0
    } else {
        raw.clamp(0.05, 100.0)
    }
}

#[inline]
fn state_code_to_str(code: u8) -> &'static str {
    match code {
        STATE_PLAYING => "playing",
        STATE_PAUSED => "paused",
        STATE_COMPLETED => "completed",
        _ => "idle",
    }
}

struct ReplayStartSession {
    source_name: String,
    entries: Box<[CompiledReplayEntry]>,
    speed_factor: f64,
    loop_playback: bool,
    bus_override: Option<u8>,
    transmit_to_hardware: bool,
    filter_mode: ReplayFilterMode,
    compiled_filter_keys: Box<[CanIdKey]>,
    normalized_filter_keys: Vec<String>,
    direction_filter: DirectionFilter,
}

enum ReplayCommand {
    Start(ReplayStartSession, Sender<TraceReplayStatusDto>),
    Control(
        TraceReplayControlArgsDto,
        Sender<Result<TraceReplayStatusDto, HalError>>,
    ),
    StopSync(Sender<()>),
    Shutdown,
}

struct ReplaySharedStatus {
    state_code: AtomicU8,
    source_name: RwLock<String>,
    current_index: AtomicUsize,
    total_frames: AtomicUsize,
    elapsed_us: AtomicU64,
    duration_us: AtomicU64,
    speed_bits: AtomicU64,
    loop_playback: AtomicBool,
    bus_override: AtomicU16,
    transmit_to_hardware: AtomicBool,
    filter_mode: AtomicU8,
    filter_keys: RwLock<Vec<String>>,
    direction_filter: AtomicU8,
    dispatched_frames: AtomicU64,
    filtered_out_frames: AtomicU64,
    hw_tx_frames: Arc<AtomicU64>,
}

impl ReplaySharedStatus {
    fn new() -> Self {
        Self {
            state_code: AtomicU8::new(STATE_IDLE),
            source_name: RwLock::new(String::new()),
            current_index: AtomicUsize::new(0),
            total_frames: AtomicUsize::new(0),
            elapsed_us: AtomicU64::new(0),
            duration_us: AtomicU64::new(0),
            speed_bits: AtomicU64::new(1.0f64.to_bits()),
            loop_playback: AtomicBool::new(false),
            bus_override: AtomicU16::new(NO_BUS_OVERRIDE),
            transmit_to_hardware: AtomicBool::new(false),
            filter_mode: AtomicU8::new(ReplayFilterMode::All as u8),
            filter_keys: RwLock::new(Vec::new()),
            direction_filter: AtomicU8::new(DirectionFilter::All as u8),
            dispatched_frames: AtomicU64::new(0),
            filtered_out_frames: AtomicU64::new(0),
            hw_tx_frames: Arc::new(AtomicU64::new(0)),
        }
    }

    #[inline]
    fn set_bus_override(&self, ov: Option<u8>) {
        let encoded = ov.map_or(NO_BUS_OVERRIDE, u16::from);
        self.bus_override.store(encoded, Ordering::Release);
    }

    #[inline]
    fn get_bus_override(&self) -> Option<u8> {
        let v = self.bus_override.load(Ordering::Acquire);
        if v == NO_BUS_OVERRIDE {
            None
        } else {
            Some((v & 0xFF) as u8)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_all(
        &self,
        state_code: u8,
        current_index: usize,
        total_frames: usize,
        elapsed_us: u64,
        duration_us: u64,
        speed_factor: f64,
        loop_playback: bool,
        bus_override: Option<u8>,
        transmit_to_hardware: bool,
        filter_mode: ReplayFilterMode,
        normalized_filter_keys: Vec<String>,
        direction_filter: DirectionFilter,
    ) {
        self.current_index.store(current_index, Ordering::Release);
        self.total_frames.store(total_frames, Ordering::Release);
        self.elapsed_us.store(elapsed_us, Ordering::Release);
        self.duration_us.store(duration_us, Ordering::Release);
        self.speed_bits
            .store(speed_factor.to_bits(), Ordering::Release);
        self.loop_playback.store(loop_playback, Ordering::Release);
        self.set_bus_override(bus_override);
        self.transmit_to_hardware
            .store(transmit_to_hardware, Ordering::Release);
        self.filter_mode.store(filter_mode as u8, Ordering::Release);
        *self.filter_keys.write() = normalized_filter_keys;
        self.direction_filter
            .store(direction_filter as u8, Ordering::Release);
        self.dispatched_frames.store(0, Ordering::Release);
        self.filtered_out_frames.store(0, Ordering::Release);
        self.hw_tx_frames.store(0, Ordering::Release);
        self.state_code.store(state_code, Ordering::Release);
    }

    fn snapshot(&self) -> TraceReplayStatusDto {
        TraceReplayStatusDto {
            state: state_code_to_str(self.state_code.load(Ordering::Acquire)).to_string(),
            source_name: self.source_name.read().clone(),
            current_index: self.current_index.load(Ordering::Acquire),
            total_frames: self.total_frames.load(Ordering::Acquire),
            elapsed_us: self.elapsed_us.load(Ordering::Acquire),
            duration_us: self.duration_us.load(Ordering::Acquire),
            speed_factor: f64::from_bits(self.speed_bits.load(Ordering::Acquire)),
            loop_playback: self.loop_playback.load(Ordering::Acquire),
            bus_override: self.get_bus_override(),
            transmit_to_hardware: self.transmit_to_hardware.load(Ordering::Acquire),
            filter_mode: ReplayFilterMode::from_u8(self.filter_mode.load(Ordering::Acquire))
                .as_str()
                .to_string(),
            filter_keys: self.filter_keys.read().clone(),
            direction_filter: DirectionFilter::from_u8(
                self.direction_filter.load(Ordering::Acquire),
            )
            .as_str()
            .to_string(),
            dispatched_frames: self.dispatched_frames.load(Ordering::Acquire),
            filtered_out_frames: self.filtered_out_frames.load(Ordering::Acquire),
            hw_tx_frames: self.hw_tx_frames.load(Ordering::Acquire),
        }
    }
}

/// Thread-safe handle managing the `nexus-trace-replay` worker thread.
pub(crate) struct ReplayController {
    shared: Arc<ReplaySharedStatus>,
    ctrl_tx: Sender<ReplayCommand>,
    tx_panic_latched: Arc<AtomicBool>,
    worker_join: Mutex<Option<JoinHandle<()>>>,
}

impl ReplayController {
    pub(crate) fn spawn(
        frame_tx: Sender<RawCanFrame>,
        dropped_frames: Arc<AtomicU64>,
        buses: Arc<Mutex<BTreeMap<BusId, ConnectedBusHandle>>>,
        tx_panic_latched: Arc<AtomicBool>,
        engine_stop: Arc<AtomicBool>,
    ) -> Self {
        let shared = Arc::new(ReplaySharedStatus::new());
        let (ctrl_tx, ctrl_rx) = bounded::<ReplayCommand>(32);

        let worker_shared = Arc::clone(&shared);
        let worker_panic = Arc::clone(&tx_panic_latched);

        let handle = thread::Builder::new()
            .name("nexus-trace-replay".to_string())
            .spawn(move || {
                run_replay_worker_loop(
                    ctrl_rx,
                    worker_shared,
                    frame_tx,
                    dropped_frames,
                    buses,
                    worker_panic,
                    engine_stop,
                );
            })
            .expect("failed to spawn nexus-trace-replay thread");

        Self {
            shared,
            ctrl_tx,
            tx_panic_latched,
            worker_join: Mutex::new(Some(handle)),
        }
    }

    /// Lock-free / wait-free snapshot of replay status read at 60Hz by `emit_snapshot_now`.
    #[inline]
    pub(crate) fn status_snapshot(&self) -> TraceReplayStatusDto {
        self.shared.snapshot()
    }

    /// Immediately disarms physical hardware TX output during `cmd_panic_stop_tx` without stopping virtual replay.
    #[inline]
    pub(crate) fn disarm_hardware_tx(&self) {
        self.shared
            .transmit_to_hardware
            .store(false, Ordering::Release);
    }

    /// Synchronously stops any active replay before `reset_telemetry_first` drains `frame_rx`.
    pub(crate) fn stop_sync(&self) {
        let (tx, rx) = bounded(1);
        if self.ctrl_tx.send(ReplayCommand::StopSync(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_millis(50));
        }
    }

    pub(crate) fn start_compiled(
        &self,
        source_name: String,
        entries: Vec<CompiledReplayEntry>,
        args: &StartTraceReplayArgsDto,
    ) -> Result<TraceReplayStatusDto, HalError> {
        if entries.is_empty() {
            return Err(HalError::InvalidInput(
                "Trace kaydında oynatılacak çerçeve bulunamadı".to_string(),
            ));
        }

        let filter_mode = ReplayFilterMode::from_str_checked(&args.filter_mode)?;
        let direction_filter = DirectionFilter::from_str_checked(&args.direction_filter)?;
        let (compiled_filter_keys, normalized_filter_keys) =
            compile_filter_keys(&args.filter_keys)?;

        let effective_hw_tx =
            args.transmit_to_hardware && !self.tx_panic_latched.load(Ordering::Acquire);
        let session = ReplayStartSession {
            source_name,
            entries: entries.into_boxed_slice(),
            speed_factor: clamp_replay_speed(args.speed_factor),
            loop_playback: args.loop_playback,
            bus_override: args.bus_override,
            transmit_to_hardware: effective_hw_tx,
            filter_mode,
            compiled_filter_keys,
            normalized_filter_keys,
            direction_filter,
        };

        let (reply_tx, reply_rx) = bounded(1);
        self.ctrl_tx
            .send(ReplayCommand::Start(session, reply_tx))
            .map_err(|_| HalError::InvalidInput("Trace replay thread stopped".to_string()))?;

        reply_rx
            .recv_timeout(Duration::from_millis(250))
            .map_err(|_| {
                HalError::InvalidInput("Timed out waiting for trace replay start".to_string())
            })
    }

    pub(crate) fn control(
        &self,
        ctrl: TraceReplayControlArgsDto,
    ) -> Result<TraceReplayStatusDto, HalError> {
        let (reply_tx, reply_rx) = bounded(1);
        self.ctrl_tx
            .send(ReplayCommand::Control(ctrl, reply_tx))
            .map_err(|_| HalError::InvalidInput("Trace replay thread stopped".to_string()))?;

        reply_rx
            .recv_timeout(Duration::from_millis(250))
            .map_err(|_| {
                HalError::InvalidInput("Timed out waiting for trace replay control".to_string())
            })?
    }

    pub(crate) fn shutdown(&self) {
        self.disarm_hardware_tx();
        let _ = self.ctrl_tx.try_send(ReplayCommand::Shutdown);
        if let Some(handle) = self.worker_join.lock().take() {
            let _ = handle.join();
        }
    }
}

struct WorkerState {
    entries: Box<[CompiledReplayEntry]>,
    playing: bool,
    completed: bool,
    cursor: usize,
    duration_us: u64,
    base_elapsed_us: u64,
    anchor_instant: Instant,
    speed_factor: f64,
    loop_playback: bool,
    bus_override: Option<u8>,
    filter_mode: ReplayFilterMode,
    compiled_filter_keys: Box<[CanIdKey]>,
    direction_filter: DirectionFilter,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            entries: Box::new([]),
            playing: false,
            completed: false,
            cursor: 0,
            duration_us: 0,
            base_elapsed_us: 0,
            anchor_instant: Instant::now(),
            speed_factor: 1.0,
            loop_playback: false,
            bus_override: None,
            filter_mode: ReplayFilterMode::All,
            compiled_filter_keys: Box::new([]),
            direction_filter: DirectionFilter::All,
        }
    }

    #[inline]
    fn current_elapsed_us(&self, now: Instant) -> u64 {
        if self.playing {
            let wall_secs = now
                .saturating_duration_since(self.anchor_instant)
                .as_secs_f64();
            let scaled_us = (wall_secs * self.speed_factor * 1_000_000.0) as u64;
            self.base_elapsed_us.saturating_add(scaled_us)
        } else if self.completed {
            self.duration_us
        } else {
            self.base_elapsed_us
        }
    }
}

fn run_replay_worker_loop(
    ctrl_rx: Receiver<ReplayCommand>,
    shared: Arc<ReplaySharedStatus>,
    frame_tx: Sender<RawCanFrame>,
    dropped_frames: Arc<AtomicU64>,
    buses: Arc<Mutex<BTreeMap<BusId, ConnectedBusHandle>>>,
    tx_panic_latched: Arc<AtomicBool>,
    engine_stop: Arc<AtomicBool>,
) {
    let mut st = WorkerState::new();
    let max_idle_wait = Duration::from_millis(2);

    while !engine_stop.load(Ordering::Acquire) {
        // 1. Drain all pending control messages immediately (< 2ms responsiveness)
        while let Ok(cmd) = ctrl_rx.try_recv() {
            if handle_worker_command(
                cmd,
                &mut st,
                &shared,
                &frame_tx,
                &dropped_frames,
                &buses,
                &tx_panic_latched,
            ) {
                return;
            }
        }

        if engine_stop.load(Ordering::Acquire) {
            break;
        }

        if !st.playing || st.entries.is_empty() {
            if let Ok(cmd) = ctrl_rx.recv_timeout(max_idle_wait) {
                if handle_worker_command(
                    cmd,
                    &mut st,
                    &shared,
                    &frame_tx,
                    &dropped_frames,
                    &buses,
                    &tx_panic_latched,
                ) {
                    return;
                }
            }
            continue;
        }

        // 2. Zero-allocation hot playback dispatch
        dispatch_due_frames(
            &mut st,
            &shared,
            &frame_tx,
            &dropped_frames,
            &buses,
            &tx_panic_latched,
        );

        if !st.playing {
            continue;
        }

        // 3. Compute exact sleep window up to next frame (capped at 2ms for instant Pause/Stop/Seek)
        let wait = if st.cursor < st.entries.len() {
            let now = Instant::now();
            let elapsed_us = st.current_elapsed_us(now);
            let next_rel_us = st.entries[st.cursor].rel_us;
            if next_rel_us <= elapsed_us {
                Duration::ZERO
            } else {
                let rem_trace_us = next_rel_us - elapsed_us;
                let rem_wall_secs = (rem_trace_us as f64) / (st.speed_factor * 1_000_000.0);
                Duration::from_secs_f64(rem_wall_secs.max(0.0)).min(max_idle_wait)
            }
        } else {
            max_idle_wait
        };

        if !wait.is_zero() {
            if let Ok(cmd) = ctrl_rx.recv_timeout(wait) {
                if handle_worker_command(
                    cmd,
                    &mut st,
                    &shared,
                    &frame_tx,
                    &dropped_frames,
                    &buses,
                    &tx_panic_latched,
                ) {
                    return;
                }
            }
        }
    }
}

/// Returns `true` if `ReplayCommand::Shutdown` was received.
fn handle_worker_command(
    cmd: ReplayCommand,
    st: &mut WorkerState,
    shared: &ReplaySharedStatus,
    frame_tx: &Sender<RawCanFrame>,
    dropped_frames: &AtomicU64,
    buses: &Mutex<BTreeMap<BusId, ConnectedBusHandle>>,
    tx_panic_latched: &AtomicBool,
) -> bool {
    match cmd {
        ReplayCommand::Shutdown => return true,
        ReplayCommand::StopSync(ack_tx) => {
            reset_worker_to_idle(st, shared);
            let _ = ack_tx.send(());
        }
        ReplayCommand::Start(session, reply_tx) => {
            st.duration_us = session.entries.last().map_or(0, |e| e.rel_us);
            st.entries = session.entries;
            st.cursor = 0;
            st.base_elapsed_us = 0;
            st.anchor_instant = Instant::now();
            st.speed_factor = session.speed_factor;
            st.loop_playback = session.loop_playback;
            st.bus_override = session.bus_override;
            st.filter_mode = session.filter_mode;
            st.compiled_filter_keys = session.compiled_filter_keys;
            st.direction_filter = session.direction_filter;
            st.playing = true;
            st.completed = false;

            *shared.source_name.write() = session.source_name;
            shared.sync_all(
                STATE_PLAYING,
                0,
                st.entries.len(),
                0,
                st.duration_us,
                st.speed_factor,
                st.loop_playback,
                st.bus_override,
                session.transmit_to_hardware,
                st.filter_mode,
                session.normalized_filter_keys,
                st.direction_filter,
            );

            // Dispatch initial `rel_us == 0` frames immediately so callers see instant playback start
            dispatch_due_frames(
                st,
                shared,
                frame_tx,
                dropped_frames,
                buses,
                tx_panic_latched,
            );
            let _ = reply_tx.send(shared.snapshot());
        }
        ReplayCommand::Control(ctrl, reply_tx) => {
            let res = apply_control_action(ctrl, st, shared, tx_panic_latched);
            let _ = reply_tx.send(res);
        }
    }
    false
}

fn reset_worker_to_idle(st: &mut WorkerState, shared: &ReplaySharedStatus) {
    st.playing = false;
    st.completed = false;
    st.cursor = 0;
    st.duration_us = 0;
    st.base_elapsed_us = 0;
    st.entries = Box::new([]);
    st.filter_mode = ReplayFilterMode::All;
    st.compiled_filter_keys = Box::new([]);
    st.direction_filter = DirectionFilter::All;
    shared.source_name.write().clear();
    shared.sync_all(
        STATE_IDLE,
        0,
        0,
        0,
        0,
        st.speed_factor,
        st.loop_playback,
        st.bus_override,
        false,
        ReplayFilterMode::All,
        Vec::new(),
        DirectionFilter::All,
    );
}

fn apply_control_action(
    ctrl: TraceReplayControlArgsDto,
    st: &mut WorkerState,
    shared: &ReplaySharedStatus,
    tx_panic_latched: &AtomicBool,
) -> Result<TraceReplayStatusDto, HalError> {
    let now = Instant::now();
    match ctrl.action.trim().to_ascii_lowercase().as_str() {
        "pause" => {
            if st.playing {
                let clamped = st.current_elapsed_us(now).min(st.duration_us);
                st.base_elapsed_us = clamped;
                st.playing = false;
                shared.elapsed_us.store(clamped, Ordering::Release);
                shared.state_code.store(STATE_PAUSED, Ordering::Release);
            }
            Ok(shared.snapshot())
        }
        "resume" => {
            if !st.entries.is_empty() && !st.playing {
                if st.completed || st.base_elapsed_us >= st.duration_us {
                    st.cursor = 0;
                    st.base_elapsed_us = 0;
                }
                st.anchor_instant = now;
                st.playing = true;
                st.completed = false;
                shared.current_index.store(st.cursor, Ordering::Release);
                shared
                    .elapsed_us
                    .store(st.base_elapsed_us, Ordering::Release);
                shared.state_code.store(STATE_PLAYING, Ordering::Release);
            }
            Ok(shared.snapshot())
        }
        "stop" => {
            reset_worker_to_idle(st, shared);
            Ok(shared.snapshot())
        }
        "seek" => {
            if !st.entries.is_empty() {
                let target_us = ctrl.seek_us.unwrap_or(0).min(st.duration_us);
                st.cursor = st.entries.partition_point(|e| e.rel_us < target_us);
                st.base_elapsed_us = target_us;
                st.anchor_instant = now;
                if st.completed && target_us < st.duration_us {
                    st.completed = false;
                    shared.state_code.store(STATE_PAUSED, Ordering::Release);
                }
                shared.current_index.store(st.cursor, Ordering::Release);
                shared.elapsed_us.store(target_us, Ordering::Release);
            }
            Ok(shared.snapshot())
        }
        "configure" => {
            // Validate all Restbus filter inputs upfront before mutating live worker state
            let parsed_filter_mode = match ctrl.filter_mode.as_deref() {
                Some(raw_mode) => Some(ReplayFilterMode::from_str_checked(raw_mode)?),
                None => None,
            };
            let parsed_dir_filter = match ctrl.direction_filter.as_deref() {
                Some(raw_dir) => Some(DirectionFilter::from_str_checked(raw_dir)?),
                None => None,
            };
            let parsed_keys = if ctrl.update_filter_keys || ctrl.filter_keys.is_some() {
                let slice = ctrl.filter_keys.as_deref().unwrap_or(&[]);
                Some(compile_filter_keys(slice)?)
            } else {
                None
            };

            if let Some(new_speed) = ctrl.speed_factor {
                if st.playing {
                    st.base_elapsed_us = st.current_elapsed_us(now).min(st.duration_us);
                    st.anchor_instant = now;
                    shared
                        .elapsed_us
                        .store(st.base_elapsed_us, Ordering::Release);
                }
                st.speed_factor = clamp_replay_speed(new_speed);
                shared
                    .speed_bits
                    .store(st.speed_factor.to_bits(), Ordering::Release);
            }
            if let Some(lp) = ctrl.loop_playback {
                st.loop_playback = lp;
                shared.loop_playback.store(lp, Ordering::Release);
            }
            if ctrl.update_bus_override || ctrl.bus_override.is_some() {
                st.bus_override = ctrl.bus_override;
                shared.set_bus_override(st.bus_override);
            }
            if let Some(hw_tx) = ctrl.transmit_to_hardware {
                let allowed = hw_tx && !tx_panic_latched.load(Ordering::Acquire);
                shared
                    .transmit_to_hardware
                    .store(allowed, Ordering::Release);
            }
            if let Some(fm) = parsed_filter_mode {
                st.filter_mode = fm;
                shared.filter_mode.store(fm as u8, Ordering::Release);
            }
            if let Some((compiled_keys, normalized_keys)) = parsed_keys {
                st.compiled_filter_keys = compiled_keys;
                *shared.filter_keys.write() = normalized_keys;
            }
            if let Some(df) = parsed_dir_filter {
                st.direction_filter = df;
                shared.direction_filter.store(df as u8, Ordering::Release);
            }
            Ok(shared.snapshot())
        }
        other => Err(HalError::InvalidInput(format!(
            "Unsupported trace replay control action: '{other}'"
        ))),
    }
}

#[inline]
fn dispatch_due_frames(
    st: &mut WorkerState,
    shared: &ReplaySharedStatus,
    frame_tx: &Sender<RawCanFrame>,
    dropped_frames: &AtomicU64,
    buses: &Mutex<BTreeMap<BusId, ConnectedBusHandle>>,
    tx_panic_latched: &AtomicBool,
) {
    let now = Instant::now();
    let elapsed_us = st.current_elapsed_us(now);
    let hw_tx_enabled = shared.transmit_to_hardware.load(Ordering::Acquire)
        && !tx_panic_latched.load(Ordering::Acquire);

    // Zero heap allocations inside this hot loop: `CompiledReplayEntry` & `RawCanFrame` are `Copy`,
    // and ID filtering runs via `O(log N)` binary search over `st.compiled_filter_keys`.
    let mut batch_guard = 0usize;
    while st.cursor < st.entries.len()
        && st.entries[st.cursor].rel_us <= elapsed_us
        && batch_guard < 8_192
    {
        let entry = st.entries[st.cursor];
        st.cursor += 1;
        batch_guard += 1;

        // 1. Direction filter (`"all"` | `"rx"` | `"tx"`)
        let dir_pass = match st.direction_filter {
            DirectionFilter::All => true,
            DirectionFilter::RxOnly => !entry.frame.is_tx(),
            DirectionFilter::TxOnly => entry.frame.is_tx(),
        };
        if !dir_pass {
            shared.filtered_out_frames.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        // 2. Restbus CAN ID filter (`"all"` | `"include"` | `"exclude"`)
        let id_pass = match st.filter_mode {
            ReplayFilterMode::All => true,
            ReplayFilterMode::Include => st
                .compiled_filter_keys
                .binary_search(&entry.frame.can_id_key())
                .is_ok(),
            ReplayFilterMode::Exclude => st
                .compiled_filter_keys
                .binary_search(&entry.frame.can_id_key())
                .is_err(),
        };
        if !id_pass {
            shared.filtered_out_frames.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        shared.dispatched_frames.fetch_add(1, Ordering::Relaxed);

        let mut out_frame = entry.frame;
        out_frame.timestamp_us = now_monotonic_us().max(1);
        if let Some(ov_bus) = st.bus_override {
            out_frame.bus_id = ov_bus;
        }

        // Virtual injection into StateTable preserves the entry's recorded RX/TX direction flag
        if let Err(TrySendError::Full(_)) = frame_tx.try_send(out_frame) {
            dropped_frames.fetch_add(1, Ordering::Relaxed);
        }

        // Physical Restbus TX onto connected hardware (strictly enforcing Listen-Only, tx_armed & Panic Stop,
        // and NEVER transmitting recorded CAN error frames onto a physical bus!)
        if hw_tx_enabled && !out_frame.is_error() && !tx_panic_latched.load(Ordering::Acquire) {
            let guard = buses.lock();
            if let Some(bus) = guard.get(&out_frame.bus_id) {
                // Epoch captured under the buses lock, before the arm check: a racing Panic
                // Stop either disarms here or invalidates the epoch at the bus-io gate.
                let epoch = bus.tx_epoch.load(Ordering::Acquire);
                if bus.is_connected()
                    && !bus.listen_only
                    && !tx_panic_latched.load(Ordering::Acquire)
                    && bus.tx_armed.load(Ordering::Acquire)
                {
                    let mut hw_frame = out_frame;
                    hw_frame.flags &= !FLAG_TX;
                    let _ = bus.tx_sender.try_send(TxDispatchRequest {
                        frame: hw_frame,
                        ack: None,
                        suppress_echo: true,
                        hw_tx_counter: Some(Arc::clone(&shared.hw_tx_frames)),
                        origin: super::diag_tap::TxOrigin::Other,
                        epoch,
                    });
                }
            }
        }
    }

    if st.cursor >= st.entries.len() {
        if st.loop_playback {
            st.cursor = 0;
            st.base_elapsed_us = 0;
            st.anchor_instant = if st.duration_us == 0 {
                // Prevent tight spin on degenerate 0us single-frame looped traces
                Instant::now() + Duration::from_millis(1)
            } else {
                Instant::now()
            };
            shared.current_index.store(0, Ordering::Release);
            shared.elapsed_us.store(0, Ordering::Release);
        } else {
            st.playing = false;
            st.completed = true;
            st.base_elapsed_us = st.duration_us;
            shared
                .current_index
                .store(st.entries.len(), Ordering::Release);
            shared.elapsed_us.store(st.duration_us, Ordering::Release);
            shared.state_code.store(STATE_COMPLETED, Ordering::Release);
        }
    } else {
        shared.current_index.store(st.cursor, Ordering::Relaxed);
        shared
            .elapsed_us
            .store(elapsed_us.min(st.duration_us), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::mock_drv::MOCK0_DEVICE_ID;
    use crate::dto::ChannelConfigDto;
    use crate::pipeline::PipelineEngine;
    use crate::registry::DriverRegistry;

    #[test]
    fn sanitize_trace_filename_blocks_path_traversal_and_preserves_extensions() {
        let ok = |raw: &str| sanitize_trace_filename(raw).expect(raw);
        assert_eq!(ok("evil.trc"), "evil.trc");
        assert_eq!(ok("dyno run 01.ASC"), "dyno_run_01.asc");
        assert_eq!(ok("vcan_capture.LOG"), "vcan_capture.log");
        assert_eq!(ok("bms_export.CSV"), "bms_export.csv");
        assert_eq!(ok("Vector_CANFD_01.BLF"), "Vector_CANFD_01.blf");
        assert_eq!(ok("run.2024.unknown"), "run_2024_unknown.trc");
        assert_eq!(ok("capture"), "capture.trc");

        // WP-8: path-like, empty, dotted and reserved names are errors, never rewritten.
        for bad in [
            "../evil.trc",
            "..\\..\\etc\\passwd",
            "../../logs/dyno run 01.ASC",
            "/etc/passwd",
            "C:evil.trc",
            "..",
            ".",
            "",
            "   ",
            ".hidden.trc",
            "bad..double..dots.unknown",
            "x\0y.trc",
            "line\nbreak.trc",
            "!!!.trc",
            "CON.trc",
            "nul.asc",
        ] {
            assert!(
                sanitize_trace_filename(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }

        // Strict variant used for load / delete: no normalization at all.
        assert_eq!(
            validate_existing_trace_filename("evil.trc").unwrap(),
            "evil.trc"
        );
        assert!(validate_existing_trace_filename("dyno run.asc").is_err());
        assert!(validate_existing_trace_filename("upper.TRC").is_err());
        assert!(validate_existing_trace_filename("noext").is_err());
    }

    #[test]
    fn traces_storage_crud_and_path_traversal_isolation() {
        let tmp_root = std::env::temp_dir().join(format!(
            "nexuscan-traces-crud-{}-{}",
            std::process::id(),
            now_monotonic_us()
        ));
        let traces_dir = tmp_root.join("traces");
        let _ = fs::remove_dir_all(&tmp_root);

        let trc_payload = "\
;$FILEVERSION=2.1
;$COLUMNS=N,O,T,B,I,d,L,D
1 0.000 DT 1 0101 Rx 8 10 27 00 00 00 00 00 00
2 25.000 DT 1 0101 Rx 8 20 4E 00 00 00 00 00 00
";

        // WP-8: path traversal is an error, nothing is written anywhere.
        assert!(save_trace_file(&traces_dir, "../evil.trc", trc_payload).is_err());
        assert!(!tmp_root.join("evil.trc").exists());

        let saved = save_trace_file(&traces_dir, "evil.trc", trc_payload).expect("save evil.trc");
        assert_eq!(saved.file_name, "evil.trc");
        assert_eq!(saved.format, "trc");
        assert_eq!(saved.frame_count, 2);
        assert_eq!(saved.duration_us, 25_000);
        assert!(!tmp_root.join("evil.trc").exists());
        assert!(traces_dir.join("evil.trc").is_file());

        let listed = list_trace_files(&traces_dir, None).expect("list traces");
        assert_eq!(listed.files.len(), 1);
        assert_eq!(listed.files[0].file_name, "evil.trc");
        assert!(!listed.traces_dir.is_empty());

        assert!(load_trace_file(&traces_dir, "../evil.trc").is_err());
        let loaded = load_trace_file(&traces_dir, "evil.trc").expect("load evil.trc");
        assert_eq!(loaded.summary.frame_count, 2);
        assert_eq!(loaded.frames.len(), 2);
        assert_eq!(
            loaded.frames[1].timestamp_us - loaded.frames[0].timestamp_us,
            25_000
        );

        delete_trace_file(&traces_dir, "evil.trc").expect("delete evil.trc");
        assert!(list_trace_files(&traces_dir, None)
            .expect("list empty")
            .files
            .is_empty());

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn pipeline_engine_trace_replay_decoding_seek_pause_panic_disarm_and_stop() {
        let tmp_root = std::env::temp_dir().join(format!(
            "nexuscan-replay-engine-{}-{}",
            std::process::id(),
            now_monotonic_us()
        ));
        let projects_dir = tmp_root.join("projects");
        let traces_dir = tmp_root.join("traces");
        let _ = fs::remove_dir_all(&tmp_root);

        let engine = PipelineEngine::with_storage_dirs(
            DriverRegistry::with_builtin_drivers(),
            projects_dir,
            traces_dir,
        );

        let schema = engine
            .cmd_load_preset_databases()
            .expect("load preset databases");
        let rpm_sig_id = schema
            .signals
            .iter()
            .find(|s| s.name == "MotorSpeedRpm")
            .expect("MotorSpeedRpm in preset schema")
            .signal_id;

        // Empty replay must return exact Turkish validation error
        let empty_err = engine
            .cmd_start_trace_replay(StartTraceReplayArgsDto {
                source_name: "empty.trc".to_string(),
                frames: Some(Vec::new()),
                ..StartTraceReplayArgsDto::default()
            })
            .expect_err("empty trace must fail");
        assert!(empty_err
            .to_string()
            .contains("Trace kaydında oynatılacak çerçeve bulunamadı"));

        // Save a 5-frame `.trc` file spanning 200ms (`0ms, 50ms, 100ms, 150ms, 200ms`)
        // MotorSpeedRpm factor = 0.5 -> raw 0x0FA0 (4000) => 2000.0 rpm on frame #1!
        let trc_content = "\
;$FILEVERSION=2.1
;$COLUMNS=N,O,T,B,I,d,L,D
1   0.000 DT 1 0101 Tx 8 A0 0F 00 00 00 00 00 00
2  50.000 DT 1 0101 Rx 8 B0 0F 00 00 00 00 00 00
3 100.000 DT 1 0101 Rx 8 C0 0F 00 00 00 00 00 00
4 150.000 DT 1 0101 Rx 8 D0 0F 00 00 00 00 00 00
5 200.000 DT 1 0101 Rx 8 E0 0F 00 00 00 00 00 00
";
        let summary = engine
            .cmd_save_trace_file(
                "drive_test.trc".to_string(),
                Some(trc_content.to_string()),
                None,
            )
            .expect("save trace file");
        assert_eq!(summary.frame_count, 5);
        assert_eq!(summary.duration_us, 200_000);

        // Connect mock0 on Bus 0 in Listen-Only mode to verify hardware TX safety lock is respected
        engine
            .cmd_connect_bus(
                MOCK0_DEVICE_ID.to_string(),
                ChannelConfigDto {
                    bus_id: 0,
                    listen_only: true,
                    ..ChannelConfigDto::default()
                },
            )
            .expect("connect listen-only bus 0");

        // Start replay on BusOverride = 1 (isolated from mock0 on Bus 0) with transmit_to_hardware = true
        let start_status = engine
            .cmd_start_trace_replay(StartTraceReplayArgsDto {
                source_name: "drive_test.trc".to_string(),
                file_name: Some("drive_test.trc".to_string()),
                speed_factor: 0.5, // 200ms trace takes 400ms wall time so we can pause/seek deterministically
                loop_playback: false,
                bus_override: Some(1),
                transmit_to_hardware: true,
                reset_telemetry_first: true,
                ..StartTraceReplayArgsDto::default()
            })
            .expect("start trace replay");
        assert_eq!(start_status.state, "playing");
        assert_eq!(start_status.total_frames, 5);
        assert_eq!(start_status.duration_us, 200_000);
        assert_eq!(start_status.bus_override, Some(1));
        assert!(start_status.transmit_to_hardware);

        // Frame #1 (`rel_us == 0`) was injected immediately onto Bus 1 preserving its recorded Tx flag and decoded!
        let snap1 = engine.flush_snapshot_now().expect("flush snapshot 1");
        assert_eq!(snap1.replay.state, "playing");
        let bus1_row = snap1
            .frames
            .iter()
            .find(|r| r.bus_id == 1 && r.arb_id == 0x101)
            .expect("replayed 0x101 row on bus 1");
        assert!(
            bus1_row.is_tx,
            "replayed frame #1 must preserve its recorded Tx direction flag"
        );
        let decoded_rpm = bus1_row
            .signals
            .iter()
            .find(|s| s.signal_id == rpm_sig_id)
            .expect("decoded MotorSpeedRpm")
            .physical_value;
        assert!((decoded_rpm - 2_000.0).abs() < 1e-6);

        // Pause playback -> state becomes "paused"
        let paused = engine
            .cmd_control_trace_replay(TraceReplayControlArgsDto {
                action: "pause".to_string(),
                ..TraceReplayControlArgsDto::default()
            })
            .expect("pause replay");
        assert_eq!(paused.state, "paused");

        // Seek to 150_000 us -> cursor jumps via partition_point to index 3 (4th frame, rel_us == 150_000)
        let sought = engine
            .cmd_control_trace_replay(TraceReplayControlArgsDto {
                action: "seek".to_string(),
                seek_us: Some(150_000),
                ..TraceReplayControlArgsDto::default()
            })
            .expect("seek replay");
        assert_eq!(sought.current_index, 3);
        assert_eq!(sought.elapsed_us, 150_000);

        // Panic Stop must immediately disarm `transmit_to_hardware`!
        let _ = engine.cmd_panic_stop_tx();
        let snap_after_panic = engine.flush_snapshot_now().expect("flush after panic");
        assert!(!snap_after_panic.replay.transmit_to_hardware);

        // Configure fast speed (20x) + Resume -> finishes remaining 50ms in ~2.5ms -> "completed"!
        let _ = engine
            .cmd_control_trace_replay(TraceReplayControlArgsDto {
                action: "configure".to_string(),
                speed_factor: Some(20.0),
                loop_playback: Some(false),
                ..TraceReplayControlArgsDto::default()
            })
            .expect("configure 20x");
        let resumed = engine
            .cmd_control_trace_replay(TraceReplayControlArgsDto {
                action: "resume".to_string(),
                ..TraceReplayControlArgsDto::default()
            })
            .expect("resume replay");
        assert_eq!(resumed.state, "playing");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let snap_done = loop {
            thread::sleep(Duration::from_millis(10));
            let snap = engine.flush_snapshot_now().expect("flush completed");
            if snap.replay.state == "completed" || std::time::Instant::now() >= deadline {
                break snap;
            }
        };
        assert_eq!(snap_done.replay.state, "completed");
        assert_eq!(snap_done.replay.current_index, 5);
        assert_eq!(snap_done.replay.elapsed_us, 200_000);
        let final_bus1_row = snap_done
            .frames
            .iter()
            .find(|r| r.bus_id == 1 && r.arb_id == 0x101)
            .expect("final 0x101 row on bus 1");
        assert!(
            !final_bus1_row.is_tx,
            "frame #5 was Rx so final row direction must be !is_tx"
        );

        // Stop -> returns cleanly to "idle"
        let stopped = engine
            .cmd_control_trace_replay(TraceReplayControlArgsDto {
                action: "stop".to_string(),
                ..TraceReplayControlArgsDto::default()
            })
            .expect("stop replay");
        assert_eq!(stopped.state, "idle");
        assert_eq!(stopped.total_frames, 0);

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn blf_save_load_and_export_ipc_roundtrip() {
        let tmp_root = std::env::temp_dir().join(format!(
            "nexuscan-blf-ipc-{}-{}",
            std::process::id(),
            now_monotonic_us()
        ));
        let projects_dir = tmp_root.join("projects");
        let traces_dir = tmp_root.join("traces");
        let _ = fs::remove_dir_all(&tmp_root);

        let engine = PipelineEngine::with_storage_dirs(
            DriverRegistry::with_builtin_drivers(),
            projects_dir,
            traces_dir,
        );

        let frames = vec![
            ChronologicalFrameDto {
                timestamp_us: 5_000_000,
                bus_id: 0,
                message_key: "STD:0x101".to_string(),
                arb_id: 0x101,
                is_extended: false,
                is_fd: false,
                is_brs: false,
                is_tx: false,
                is_error: false,
                error_summary: None,
                dlc: 8,
                raw_bytes: vec![0x80, 0x0C, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66],
            },
            ChronologicalFrameDto {
                timestamp_us: 5_012_500,
                bus_id: 1,
                message_key: "EXT:0x18FF50E5".to_string(),
                arb_id: 0x18FF_50E5,
                is_extended: true,
                is_fd: true,
                is_brs: true,
                is_tx: true,
                is_error: false,
                error_summary: None,
                dlc: 64,
                raw_bytes: (0u8..64).map(|i| i.wrapping_mul(5)).collect(),
            },
        ];

        let b64 = engine
            .cmd_export_trace_blf("dyno_capture.blf".to_string(), frames.clone())
            .expect("export BLF base64");
        assert!(!b64.is_empty());

        let saved_summary = engine
            .cmd_save_trace_file("dyno_capture.BLF".to_string(), None, Some(b64.clone()))
            .expect("save binary BLF via content_base64");
        assert_eq!(saved_summary.file_name, "dyno_capture.blf");
        assert_eq!(saved_summary.format, "blf");
        assert_eq!(saved_summary.frame_count, 2);
        assert_eq!(saved_summary.duration_us, 12_500);

        let listed = engine.cmd_list_traces().expect("list traces");
        assert_eq!(listed.files.len(), 1);
        assert_eq!(listed.files[0].format, "blf");

        let loaded = engine
            .cmd_load_trace_file("dyno_capture.blf".to_string())
            .expect("load saved BLF");
        assert_eq!(loaded.summary.format, "blf");
        assert_eq!(loaded.frames.len(), 2);
        assert_eq!(loaded.frames[0].arb_id, 0x101);
        assert!(!loaded.frames[0].is_brs);
        assert!(!loaded.frames[0].is_tx);
        assert_eq!(loaded.frames[1].arb_id, 0x18FF_50E5);
        assert!(loaded.frames[1].is_extended);
        assert!(loaded.frames[1].is_fd);
        assert!(
            loaded.frames[1].is_brs,
            "CAN-FD BRS flag (0x2000) must survive ChronologicalFrameDto -> BLF -> ChronologicalFrameDto roundtrip"
        );
        assert!(loaded.frames[1].is_tx);
        assert_eq!(loaded.frames[1].dlc, 64);
        assert_eq!(loaded.frames[1].raw_bytes, frames[1].raw_bytes);
        assert_eq!(
            loaded.frames[1].timestamp_us - loaded.frames[0].timestamp_us,
            12_500
        );

        let parsed_inline = engine
            .cmd_parse_trace_content("inline.blf".to_string(), None, Some(b64))
            .expect("stateless parse BLF via content_base64");
        assert_eq!(parsed_inline.frames.len(), 2);
        assert_eq!(parsed_inline.frames[1].dlc, 64);
        assert!(
            parsed_inline.frames[1].is_brs,
            "cmd_parse_trace_content must preserve CAN-FD BRS flag (0x2000)"
        );

        // Verify starting replay directly from disk `.blf` works without UTF-8 corruption
        let replay_status = engine
            .cmd_start_trace_replay(StartTraceReplayArgsDto {
                source_name: "dyno_capture.blf".to_string(),
                file_name: Some("dyno_capture.blf".to_string()),
                speed_factor: 50.0,
                reset_telemetry_first: true,
                ..StartTraceReplayArgsDto::default()
            })
            .expect("start replay from disk BLF");
        assert_eq!(replay_status.total_frames, 2);
        // Poll instead of a fixed sleep: Windows timer granularity (~15.6 ms) and slow CI runners
        // can leave a 2-frame replay still "playing" after 20 ms.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let snap = loop {
            thread::sleep(Duration::from_millis(10));
            let snap = engine.flush_snapshot_now().expect("flush BLF replay");
            if snap.replay.state == "completed" || std::time::Instant::now() >= deadline {
                break snap;
            }
        };
        assert_eq!(snap.replay.state, "completed");
        assert_eq!(snap.replay.dispatched_frames, 2);

        let _ = fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn restbus_id_filter_include_exclude_and_live_reconfigure() {
        // Verify case-insensitive canonical filter key compilation & deduplication
        let (compiled, normalized) = compile_filter_keys(&[
            "ext:0x18ff50e5".to_string(),
            "std:0x102".to_string(),
            "STD:0x102".to_string(),
            "0x101".to_string(),
        ])
        .expect("compile filter keys");
        assert_eq!(compiled.len(), 3);
        assert_eq!(
            normalized,
            vec![
                "STD:0x101".to_string(),
                "STD:0x102".to_string(),
                "EXT:0x18FF50E5".to_string()
            ]
        );

        let tmp_root = std::env::temp_dir().join(format!(
            "nexuscan-restbus-filter-{}-{}",
            std::process::id(),
            now_monotonic_us()
        ));
        let projects_dir = tmp_root.join("projects");
        let traces_dir = tmp_root.join("traces");
        let _ = fs::remove_dir_all(&tmp_root);

        let engine = PipelineEngine::with_storage_dirs(
            DriverRegistry::with_builtin_drivers(),
            projects_dir,
            traces_dir,
        );

        // Connect mock0 on Bus 0 with Listen-Only = false and arm active TX!
        // Note: mock0 natively generates 0x101, 0x201, 0x301, 0x18FF50E5, so 0x102 & 0x103 are purely from replay!
        engine
            .cmd_connect_bus(
                MOCK0_DEVICE_ID.to_string(),
                ChannelConfigDto {
                    bus_id: 0,
                    listen_only: false,
                    ..ChannelConfigDto::default()
                },
            )
            .expect("connect active bus 0");
        engine
            .cmd_arm_active_bus(0, true)
            .expect("arm active bus 0");

        // Build a trace containing 0x101 (Rx), 0x102 (Rx), 0x103 (Rx), 0x102 (Tx) on Bus 1 (isolated for clean StateTable assertions, then also test armed Bus 0 HW TX!)
        let trc_content = "\
;$FILEVERSION=2.1
;$COLUMNS=N,O,T,B,I,d,L,D
1   0.000 DT 1 0101 Rx 8 11 00 00 00 00 00 00 00
2   5.000 DT 1 0102 Rx 8 22 00 00 00 00 00 00 00
3  10.000 DT 1 0103 Rx 8 33 00 00 00 00 00 00 00
4 2000.000 DT 1 0102 Rx 8 44 00 00 00 00 00 00 00
5 2010.000 DT 1 0102 Tx 8 55 00 00 00 00 00 00 00
6 2020.000 DT 1 0103 Rx 8 66 00 00 00 00 00 00 00
";

        // Start replay on armed Bus 0 (`bus_override = Some(0)`) with `Exclude: ["std:0x102"]` and `transmit_to_hardware: true`!
        let status = engine
            .cmd_start_trace_replay(StartTraceReplayArgsDto {
                source_name: "restbus_test.trc".to_string(),
                content: Some(trc_content.to_string()),
                speed_factor: 1.0,
                loop_playback: false,
                bus_override: Some(0),
                transmit_to_hardware: true,
                reset_telemetry_first: true,
                filter_mode: "exclude".to_string(),
                filter_keys: vec!["std:0x102".to_string()],
                direction_filter: "all".to_string(),
                ..StartTraceReplayArgsDto::default()
            })
            .expect("start filtered restbus replay");
        assert_eq!(status.filter_mode, "exclude");
        assert_eq!(status.filter_keys, vec!["STD:0x102".to_string()]);
        assert_eq!(status.direction_filter, "all");
        assert!(status.transmit_to_hardware);

        // Wait until frames #1 (0ms, 0x101), #2 (5ms, 0x102 - excluded!), #3 (10ms, 0x103) are
        // processed while #4..#6 (2000ms+) remain pending. Polled rather than a fixed sleep: macOS
        // CI VMs oversleep short sleeps by 100ms+, which used to let #4 slip through early.
        let mid_deadline = std::time::Instant::now() + Duration::from_millis(1500);
        let snap_mid = loop {
            let snap = engine.flush_snapshot_now().expect("flush mid replay");
            // Counters move before the aggregator ingests the frame, so also wait for the rows.
            let has = |id: u32| snap.frames.iter().any(|r| r.bus_id == 0 && r.arb_id == id);
            let early_done = snap.replay.dispatched_frames >= 2
                && snap.replay.filtered_out_frames >= 1
                && snap.replay.hw_tx_frames >= 2
                && has(0x101)
                && has(0x103);
            if early_done || std::time::Instant::now() >= mid_deadline {
                break snap;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(snap_mid.replay.dispatched_frames, 2);
        assert_eq!(snap_mid.replay.filtered_out_frames, 1);
        assert!(
            snap_mid.replay.hw_tx_frames >= 2,
            "armed mock0 bus must transmit passed restbus frames to hardware (got {})",
            snap_mid.replay.hw_tx_frames
        );
        assert!(
            snap_mid
                .frames
                .iter()
                .any(|r| r.bus_id == 0 && r.arb_id == 0x101),
            "0x101 must be present in StateTable"
        );
        assert!(
            snap_mid
                .frames
                .iter()
                .any(|r| r.bus_id == 0 && r.arb_id == 0x103),
            "0x103 must be present in StateTable"
        );
        assert!(
            !snap_mid
                .frames
                .iter()
                .any(|r| r.bus_id == 0 && r.arb_id == 0x102),
            "excluded ECU under test ID 0x102 must NOT enter StateTable"
        );

        // Live reconfigure mid-playback: switch to `Include: ["STD:0x102"]` + `direction_filter: "rx"` + speed 10x!
        // Remaining frames are #4 (0x102 Rx -> PASS, payload 0x44), #5 (0x102 Tx -> FILTERED OUT by rx direction!), #6 (0x103 Rx -> FILTERED OUT by Include 0x102!)
        let reconfigured = engine
            .cmd_control_trace_replay(TraceReplayControlArgsDto {
                action: "configure".to_string(),
                speed_factor: Some(10.0),
                filter_mode: Some("include".to_string()),
                update_filter_keys: true,
                filter_keys: Some(vec!["STD:0x102".to_string()]),
                direction_filter: Some("rx".to_string()),
                ..TraceReplayControlArgsDto::default()
            })
            .expect("live reconfigure filter");
        assert_eq!(reconfigured.filter_mode, "include");
        assert_eq!(reconfigured.filter_keys, vec!["STD:0x102".to_string()]);
        assert_eq!(reconfigured.direction_filter, "rx");

        // Trigger Panic Stop -> must immediately disarm `transmit_to_hardware` while virtual playback finishes!
        let _ = engine.cmd_panic_stop_tx();
        assert!(
            !engine
                .flush_snapshot_now()
                .expect("flush panic")
                .replay
                .transmit_to_hardware
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let snap_end = loop {
            thread::sleep(Duration::from_millis(10));
            let snap = engine.flush_snapshot_now().expect("flush end replay");
            // "completed" can be published just before the aggregator has ingested the last
            // dispatched frame, so also wait for the 0x102 row.
            let has_102 = snap
                .frames
                .iter()
                .any(|r| r.bus_id == 0 && r.arb_id == 0x102);
            if (snap.replay.state == "completed" && has_102)
                || std::time::Instant::now() >= deadline
            {
                break snap;
            }
        };
        assert_eq!(snap_end.replay.state, "completed");
        assert_eq!(snap_end.replay.dispatched_frames, 3); // #1, #3, and #4
        assert_eq!(snap_end.replay.filtered_out_frames, 3); // #2, #5, and #6
        let row_102 = snap_end
            .frames
            .iter()
            .find(|r| r.bus_id == 0 && r.arb_id == 0x102)
            .expect("0x102 Rx frame #4 must appear after live Include reconfigure");
        assert!(!row_102.is_tx);
        assert_eq!(row_102.raw_bytes[0], 0x44);

        let _ = fs::remove_dir_all(&tmp_root);
    }
}

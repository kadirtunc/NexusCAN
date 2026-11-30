//! Text trace parsers: PCAN-View `.trc` (v1.1 & v2.x), Vector `.asc` (CAN & CANFD), Linux
//! `candump .log` and the NexusCAN desktop `.csv` export.
//!
//! Moved verbatim from `nexus-hal/src/pipeline/replay.rs`; only the error type and the
//! returned detected format are new.

use crate::{
    trace_format_from_filename, CompiledReplayEntry, TraceError, TraceFormat, CAN_ERR_BUSERROR,
    SYNTHETIC_TRACE_ORIGIN_US,
};
use nexus_core::{
    BusId, CanIdKey, RawCanFrame, EXT_CAN_ID_MASK, FLAG_ERROR, FLAG_ESI, FLAG_TX, MAX_CAN_FD_DLC,
    MAX_CLASSICAL_CAN_DLC, STD_CAN_ID_MASK,
};

// =============================================================================
// MULTI-FORMAT TRACE PARSER (.trc v1.1 & v2.1, Vector .asc, candump .log, .csv)
// =============================================================================

/// Content-sniffing text format detection (first 32 non-empty lines), falling back to the
/// file-name extension. Never returns [`TraceFormat::Blf`] / [`TraceFormat::Mf4`].
pub(crate) fn detect_format(file_name: &str, content: &str) -> TraceFormat {
    for raw_line in content.lines().take(32) {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("index,time_s,bus,protocol,id_hex") {
            return TraceFormat::Csv;
        }
        if lower.starts_with(";$fileversion=") || line.starts_with(";---+--") {
            return TraceFormat::Trc;
        }
        if lower.starts_with("date ")
            || lower.starts_with("base hex")
            || lower.starts_with("base dec")
            || lower.starts_with("begin triggerblock")
        {
            return TraceFormat::Asc;
        }
        if line.starts_with('(') && (line.contains('#') || line.contains(" [")) {
            return TraceFormat::Log;
        }
    }

    match trace_format_from_filename(file_name) {
        "asc" => TraceFormat::Asc,
        "log" => TraceFormat::Log,
        "csv" => TraceFormat::Csv,
        _ => TraceFormat::Trc,
    }
}

/// Parses `.trc` (v1.1 & v2.1), Vector `.asc` (CAN & CANFD), Linux `candump .log`, or NexusCAN `.csv`
/// into origin-normalized (`rel_us` starting at `0`) [`CompiledReplayEntry`] records.
pub fn parse_trace_text(
    file_name: &str,
    content: &str,
) -> Result<Vec<CompiledReplayEntry>, TraceError> {
    parse_trace_text_detected(file_name, content).map(|(_, entries)| entries)
}

/// [`parse_trace_text`] that also returns the text format whose line parser was used
/// (`Trc` / `Asc` / `Log` / `Csv`; content-sniffed, extension as fallback).
pub fn parse_trace_text_detected(
    file_name: &str,
    content: &str,
) -> Result<(TraceFormat, Vec<CompiledReplayEntry>), TraceError> {
    let trimmed_content = content.trim_start_matches('\u{feff}');
    let fmt = detect_format(file_name, trimmed_content);
    if trimmed_content.trim().is_empty() {
        return Ok((fmt, Vec::new()));
    }

    let mut raw_entries: Vec<(i128, RawCanFrame)> = Vec::new();

    match fmt {
        TraceFormat::Asc => parse_vector_asc_lines(trimmed_content, &mut raw_entries),
        TraceFormat::Log => parse_candump_log_lines(trimmed_content, &mut raw_entries),
        TraceFormat::Csv => parse_nexus_csv_lines(trimmed_content, &mut raw_entries),
        // `detect_format` only yields text formats; `Trc` is its default.
        TraceFormat::Trc | TraceFormat::Blf | TraceFormat::Mf4 => {
            parse_pcan_trc_lines(trimmed_content, &mut raw_entries)
        }
    }

    if raw_entries.is_empty() {
        return Ok((fmt, Vec::new()));
    }

    raw_entries.sort_by_key(|(ts, _)| *ts);
    let origin_us = raw_entries[0].0;

    let mut compiled = Vec::with_capacity(raw_entries.len());
    for (ts, mut frame) in raw_entries {
        // Finite-but-huge text timestamps saturate `f64 as i128` to i128::MIN/MAX (WP-6 fuzz).
        let delta = ts.saturating_sub(origin_us).max(0);
        let rel_us = u64::try_from(delta).unwrap_or(u64::MAX);
        frame.timestamp_us = SYNTHETIC_TRACE_ORIGIN_US.saturating_add(rel_us);
        compiled.push(CompiledReplayEntry { rel_us, frame });
    }

    Ok((fmt, compiled))
}

#[inline]
fn parse_id_token_radix(id_tok: &str, radix: u32) -> Option<CanIdKey> {
    let t = id_tok.trim();
    if t.is_empty() {
        return None;
    }
    let has_ext_suffix = t.ends_with('x') || t.ends_with('X');
    let no_suffix = if has_ext_suffix { &t[..t.len() - 1] } else { t };
    let clean = no_suffix
        .strip_prefix("0x")
        .or_else(|| no_suffix.strip_prefix("0X"))
        .unwrap_or(no_suffix);
    if clean.is_empty() {
        return None;
    }

    let effective_radix = if no_suffix.starts_with("0x") || no_suffix.starts_with("0X") {
        16
    } else {
        radix
    };
    let arb_id = u32::from_str_radix(clean, effective_radix).ok()?;
    let is_extended =
        has_ext_suffix || (effective_radix == 16 && clean.len() > 4) || arb_id > STD_CAN_ID_MASK;
    Some(CanIdKey::new_masked(arb_id, is_extended))
}

#[inline]
fn parse_byte_token_radix(tok: &str, radix: u32) -> Option<u8> {
    let clean = tok
        .trim()
        .strip_prefix("0x")
        .or_else(|| tok.trim().strip_prefix("0X"))
        .unwrap_or_else(|| tok.trim());
    if clean.is_empty() || (radix == 16 && clean.len() > 2) {
        return None;
    }
    u8::from_str_radix(clean, radix).ok()
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn build_frame_from_parts(
    bus_id: BusId,
    can_id: CanIdKey,
    is_fd: bool,
    is_brs: bool,
    is_esi: bool,
    is_tx: bool,
    is_rtr: bool,
    rtr_dlc: u8,
    payload: &[u8],
) -> Option<RawCanFrame> {
    let mut frame = if is_rtr {
        RawCanFrame::new_rtr(bus_id, can_id, rtr_dlc.min(8), 0).ok()?
    } else if is_fd || payload.len() > MAX_CLASSICAL_CAN_DLC {
        RawCanFrame::new_fd(bus_id, can_id, payload, is_brs, 0).ok()?
    } else {
        RawCanFrame::new_classical(bus_id, can_id, payload, 0).ok()?
    };

    if is_esi {
        frame.flags |= FLAG_ESI;
    }
    if is_tx {
        frame.flags |= FLAG_TX;
    }
    Some(frame)
}

#[inline]
fn build_error_frame(bus_id: BusId, err_mask: u32, is_tx: bool, payload: &[u8]) -> RawCanFrame {
    let mut frame = RawCanFrame::zeroed();
    frame.bus_id = bus_id;
    frame.arb_id = err_mask & EXT_CAN_ID_MASK;
    let len = payload.len().min(MAX_CLASSICAL_CAN_DLC);
    frame.dlc = (len as u8).max(if payload.is_empty() { 0 } else { len as u8 });
    frame.data[..len].copy_from_slice(&payload[..len]);
    frame.flags = FLAG_ERROR | if is_tx { FLAG_TX } else { 0 };
    frame
}

#[inline]
fn parse_err_mask_token(tok: &str, radix: u32) -> Option<u32> {
    let t = tok
        .trim()
        .strip_prefix("ERR:")
        .or_else(|| tok.trim().strip_prefix("err:"))
        .unwrap_or_else(|| tok.trim());
    let no_suffix = t.strip_suffix(['x', 'X']).unwrap_or(t);
    let clean = no_suffix
        .strip_prefix("0x")
        .or_else(|| no_suffix.strip_prefix("0X"))
        .unwrap_or(no_suffix);
    if clean.is_empty() {
        return None;
    }
    let effective_radix = if no_suffix.starts_with("0x") || no_suffix.starts_with("0X") {
        16
    } else {
        radix
    };
    u32::from_str_radix(clean, effective_radix)
        .ok()
        .map(|v| v & EXT_CAN_ID_MASK)
}

#[inline]
fn is_trc_error_token(tok: &str) -> bool {
    tok.eq_ignore_ascii_case("Error")
        || tok.eq_ignore_ascii_case("Err")
        || tok.eq_ignore_ascii_case("ER")
}

/// Column presence for PCAN-Trace v2.x data lines (PEAK "CAN TRC File Format", v2.0 / v2.1).
///
/// The column order is fixed by the spec (`[N],O,T,[B],I,d,[R],l/L,D`); only optional columns
/// can be absent. With a `$COLUMNS` header the layout is strict; without one the per-version
/// default applies and ambiguous optional columns are inferred per line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrcColumn {
    Present,
    Absent,
    /// No `$COLUMNS` header: decided per line from the token shape.
    Infer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrcV2Layout {
    /// `N` message number.
    number: TrcColumn,
    /// `B` bus (`1..=16`, or `-` for events).
    bus: TrcColumn,
    /// Declared columns between `d` and the length column (`R` in v2.1; `R,V,S,A,r,s` in v3.0).
    /// Without a header: `Infer` = skip a single `-` placeholder.
    after_dir: usize,
    after_dir_infer: bool,
    /// `l` (data length) or `L` (DLC) column present.
    length: bool,
    /// The length column is `L` (DLC code) rather than `l` (byte count).
    length_is_dlc: bool,
}

impl TrcV2Layout {
    /// Defaults when the file has no `$COLUMNS` header.
    fn default_for_minor(minor: Option<u32>) -> Self {
        match minor {
            // v2.0: `N,O,T,I,d,l,D` — there is no Bus column in v2.0.
            Some(0) => Self {
                number: TrcColumn::Infer,
                bus: TrcColumn::Absent,
                after_dir: 0,
                after_dir_infer: true,
                length: true,
                length_is_dlc: false,
            },
            // v2.1 (`N,O,T,B,I,d,R,L,D`) and unknown 2.x: infer optional columns per line.
            _ => Self {
                number: TrcColumn::Infer,
                bus: TrcColumn::Infer,
                after_dir: 0,
                after_dir_infer: true,
                length: true,
                length_is_dlc: true,
            },
        }
    }

    /// Parses the value of `;$COLUMNS=` (case-sensitive identifiers, comma separated).
    fn from_columns(spec: &str) -> Option<Self> {
        let cols: Vec<&str> = spec
            .split(',')
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .collect();
        let pos = |id: &str| cols.iter().position(|c| *c == id);
        let dir_pos = pos("d")?;
        let len_pos = pos("l").or_else(|| pos("L"));
        if pos("O").is_none() || pos("T").is_none() || pos("I").is_none() || pos("D").is_none() {
            return None;
        }
        let after_dir = match len_pos {
            Some(lp) if lp > dir_pos => lp - dir_pos - 1,
            Some(_) => return None,
            // No length column: everything between `d` and `D`.
            None => pos("D")?.checked_sub(dir_pos + 1)?,
        };
        let flag = |present: bool| {
            if present {
                TrcColumn::Present
            } else {
                TrcColumn::Absent
            }
        };
        Some(Self {
            number: flag(pos("N").is_some()),
            bus: flag(pos("B").is_some()),
            after_dir,
            after_dir_infer: false,
            length: len_pos.is_some(),
            length_is_dlc: pos("L").is_some(),
        })
    }
}

#[inline]
fn is_trc_direction_token(tok: &str) -> bool {
    tok.eq_ignore_ascii_case("Rx")
        || tok.eq_ignore_ascii_case("Tx")
        || tok.eq_ignore_ascii_case("Er")
}

/// `true` when a v1.x line has a Type column (v1.1: `<type> <id>`, v1.2/v1.3: `<bus> <type> <id>`).
#[inline]
fn is_trc_v1x_type_layout(tok2: &str, tok3: Option<&str>) -> bool {
    let is_type = |t: &str| {
        t.eq_ignore_ascii_case("Rx")
            || t.eq_ignore_ascii_case("Tx")
            || t.eq_ignore_ascii_case("Warng")
            || is_trc_error_token(t)
    };
    is_type(tok2) || (tok2.parse::<u16>().is_ok() && tok3.is_some_and(is_type))
}

/// PCAN-Trace v1.0 line body after `<idx>) <time_ms>`: `<id_hex> <dlc> [ERROR] <XX ...>`.
/// `FFFFFFFF` IDs are Error Warnings (skipped, like v1.1+ `Warng` lines).
fn parse_trc_v10_line<'a>(
    ts_us: i128,
    id_tok: &str,
    mut iter: impl Iterator<Item = &'a str>,
    payload_buf: &mut [u8; MAX_CAN_FD_DLC],
    out: &mut Vec<(i128, RawCanFrame)>,
) {
    if id_tok.eq_ignore_ascii_case("FFFFFFFF") {
        return;
    }
    let Some(dlc_tok) = iter.next() else {
        return;
    };
    let Ok(dlc_val) = dlc_tok.parse::<u8>() else {
        return;
    };
    let mut iter = iter.peekable();
    if iter.peek().is_some_and(|t| t.eq_ignore_ascii_case("ERROR")) {
        let _ = iter.next();
        let err_mask = parse_err_mask_token(id_tok, 16).unwrap_or(CAN_ERR_BUSERROR);
        let mut count = 0usize;
        for b_tok in iter {
            if count >= MAX_CLASSICAL_CAN_DLC {
                break;
            }
            if let Some(b) = parse_byte_token_radix(b_tok, 16) {
                payload_buf[count] = b;
                count += 1;
            }
        }
        out.push((
            ts_us,
            build_error_frame(0, err_mask, false, &payload_buf[..count]),
        ));
        return;
    }
    let Some(can_id) = parse_id_token_radix(id_tok, 16) else {
        return;
    };
    let mut count = 0usize;
    let mut is_rtr = false;
    for b_tok in iter {
        if b_tok.eq_ignore_ascii_case("RTR") || b_tok.eq_ignore_ascii_case("R") {
            is_rtr = true;
            break;
        }
        if count >= MAX_CLASSICAL_CAN_DLC {
            break;
        }
        let Some(byte) = parse_byte_token_radix(b_tok, 16) else {
            break;
        };
        payload_buf[count] = byte;
        count += 1;
    }
    if let Some(frame) = build_frame_from_parts(
        0,
        can_id,
        false,
        false,
        false,
        false,
        is_rtr,
        dlc_val,
        &payload_buf[..count],
    ) {
        out.push((ts_us, frame));
    }
}

fn parse_pcan_trc_lines(content: &str, out: &mut Vec<(i128, RawCanFrame)>) {
    let mut is_v1 = false;
    let mut saw_fileversion = false;
    let mut v2_minor: Option<u32> = None;
    let mut v2_columns: Option<TrcV2Layout> = None;
    let mut payload_buf = [0u8; MAX_CAN_FD_DLC];
    let mut toks: Vec<&str> = Vec::with_capacity(80);

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with(';') {
            let upper = line.to_ascii_uppercase();
            if upper.starts_with(";$FILEVERSION=1.") {
                is_v1 = true;
                saw_fileversion = true;
            } else if let Some(ver) = upper.strip_prefix(";$FILEVERSION=") {
                is_v1 = false;
                saw_fileversion = true;
                v2_minor = ver
                    .trim()
                    .strip_prefix("2.")
                    .and_then(|m| m.trim().parse::<u32>().ok());
            } else if upper.starts_with(";$COLUMNS=") {
                // Column identifiers are case-sensitive (`l` != `L`): read the original text.
                v2_columns = TrcV2Layout::from_columns(&line[";$COLUMNS=".len()..]);
            }
            continue;
        }

        let mut iter = line.split_whitespace().peekable();
        let Some(tok0) = iter.next() else {
            continue;
        };

        if is_v1 || tok0.ends_with(')') {
            // PCAN-Trace v1.0 / v1.1 / v1.2 / v1.3:
            // v1.0: `<idx>) <time_ms> <id_hex> <dlc> <XX ...>`
            // v1.1: `<idx>) <time_ms> <Rx|Tx|Error> <id_hex> <dlc> <XX ...>`
            // v1.3: `<idx>) <time_ms> <bus_1based> <Rx|Tx|Error> <id_hex> [-] <dlc> <XX ...>`
            let Some(time_tok) = iter.next() else {
                continue;
            };
            let Ok(time_ms) = time_tok.parse::<f64>() else {
                continue;
            };
            if !time_ms.is_finite() {
                continue;
            }
            let ts_us = (time_ms * 1_000.0).round() as i128;

            let Some(tok2) = iter.next() else {
                continue;
            };
            // PCAN-Trace v1.0 has no `$FILEVERSION` and no Type column:
            // `<idx>) <time_ms> <id_hex> <dlc> [ERROR] <XX ...>`.
            if !saw_fileversion && !is_trc_v1x_type_layout(tok2, iter.peek().copied()) {
                parse_trc_v10_line(ts_us, tok2, iter, &mut payload_buf, out);
                continue;
            }
            let (bus_id, dir_tok, id_tok) = if tok2.eq_ignore_ascii_case("Rx")
                || tok2.eq_ignore_ascii_case("Tx")
                || is_trc_error_token(tok2)
            {
                let id_t = iter.next().unwrap_or("0080");
                (0u8, tok2, id_t)
            } else if let Ok(bus_1based) = tok2.parse::<u16>() {
                let Some(dir_t) = iter.next() else {
                    continue;
                };
                if !dir_t.eq_ignore_ascii_case("Rx")
                    && !dir_t.eq_ignore_ascii_case("Tx")
                    && !is_trc_error_token(dir_t)
                {
                    continue;
                }
                let id_t = iter.next().unwrap_or("0080");
                ((bus_1based.saturating_sub(1)).min(255) as u8, dir_t, id_t)
            } else {
                continue;
            };

            if is_trc_error_token(dir_tok) || is_trc_error_token(id_tok) {
                let err_mask = parse_err_mask_token(id_tok, 16).unwrap_or(CAN_ERR_BUSERROR);
                let mut count = 0usize;
                if let Some(mut next_tok) = iter.next() {
                    if next_tok == "-" {
                        next_tok = iter.next().unwrap_or("");
                    }
                    // Optional DLC token followed by hex bytes, or directly hex bytes
                    if next_tok.parse::<u8>().is_err() {
                        if let Some(b) = parse_byte_token_radix(next_tok, 16) {
                            payload_buf[count] = b;
                            count += 1;
                        }
                    }
                    for b_tok in iter {
                        if count >= MAX_CLASSICAL_CAN_DLC {
                            break;
                        }
                        if let Some(b) = parse_byte_token_radix(b_tok, 16) {
                            payload_buf[count] = b;
                            count += 1;
                        }
                    }
                }
                out.push((
                    ts_us,
                    build_error_frame(bus_id, err_mask, false, &payload_buf[..count]),
                ));
                continue;
            }

            let Some(can_id) = parse_id_token_radix(id_tok, 16) else {
                continue;
            };
            let is_tx = dir_tok.eq_ignore_ascii_case("Tx");

            let Some(mut dlc_or_dash) = iter.next() else {
                continue;
            };
            if dlc_or_dash == "-" {
                let Some(next_tok) = iter.next() else {
                    continue;
                };
                dlc_or_dash = next_tok;
            }

            let dlc_val = dlc_or_dash.parse::<u8>().unwrap_or(0);
            let mut count = 0usize;
            let mut is_rtr = false;
            for b_tok in iter {
                if b_tok.eq_ignore_ascii_case("RTR") || b_tok.eq_ignore_ascii_case("R") {
                    is_rtr = true;
                    break;
                }
                if count >= MAX_CAN_FD_DLC {
                    break;
                }
                let Some(byte) = parse_byte_token_radix(b_tok, 16) else {
                    break;
                };
                payload_buf[count] = byte;
                count += 1;
            }

            if let Some(frame) = build_frame_from_parts(
                bus_id,
                can_id,
                count > MAX_CLASSICAL_CAN_DLC,
                false,
                false,
                is_tx,
                is_rtr,
                dlc_val,
                &payload_buf[..count],
            ) {
                out.push((ts_us, frame));
            }
        } else {
            // PCAN-Trace v2.x, columns per `$COLUMNS` (or the per-version default layout).
            toks.clear();
            toks.push(tok0);
            toks.extend(iter);
            let layout = v2_columns.unwrap_or_else(|| TrcV2Layout::default_for_minor(v2_minor));
            parse_trc_v2_line(&toks, &layout, &mut payload_buf, out);
        }
    }
}

/// One PCAN-Trace v2.x line: `[N] O T [B] I d [R…] l/L D` (PEAK CAN TRC File Format v2.0/v2.1).
///
/// v2.0 `ER`/`ST`/`EC` lines leave `I` and `l` empty (`<N> <O> ER Rx 04 00 02 00 00`); v2.1
/// writes `-` for `I`/`R` and fills the length (`ER 1 - Rx - 5 04 00 02 00 00`). `ST`, `EC`
/// and `EV` lines carry no CAN frame and are skipped.
fn parse_trc_v2_line(
    toks: &[&str],
    layout: &TrcV2Layout,
    payload_buf: &mut [u8; MAX_CAN_FD_DLC],
    out: &mut Vec<(i128, RawCanFrame)>,
) {
    let tok = |i: usize| toks.get(i).copied();
    let mut i = 0usize;

    let has_number = match layout.number {
        TrcColumn::Present => true,
        TrcColumn::Absent => false,
        // `N` is an integer and `O` is followed by the message type; `O` alone has decimals.
        TrcColumn::Infer => {
            toks.first().is_some_and(|t| t.parse::<u64>().is_ok())
                && tok(1).is_some_and(|t| t.parse::<f64>().is_ok())
        }
    };
    if has_number {
        if tok(0).and_then(|t| t.parse::<u64>().ok()).is_none() {
            return;
        }
        i += 1;
    }

    let Some(time_ms) = tok(i).and_then(|t| t.parse::<f64>().ok()) else {
        return;
    };
    if !time_ms.is_finite() {
        return;
    }
    let ts_us = (time_ms * 1_000.0).round() as i128;
    i += 1;

    let Some(type_tok) = tok(i) else {
        return;
    };
    i += 1;
    let type_upper = type_tok.to_ascii_uppercase();
    let is_error = matches!(type_upper.as_str(), "ER" | "ERR" | "ERROR");
    let (is_fd, is_brs, is_esi, mut is_rtr) = match type_upper.as_str() {
        _ if is_error => (false, false, false, false),
        "DT" => (false, false, false, false),
        "RR" => (false, false, false, true),
        "FD" => (true, false, false, false),
        "FB" => (true, true, false, false),
        "FE" => (true, false, true, false),
        "BI" => (true, true, true, false),
        // ST (hardware status), EC (error counter), EV (event) and unknown types.
        _ => return,
    };

    let has_bus = match layout.bus {
        TrcColumn::Present => true,
        TrcColumn::Absent => false,
        // `B` is `1..=16` or `-`; `I` is 4 / 8 hex digits (or `-` / empty on error lines).
        TrcColumn::Infer => tok(i).is_some_and(|t| {
            t.len() <= 2
                && t.bytes().all(|b| b.is_ascii_digit())
                && tok(i + 1).is_some_and(|n| !is_trc_direction_token(n) || is_error)
        }),
    };
    let bus_id = if has_bus {
        let Some(bus_tok) = tok(i) else {
            return;
        };
        i += 1;
        if bus_tok == "-" {
            0
        } else if let Ok(bus_1based) = bus_tok.parse::<u16>() {
            (bus_1based.saturating_sub(1)).min(255) as u8
        } else if is_error {
            0
        } else {
            return;
        }
    } else {
        0
    };

    if is_error {
        // v2.0 leaves `I` and the length empty: the direction follows directly.
        let id_tok = match tok(i) {
            Some(t) if !is_trc_direction_token(t) => {
                i += 1;
                Some(t)
            }
            _ => None,
        };
        let err_mask = id_tok
            .and_then(|t| parse_err_mask_token(t, 16))
            .unwrap_or(CAN_ERR_BUSERROR);
        let mut is_tx = false;
        if let Some(d) = tok(i) {
            if is_trc_direction_token(d) {
                is_tx = d.eq_ignore_ascii_case("Tx");
                i += 1;
            }
        }
        if id_tok.is_some() {
            i = skip_after_direction(toks, i, layout, LengthKind::Classical);
            if layout.length && tok(i).is_some_and(|t| t.parse::<u8>().is_ok()) {
                i += 1;
            }
        }
        let mut count = 0usize;
        for b_tok in toks.iter().skip(i) {
            if count >= MAX_CLASSICAL_CAN_DLC {
                break;
            }
            if let Some(byte) = parse_byte_token_radix(b_tok, 16) {
                payload_buf[count] = byte;
                count += 1;
            }
        }
        out.push((
            ts_us,
            build_error_frame(bus_id, err_mask, is_tx, &payload_buf[..count]),
        ));
        return;
    }

    let Some(can_id) = tok(i).and_then(|t| parse_id_token_radix(t, 16)) else {
        return;
    };
    i += 1;

    let Some(dir_tok) = tok(i) else {
        return;
    };
    if !dir_tok.eq_ignore_ascii_case("Rx") && !dir_tok.eq_ignore_ascii_case("Tx") {
        return;
    }
    let is_tx = dir_tok.eq_ignore_ascii_case("Tx");
    i += 1;

    let kind = if is_rtr {
        LengthKind::Remote
    } else if is_fd {
        LengthKind::Fd
    } else {
        LengthKind::Classical
    };
    i = skip_after_direction(toks, i, layout, kind);

    let dlc_val = if layout.length {
        let Some(len_tok) = tok(i) else {
            return;
        };
        i += 1;
        len_tok.parse::<u8>().unwrap_or(0)
    } else {
        0
    };

    let mut count = 0usize;
    for b_tok in toks.iter().skip(i) {
        if b_tok.eq_ignore_ascii_case("RTR") {
            is_rtr = true;
            break;
        }
        if count >= MAX_CAN_FD_DLC {
            break;
        }
        let Some(byte) = parse_byte_token_radix(b_tok, 16) else {
            break;
        };
        payload_buf[count] = byte;
        count += 1;
    }

    if let Some(frame) = build_frame_from_parts(
        bus_id,
        can_id,
        is_fd,
        is_brs,
        is_esi,
        is_tx,
        is_rtr,
        dlc_val,
        &payload_buf[..count],
    ) {
        out.push((ts_us, frame));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LengthKind {
    Classical,
    Fd,
    Remote,
}

/// `true` when `len_tok` (length / DLC column) is consistent with `data_tokens` data bytes.
fn trc_length_matches(len_tok: &str, data_tokens: usize, kind: LengthKind, is_dlc: bool) -> bool {
    let Ok(v) = len_tok.parse::<usize>() else {
        return false;
    };
    match kind {
        LengthKind::Remote => data_tokens == 0,
        LengthKind::Classical => v == data_tokens || (is_dlc && v.min(8) == data_tokens),
        LengthKind::Fd => {
            v == data_tokens
                || (is_dlc
                    && v <= 15
                    && usize::from(nexus_core::dlc_code_to_len(v as u8, true)) == data_tokens)
        }
    }
}

/// Skips the columns between `d` and the length column (`R` reserved in v2.1).
///
/// Without a `$COLUMNS` header a lone `-` placeholder is skipped (a length is never `-`). With a
/// declared `R` whose token is not `-` (PEAK writes `-` for CAN), the columns are treated as
/// omitted when that token reads as a length consistent with the remaining data bytes (files that
/// declare `R` but never write it); otherwise (e.g. a J1939 destination address) they are skipped.
#[inline]
fn skip_after_direction(toks: &[&str], i: usize, layout: &TrcV2Layout, kind: LengthKind) -> usize {
    if layout.after_dir_infer {
        return if toks.get(i).is_some_and(|t| *t == "-") {
            i + 1
        } else {
            i
        };
    }
    let n = layout.after_dir;
    if n == 0 || !layout.length || toks.get(i).is_some_and(|t| *t == "-") {
        return i + n;
    }
    let data_after = |len_idx: usize| toks.len().saturating_sub(len_idx + 1);
    let omitted_ok = toks
        .get(i)
        .is_some_and(|t| trc_length_matches(t, data_after(i), kind, layout.length_is_dlc));
    // A real J1939 destination address practically never also reads as a matching length
    // (2 hex digits before a long payload), so "omitted" wins whenever it is consistent.
    if omitted_ok {
        i
    } else {
        i + n
    }
}

fn parse_vector_asc_lines(content: &str, out: &mut Vec<(i128, RawCanFrame)>) {
    let mut radix = 16u32;
    let mut payload_buf = [0u8; MAX_CAN_FD_DLC];

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with("//") || line.starts_with(';') {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("base ") {
            if lower.contains("dec") {
                radix = 10;
            } else if lower.contains("hex") {
                radix = 16;
            }
            continue;
        }
        if lower.starts_with("date ")
            || lower.starts_with("internal events")
            || lower.starts_with("no internal events")
            || lower.starts_with("begin triggerblock")
            || lower.starts_with("end triggerblock")
            || lower.starts_with("version ")
        {
            continue;
        }

        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 3 {
            continue;
        }

        let Ok(time_sec) = tokens[0].parse::<f64>() else {
            continue;
        };
        if !time_sec.is_finite() {
            continue;
        }
        let ts_us = (time_sec * 1_000_000.0).round() as i128;

        // Vector `.asc` CAN / CAN-FD ErrorFrame:
        // - `<time_sec> <ch> ErrorFrame [<id_hex> [<dlc>] <bytes...>]`
        // - `<time_sec> ErrorFrame ...`
        // - `<time_sec> CANFD <ch> ErrorFrame ...`
        if tokens[1].eq_ignore_ascii_case("ErrorFrame")
            || tokens
                .get(2)
                .is_some_and(|t| t.eq_ignore_ascii_case("ErrorFrame"))
            || (tokens[1].eq_ignore_ascii_case("CANFD")
                && tokens
                    .get(3)
                    .is_some_and(|t| t.eq_ignore_ascii_case("ErrorFrame")))
        {
            let (bus_id, tail_start) = if tokens[1].eq_ignore_ascii_case("ErrorFrame") {
                (0u8, 2usize)
            } else if tokens[1].eq_ignore_ascii_case("CANFD") {
                let ch = tokens[2].parse::<u16>().unwrap_or(1);
                ((ch.saturating_sub(1)).min(255) as u8, 4usize)
            } else {
                let ch = tokens[1].parse::<u16>().unwrap_or(1);
                ((ch.saturating_sub(1)).min(255) as u8, 3usize)
            };

            let mut err_mask = CAN_ERR_BUSERROR;
            let mut count = 0usize;
            if let Some(&first_tail) = tokens.get(tail_start) {
                if let Some(parsed_mask) = parse_err_mask_token(first_tail, 16) {
                    err_mask = parsed_mask;
                    let bytes_start = if tokens
                        .get(tail_start + 1)
                        .and_then(|t| t.parse::<u8>().ok())
                        .is_some()
                        && tokens.len() > tail_start + 2
                    {
                        tail_start + 2
                    } else {
                        tail_start + 1
                    };
                    for &b_tok in &tokens[bytes_start..] {
                        if count >= MAX_CLASSICAL_CAN_DLC {
                            break;
                        }
                        if let Some(b) = parse_byte_token_radix(b_tok, 16) {
                            payload_buf[count] = b;
                            count += 1;
                        } else {
                            break;
                        }
                    }
                }
            }

            out.push((
                ts_us,
                build_error_frame(bus_id, err_mask, false, &payload_buf[..count]),
            ));
            continue;
        }

        if tokens.len() < 5 {
            continue;
        }

        if tokens[1].eq_ignore_ascii_case("CANFD") {
            // `<time_sec> CANFD <ch> <Rx|Tx> <id_hex[x]> [sym_name] <brs> <esi> <dlc> <data_len> <bytes...>`
            if tokens.len() < 9 {
                continue;
            }
            let Ok(ch_1based) = tokens[2].parse::<u16>() else {
                continue;
            };
            let bus_id = (ch_1based.saturating_sub(1)).min(255) as u8;

            let dir_tok = tokens[3];
            if !dir_tok.eq_ignore_ascii_case("Rx") && !dir_tok.eq_ignore_ascii_case("Tx") {
                continue;
            }
            let is_tx = dir_tok.eq_ignore_ascii_case("Tx");

            let Some(can_id) = parse_id_token_radix(tokens[4], radix) else {
                continue;
            };

            let brs_idx = if matches!(tokens[5], "0" | "1") && matches!(tokens[6], "0" | "1") {
                5usize
            } else if tokens.len() >= 10
                && matches!(tokens[6], "0" | "1")
                && matches!(tokens[7], "0" | "1")
            {
                6usize
            } else {
                continue;
            };

            if tokens.len() <= brs_idx + 3 {
                continue;
            }
            let is_brs = tokens[brs_idx] == "1";
            let is_esi = tokens[brs_idx + 1] == "1";
            let Ok(data_len) = tokens[brs_idx + 3].parse::<usize>() else {
                continue;
            };
            let target_len = data_len.min(MAX_CAN_FD_DLC);

            let mut count = 0usize;
            for &b_tok in &tokens[(brs_idx + 4)..] {
                if count >= target_len {
                    break;
                }
                let Some(byte) = parse_byte_token_radix(b_tok, radix) else {
                    break;
                };
                payload_buf[count] = byte;
                count += 1;
            }

            if let Some(frame) = build_frame_from_parts(
                bus_id,
                can_id,
                true,
                is_brs,
                is_esi,
                is_tx,
                false,
                0,
                &payload_buf[..count],
            ) {
                out.push((ts_us, frame));
            }
        } else if let Ok(ch_1based) = tokens[1].parse::<u16>() {
            // Classical CAN: `<time_sec> <ch> <id_hex[x]> <Rx|Tx> <d|r> [dlc] <bytes...>`
            let bus_id = (ch_1based.saturating_sub(1)).min(255) as u8;
            let Some(can_id) = parse_id_token_radix(tokens[2], radix) else {
                continue;
            };
            let dir_tok = tokens[3];
            if !dir_tok.eq_ignore_ascii_case("Rx") && !dir_tok.eq_ignore_ascii_case("Tx") {
                continue;
            }
            let is_tx = dir_tok.eq_ignore_ascii_case("Tx");

            let kind = tokens[4];
            if kind.eq_ignore_ascii_case("r") {
                let rtr_dlc = tokens
                    .get(5)
                    .and_then(|t| u8::from_str_radix(t, radix).ok().or_else(|| t.parse().ok()))
                    .unwrap_or(0);
                if let Some(frame) = build_frame_from_parts(
                    bus_id,
                    can_id,
                    false,
                    false,
                    false,
                    is_tx,
                    true,
                    rtr_dlc,
                    &[],
                ) {
                    out.push((ts_us, frame));
                }
            } else if kind.eq_ignore_ascii_case("d") {
                if tokens.len() < 6 {
                    continue;
                }
                let dlc_len = usize::from(
                    tokens[5]
                        .parse::<u8>()
                        .or_else(|_| u8::from_str_radix(tokens[5], radix))
                        .unwrap_or(0),
                )
                .min(MAX_CAN_FD_DLC);

                let mut count = 0usize;
                for &b_tok in &tokens[6..] {
                    if count >= dlc_len {
                        break;
                    }
                    let Some(byte) = parse_byte_token_radix(b_tok, radix) else {
                        break;
                    };
                    payload_buf[count] = byte;
                    count += 1;
                }

                if let Some(frame) = build_frame_from_parts(
                    bus_id,
                    can_id,
                    count > MAX_CLASSICAL_CAN_DLC,
                    false,
                    false,
                    is_tx,
                    false,
                    0,
                    &payload_buf[..count],
                ) {
                    out.push((ts_us, frame));
                }
            }
        }
    }
}

fn extract_iface_bus_id(iface: &str) -> BusId {
    // Byte-wise scan: the last byte of a multi-byte UTF-8 char is a non-ASCII-digit continuation
    // byte, so `idx + 1` is always a char boundary (char-wise `rfind` + 1 was not; WP-6 fuzz).
    let digits_start = iface
        .bytes()
        .rposition(|b| !b.is_ascii_digit())
        .map_or(0, |idx| idx + 1);
    let suffix = &iface[digits_start..];
    if suffix.is_empty() {
        0
    } else {
        suffix.parse::<u16>().unwrap_or(0).min(255) as u8
    }
}

fn decode_compact_hex_pairs(hex_str: &str, out_buf: &mut [u8; MAX_CAN_FD_DLC]) -> Option<usize> {
    let clean = hex_str.trim();
    if clean.is_empty() {
        return Some(0);
    }
    let bytes = clean.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let pair_count = (bytes.len() / 2).min(MAX_CAN_FD_DLC);
    for i in 0..pair_count {
        let pair = std::str::from_utf8(&bytes[i * 2..i * 2 + 2]).ok()?;
        out_buf[i] = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(pair_count)
}

fn parse_candump_log_lines(content: &str, out: &mut Vec<(i128, RawCanFrame)>) {
    let mut payload_buf = [0u8; MAX_CAN_FD_DLC];
    let mut synthetic_ts_us = 0i128;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }

        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.len() < 2 {
            continue;
        }

        let (ts_us, idx_iface) = if tokens[0].starts_with('(') && tokens[0].ends_with(')') {
            let inner = &tokens[0][1..tokens[0].len() - 1];
            let Ok(sec) = inner.parse::<f64>() else {
                continue;
            };
            if !sec.is_finite() {
                continue;
            }
            (((sec * 1_000_000.0).round() as i128), 1usize)
        } else if let Ok(sec) = tokens[0].parse::<f64>() {
            if !sec.is_finite() {
                continue;
            }
            (((sec * 1_000_000.0).round() as i128), 1usize)
        } else {
            let cur = synthetic_ts_us;
            synthetic_ts_us += 1_000;
            (cur, 0usize)
        };

        if tokens.len() <= idx_iface + 1 {
            continue;
        }

        let bus_id = extract_iface_bus_id(tokens[idx_iface]);
        let frame_tok = tokens[idx_iface + 1];

        if frame_tok.eq_ignore_ascii_case("ERRORFRAME") {
            let err_mask = tokens
                .get(idx_iface + 2)
                .and_then(|t| parse_err_mask_token(t, 16))
                .unwrap_or(CAN_ERR_BUSERROR);
            out.push((ts_us, build_error_frame(bus_id, err_mask, false, &[])));
            continue;
        }

        if let Some((id_part, fd_rhs)) = frame_tok.split_once("##") {
            // Compact CAN-FD: `<id>##<flags_nibble><hex_bytes>`
            let Some(can_id) = parse_id_token_radix(id_part, 16) else {
                continue;
            };
            let rhs = fd_rhs.trim();
            let (flags_nibble, hex_payload) = if rhs.is_empty() {
                (0u8, "")
            } else if rhs.len() % 2 == 1 {
                // `get(..1)` is `None` when `rhs` starts with a multi-byte char (WP-6 fuzz);
                // on success the first byte is ASCII, so `&rhs[1..]` below is a char boundary.
                let Some(nib) = rhs.get(..1).and_then(|s| u8::from_str_radix(s, 16).ok()) else {
                    continue;
                };
                (nib, &rhs[1..])
            } else {
                (0u8, rhs)
            };

            let Some(count) = decode_compact_hex_pairs(hex_payload, &mut payload_buf) else {
                continue;
            };
            let is_brs = (flags_nibble & 0x01) != 0;
            let is_esi = (flags_nibble & 0x02) != 0;

            if let Some(frame) = build_frame_from_parts(
                bus_id,
                can_id,
                true,
                is_brs,
                is_esi,
                false,
                false,
                0,
                &payload_buf[..count],
            ) {
                out.push((ts_us, frame));
            }
        } else if let Some((id_part, cc_rhs)) = frame_tok.split_once('#') {
            // Compact Classical CAN (`<id>#<hex_bytes | R[dlc]>`) OR SocketCAN Error Frame
            // (`2000000C#0020881900008800` where bit 29 = `CAN_ERR_FLAG` and bit 31 = 0).
            let id_clean = id_part
                .trim()
                .strip_prefix("0x")
                .or_else(|| id_part.trim().strip_prefix("0X"))
                .unwrap_or_else(|| id_part.trim());
            let raw_id_u32 = u32::from_str_radix(id_clean, 16).ok();
            let is_socketcan_err =
                raw_id_u32.is_some_and(|raw| (raw & 0x2000_0000) != 0 && (raw & 0x8000_0000) == 0);

            let rhs = cc_rhs.trim();
            if is_socketcan_err {
                let cleaned_rhs: String;
                let hex_ref = if rhs.contains('.') {
                    cleaned_rhs = rhs.replace('.', "");
                    cleaned_rhs.as_str()
                } else {
                    rhs
                };
                let count = decode_compact_hex_pairs(hex_ref, &mut payload_buf).unwrap_or(0);
                let err_mask = raw_id_u32.unwrap_or(0) & EXT_CAN_ID_MASK;
                out.push((
                    ts_us,
                    build_error_frame(bus_id, err_mask, false, &payload_buf[..count]),
                ));
                continue;
            }

            let Some(can_id) = parse_id_token_radix(id_part, 16) else {
                continue;
            };
            if let Some(rtr_rest) = rhs.strip_prefix('R').or_else(|| rhs.strip_prefix('r')) {
                let rtr_dlc = rtr_rest.parse::<u8>().unwrap_or(0);
                if let Some(frame) = build_frame_from_parts(
                    bus_id,
                    can_id,
                    false,
                    false,
                    false,
                    false,
                    true,
                    rtr_dlc,
                    &[],
                ) {
                    out.push((ts_us, frame));
                }
            } else {
                // Allow optional dot separators used by `candump -L` on some versions (`11.22.33`)
                let cleaned_rhs: String;
                let hex_ref = if rhs.contains('.') {
                    cleaned_rhs = rhs.replace('.', "");
                    cleaned_rhs.as_str()
                } else {
                    rhs
                };
                let Some(count) = decode_compact_hex_pairs(hex_ref, &mut payload_buf) else {
                    continue;
                };
                if let Some(frame) = build_frame_from_parts(
                    bus_id,
                    can_id,
                    count > MAX_CLASSICAL_CAN_DLC,
                    false,
                    false,
                    false,
                    false,
                    0,
                    &payload_buf[..count],
                ) {
                    out.push((ts_us, frame));
                }
            }
        } else {
            // Bracketed candump: `[ts] <iface> [RX|TX] <id> <[len]> <XX XX ...>`
            let (id_idx, is_tx) =
                if frame_tok.eq_ignore_ascii_case("RX") || frame_tok.eq_ignore_ascii_case("TX") {
                    (idx_iface + 2, frame_tok.eq_ignore_ascii_case("TX"))
                } else {
                    (idx_iface + 1, false)
                };

            if tokens.len() <= id_idx + 1 {
                continue;
            }
            let Some(can_id) = parse_id_token_radix(tokens[id_idx], 16) else {
                continue;
            };

            let len_tok = tokens[id_idx + 1];
            let is_fd_double_bracket = len_tok.starts_with("[[") && len_tok.ends_with("]]");
            let inner_len = len_tok.trim_matches(|c| c == '[' || c == ']');
            let Ok(declared_len) = inner_len.parse::<usize>() else {
                continue;
            };
            let max_len = declared_len.min(MAX_CAN_FD_DLC);

            let data_start = id_idx + 2;
            if tokens
                .get(data_start)
                .is_some_and(|t| t.eq_ignore_ascii_case("remote") || t.eq_ignore_ascii_case("RTR"))
            {
                if let Some(frame) = build_frame_from_parts(
                    bus_id,
                    can_id,
                    false,
                    false,
                    false,
                    is_tx,
                    true,
                    max_len as u8,
                    &[],
                ) {
                    out.push((ts_us, frame));
                }
                continue;
            }

            let mut count = 0usize;
            for &b_tok in &tokens[data_start..] {
                if count >= max_len {
                    break;
                }
                let Some(byte) = parse_byte_token_radix(b_tok, 16) else {
                    break;
                };
                payload_buf[count] = byte;
                count += 1;
            }

            let is_fd = is_fd_double_bracket
                || declared_len > MAX_CLASSICAL_CAN_DLC
                || count > MAX_CLASSICAL_CAN_DLC;
            if let Some(frame) = build_frame_from_parts(
                bus_id,
                can_id,
                is_fd,
                false,
                false,
                is_tx,
                false,
                0,
                &payload_buf[..count],
            ) {
                out.push((ts_us, frame));
            }
        }
    }
}

fn split_csv_row(line: &str) -> Vec<String> {
    let mut fields = Vec::with_capacity(10);
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    current.push('"');
                    let _ = chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == ',' {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    fields.push(current);
    fields
}

fn parse_nexus_csv_lines(content: &str, out: &mut Vec<(i128, RawCanFrame)>) {
    let mut payload_buf = [0u8; MAX_CAN_FD_DLC];

    for (line_idx, raw_line) in content.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line_idx == 0 && line.to_ascii_lowercase().starts_with("index,") {
            continue;
        }

        let cols = split_csv_row(line);
        if cols.len() < 9 {
            continue;
        }

        let Ok(time_sec) = cols[1].trim().parse::<f64>() else {
            continue;
        };
        if !time_sec.is_finite() {
            continue;
        }
        let ts_us = (time_sec * 1_000_000.0).round() as i128;

        let bus_1based = cols[2].trim().parse::<u16>().unwrap_or(1);
        let bus_id = (bus_1based.saturating_sub(1)).min(255) as u8;

        let proto = cols[3].trim();
        let is_err = proto.eq_ignore_ascii_case("ERR")
            || proto.eq_ignore_ascii_case("ERROR")
            || cols[4].trim().starts_with("ERR:");
        let is_tx = cols[5].trim().eq_ignore_ascii_case("Tx");

        let mut count = 0usize;
        for b_tok in cols[8].split_whitespace() {
            if count >= MAX_CAN_FD_DLC {
                break;
            }
            let Some(byte) = parse_byte_token_radix(b_tok, 16) else {
                break;
            };
            payload_buf[count] = byte;
            count += 1;
        }

        if is_err {
            let err_mask = parse_err_mask_token(&cols[4], 16).unwrap_or(CAN_ERR_BUSERROR);
            out.push((
                ts_us,
                build_error_frame(bus_id, err_mask, is_tx, &payload_buf[..count]),
            ));
            continue;
        }

        let is_fd = proto.eq_ignore_ascii_case("FD") || proto.eq_ignore_ascii_case("CANFD");
        let Some(can_id) = parse_id_token_radix(&cols[4], 16) else {
            continue;
        };

        if let Some(frame) = build_frame_from_parts(
            bus_id,
            can_id,
            is_fd,
            false,
            false,
            is_tx,
            false,
            0,
            &payload_buf[..count],
        ) {
            out.push((ts_us, frame));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_format_parsers_trc_asc_candump_log_and_csv_bit_exact() {
        // 1. PCAN-Trace v2.1 (Classical + CAN-FD + Extended 29-bit + Multi-Bus)
        let trc_v21 = "\
;$FILEVERSION=2.1
;$STARTTIME=45969.5000000000
;$COLUMNS=N,O,T,B,I,d,L,D
;---+--   ----+----  --+--  -+---  +  -+ -- -- -- -- -- -- --
     1      10.000  DT     1  0101      Rx  8  80 1A 00 00 00 00 00 00
     2      22.500  FB     2  0201      Rx  12 11 22 33 44 55 66 77 88 99 AA BB CC
     3      35.250  DT     1  18FF50E5  Tx  8  AA BB CC DD EE FF 00 11
";
        let trc_entries = parse_trace_text("capture.trc", trc_v21).expect("parse trc v2.1");
        assert_eq!(trc_entries.len(), 3);
        assert_eq!(trc_entries[0].rel_us, 0);
        assert_eq!(trc_entries[0].frame.bus_id, 0);
        assert_eq!(trc_entries[0].frame.arb_id, 0x101);
        assert!(!trc_entries[0].frame.is_extended());
        assert!(!trc_entries[0].frame.is_fd());
        assert_eq!(
            trc_entries[0].frame.payload(),
            &[0x80, 0x1A, 0, 0, 0, 0, 0, 0]
        );

        assert_eq!(trc_entries[1].rel_us, 12_500);
        assert_eq!(trc_entries[1].frame.bus_id, 1);
        assert_eq!(trc_entries[1].frame.arb_id, 0x201);
        assert!(trc_entries[1].frame.is_fd());
        assert!(trc_entries[1].frame.is_brs());
        assert_eq!(trc_entries[1].frame.dlc, 12);
        assert_eq!(
            trc_entries[1].frame.payload(),
            &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC]
        );

        assert_eq!(trc_entries[2].rel_us, 25_250);
        assert_eq!(trc_entries[2].frame.bus_id, 0);
        assert_eq!(trc_entries[2].frame.arb_id, 0x18FF_50E5);
        assert!(trc_entries[2].frame.is_extended());
        assert!(trc_entries[2].frame.is_tx());

        // 1b. PCAN-Trace v1.1
        let trc_v11 = "\
;$FILEVERSION=1.1
1)       5.000  Rx         0101  8  01 02 03 04 05 06 07 08
2)      15.500  Tx     18F00900  4  DE AD BE EF
";
        let v11_entries = parse_trace_text("legacy.trc", trc_v11).expect("parse trc v1.1");
        assert_eq!(v11_entries.len(), 2);
        assert_eq!(v11_entries[0].rel_us, 0);
        assert_eq!(v11_entries[0].frame.arb_id, 0x101);
        assert_eq!(v11_entries[1].rel_us, 10_500);
        assert!(v11_entries[1].frame.is_extended());
        assert_eq!(v11_entries[1].frame.payload(), &[0xDE, 0xAD, 0xBE, 0xEF]);

        // 2. Vector ASCII .asc (Classical CAN + CANFD)
        let asc_text = "\
date Sun Nov 08 12:00:00.000 2026
base hex  timestamps absolute
internal events logged
Begin Triggerblock Sun Nov 08 12:00:00.000 2026
   0.100000 1  101             Rx   d 8 10 20 30 40 50 60 70 80
   0.115500 CANFD 2 Rx 18FF50E5x 1 0 a 16 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F 10
End TriggerBlock
";
        let asc_entries = parse_trace_text("vector.asc", asc_text).expect("parse asc");
        assert_eq!(asc_entries.len(), 2);
        assert_eq!(asc_entries[0].rel_us, 0);
        assert_eq!(asc_entries[0].frame.bus_id, 0);
        assert_eq!(asc_entries[0].frame.arb_id, 0x101);
        assert!(!asc_entries[0].frame.is_fd());
        assert_eq!(asc_entries[1].rel_us, 15_500);
        assert_eq!(asc_entries[1].frame.bus_id, 1);
        assert_eq!(asc_entries[1].frame.arb_id, 0x18FF_50E5);
        assert!(asc_entries[1].frame.is_extended());
        assert!(asc_entries[1].frame.is_fd());
        assert!(asc_entries[1].frame.is_brs());
        assert_eq!(asc_entries[1].frame.dlc, 16);

        // 3. Linux candump .log (compact `#`, CAN-FD `##`, and bracketed `[8]`)
        let log_text = "\
(1700000000.100000) vcan0 123#DEADBEEF
(1700000000.125000) can1 18FF50E5##1112233445566778899AABBCCDDEEFF00
(1700000000.150000) can2 301 [8] 01 AA BB CC DD EE FF 99
";
        let log_entries = parse_trace_text("candump.log", log_text).expect("parse candump log");
        assert_eq!(log_entries.len(), 3);
        assert_eq!(log_entries[0].rel_us, 0);
        assert_eq!(log_entries[0].frame.bus_id, 0);
        assert_eq!(log_entries[0].frame.arb_id, 0x123);
        assert_eq!(log_entries[0].frame.payload(), &[0xDE, 0xAD, 0xBE, 0xEF]);

        assert_eq!(log_entries[1].rel_us, 25_000);
        assert_eq!(log_entries[1].frame.bus_id, 1);
        assert_eq!(log_entries[1].frame.arb_id, 0x18FF_50E5);
        assert!(log_entries[1].frame.is_extended());
        assert!(log_entries[1].frame.is_fd());
        assert!(log_entries[1].frame.is_brs());
        assert_eq!(log_entries[1].frame.dlc, 16);
        assert_eq!(log_entries[1].frame.payload()[0], 0x11);
        assert_eq!(log_entries[1].frame.payload()[15], 0x00);

        assert_eq!(log_entries[2].rel_us, 50_000);
        assert_eq!(log_entries[2].frame.bus_id, 2);
        assert_eq!(log_entries[2].frame.arb_id, 0x301);
        assert_eq!(log_entries[2].frame.dlc, 8);

        // 4. NexusCAN .csv export format (with quoted commas inside Decoded_Signals)
        let csv_text = "\
Index,Time_s,Bus,Protocol,ID_Hex,Direction,DLC,Symbol,Data_Hex,Decoded_Signals
1,0.000000,1,CC,0x101,Rx,8,\"INV_MotorStatus\",\"E8 03 00 00 00 00 00 00\",\"MotorSpeedRpm=500.0 rpm, Gear=3\"
2,0.040000,2,FD,0x18FF50E5,Tx,12,\"DCFC_Status\",\"01 02 03 04 05 06 07 08 09 0A 0B 0C\",\"V=802.5, I=120.0\"
";
        let csv_entries = parse_trace_text("session.csv", csv_text).expect("parse csv");
        assert_eq!(csv_entries.len(), 2);
        assert_eq!(csv_entries[0].rel_us, 0);
        assert_eq!(csv_entries[0].frame.bus_id, 0);
        assert_eq!(csv_entries[0].frame.arb_id, 0x101);
        assert!(!csv_entries[0].frame.is_extended());
        assert_eq!(csv_entries[1].rel_us, 40_000);
        assert_eq!(csv_entries[1].frame.bus_id, 1);
        assert_eq!(csv_entries[1].frame.arb_id, 0x18FF_50E5);
        assert!(csv_entries[1].frame.is_extended());
        assert!(csv_entries[1].frame.is_fd());
        assert!(csv_entries[1].frame.is_tx());
    }

    /// `(rel_us, bus_id, arb_id, flags, payload)` for compact assertions.
    fn rows(entries: &[CompiledReplayEntry]) -> Vec<(u64, u8, u32, u8, Vec<u8>)> {
        entries
            .iter()
            .map(|e| {
                (
                    e.rel_us,
                    e.frame.bus_id,
                    e.frame.arb_id,
                    e.frame.flags,
                    e.frame.payload().to_vec(),
                )
            })
            .collect()
    }

    const EXT: u8 = nexus_core::FLAG_EXTENDED;
    const FD: u8 = nexus_core::FLAG_FD;
    const BRS: u8 = nexus_core::FLAG_BRS;
    const RTR: u8 = nexus_core::FLAG_RTR;

    /// PEAK "CAN TRC File Format" v2.0 example: no Bus column; `ER`/`ST`/`EC` rows leave the ID
    /// and length columns empty. Previously every line was skipped (0 frames).
    #[test]
    fn pcan_trc_v2_0_without_bus_column_follows_columns_header() {
        let v20 = "\
;$FILEVERSION=2.0
;$STARTTIME=42209.4075997106
;$COLUMNS=N,O,T,I,d,l,D
;---+-- ------+------ +- --+----- +- +- +- -- -- -- -- -- -- --
     1      1059.900 DT     0300 Rx 7  00 00 00 00 04 00 00
     2      1283.231 DT     0300 Rx 7  00 00 00 00 04 00 00
     3      1298.945 DT     0400 Tx 2  00 00
     5      1334.416 FD     0500 Tx 12 01 02 03 04 05 06 07 08 09 0A 0B 0C
     6      1334.522 ER          Rx    04 00 02 00 00
     7      1334.531 ST          Rx    00 00 00 08
     8      1334.643 EC          Rx    02 02
     9      1335.156 DT 18EFC034 Tx 8  01 02 03 04 05 06 07 08
    10      1336.543 RR     0100 Rx 3
";
        let e = parse_trace_text("v20.trc", v20).expect("parse trc v2.0");
        let r = rows(&e);
        assert_eq!(r.len(), 7, "ST / EC rows carry no frame: {r:?}");
        assert_eq!(r[0], (0, 0, 0x300, 0, vec![0, 0, 0, 0, 4, 0, 0]));
        assert_eq!(r[2].2, 0x400);
        assert_eq!(r[2].3, nexus_core::FLAG_TX);
        assert_eq!(r[3].3, FD | nexus_core::FLAG_TX);
        assert_eq!(r[3].4, (1..=12).collect::<Vec<u8>>());
        // v2.0 error frame: empty ID -> general bus error mask, 5 error-frame data bytes.
        assert_eq!(e[4].frame.flags, nexus_core::FLAG_ERROR);
        assert_eq!(e[4].frame.arb_id, CAN_ERR_BUSERROR);
        assert_eq!(e[4].frame.payload(), &[4, 0, 2, 0, 0]);
        assert_eq!(r[5].2, 0x18EF_C034);
        assert_eq!(r[5].3, EXT | nexus_core::FLAG_TX);
        assert_eq!(r[6].2, 0x100);
        assert_eq!(r[6].3, RTR);
        assert_eq!(e[6].frame.dlc, 3);

        // Same body without a `$COLUMNS` header: the v2.0 default layout applies.
        let no_header = v20.replace(";$COLUMNS=N,O,T,I,d,l,D\n", "");
        assert_eq!(rows(&parse_trace_text("v20.trc", &no_header).unwrap()), r);
    }

    /// PEAK v2.1 example with the reserved `R` column (`-` for CAN). Previously `-` became the
    /// length and the real length a data byte (8-byte classic frame -> 12-byte FD frame).
    #[test]
    fn pcan_trc_v2_1_reserved_column_is_skipped() {
        let v21 = "\
;$FILEVERSION=2.1
;$STARTTIME=41766.4648963872
;$COLUMNS=N,O,T,B,I,d,R,L,D
     1      1059.900 DT 1      0300 Rx - 7    00 00 00 00 04 00 00
     2      1298.945 DT 1      0400 Tx - 8    01 02 03 04 05 06 07 08
     5      1334.416 FD 1      0500 Tx - 9    01 02 03 04 05 06 07 08 09 0A 0B 0C
     6      1334.522 ER 1         - Rx - 5    04 00 02 00 00
     7      1334.224 EV 1 User-defined event for bus 1
     8      1334.225 EV - User-defined event for all busses
     9      1334.231 ST 1         - Rx - 4    00 00 00 08
    11      1334.643 EC 1         - Rx - 2    02 02
    12      1335.156 FB 2  18EFC034 Tx - 9    01 02 03 04 05 06 07 08 09 0A 0B 0C
    13      1336.543 RR 1      0100 Rx - 3
";
        let e = parse_trace_text("v21.trc", v21).expect("parse trc v2.1");
        let r = rows(&e);
        assert_eq!(r.len(), 6, "EV / ST / EC rows carry no frame: {r:?}");
        assert_eq!(r[0], (0, 0, 0x300, 0, vec![0, 0, 0, 0, 4, 0, 0]));
        assert_eq!(e[1].frame.dlc, 8);
        assert!(
            !e[1].frame.is_fd(),
            "8-byte classic frame must stay classic"
        );
        assert_eq!(r[1].4, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        // `L` is the DLC code (9 -> 12 bytes); the payload comes from the data column.
        assert_eq!(e[2].frame.dlc, 12);
        assert_eq!(r[2].3, FD | nexus_core::FLAG_TX);
        // Error frame: `-` ID -> bus error mask, length 5 consumed, 5 data bytes.
        assert_eq!(e[3].frame.flags, nexus_core::FLAG_ERROR);
        assert_eq!(e[3].frame.arb_id, CAN_ERR_BUSERROR);
        assert_eq!(e[3].frame.payload(), &[4, 0, 2, 0, 0]);
        assert_eq!(r[4].1, 1);
        assert_eq!(r[4].3, EXT | FD | BRS | nexus_core::FLAG_TX);
        assert_eq!(r[5].3, RTR);
        assert_eq!(e[5].frame.dlc, 3);
    }

    /// Files that declare `R` but never write it (seen in the wild) still parse; a real J1939
    /// destination address in `R` is skipped.
    #[test]
    fn pcan_trc_v2_1_declared_reserved_column_tolerates_omission_and_j1939() {
        let omitted = "\
;$FILEVERSION=2.1
;$COLUMNS=N,O,T,B,I,d,R,L,D
     1         0.000 DT  1      101 Rx  8  08 1F 96 00 A8 01 44 00
     2         0.500 RR  1      123 Rx  4
     3         1.000 DT  1      103 Rx  1  00
";
        let r = rows(&parse_trace_text("x.trc", omitted).unwrap());
        assert_eq!(r[0].4, vec![0x08, 0x1F, 0x96, 0x00, 0xA8, 0x01, 0x44, 0x00]);
        assert_eq!(r[1].3, RTR);
        assert_eq!(r[2].4, vec![0x00]);

        let j1939 = "\
;$FILEVERSION=2.1
;$COLUMNS=N,O,T,B,I,d,R,L,D
     1         0.000 DT  3  18EFC034 Tx 2A 8  01 02 03 04 05 06 07 08
";
        let r = rows(&parse_trace_text("x.trc", j1939).unwrap());
        assert_eq!(r[0].1, 2);
        assert_eq!(r[0].4, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    /// v2.x without a `$COLUMNS` header and without `N`: optional columns are inferred per line;
    /// NexusCAN's own export header (`N,O,T,B,I,d,L,D`, ER rows with the error mask) round-trips.
    #[test]
    fn pcan_trc_v2_inferred_and_nexuscan_export_layouts() {
        let headerless = "\
;$FILEVERSION=2.1
      0.000 DT 1 0101 Rx - 2 AA BB
      1.000 DT 0102 Rx 1 CC
";
        let r = rows(&parse_trace_text("x.trc", headerless).unwrap());
        assert_eq!(
            r,
            vec![
                (0, 0, 0x101, 0, vec![0xAA, 0xBB]),
                (1000, 0, 0x102, 0, vec![0xCC])
            ]
        );

        let export = "\
;$FILEVERSION=2.1
;$COLUMNS=N,O,T,B,I,d,L,D
      1       0.000 DT  2     0101 Rx  2  AA BB
      2       1.000 ER  1 00000080 Er  4  04 08 00 00
";
        let e = parse_trace_text("x.trc", export).unwrap();
        assert_eq!(rows(&e)[0], (0, 1, 0x101, 0, vec![0xAA, 0xBB]));
        assert_eq!(e[1].frame.flags, nexus_core::FLAG_ERROR);
        assert_eq!(e[1].frame.arb_id, 0x80);
        assert_eq!(e[1].frame.payload(), &[4, 8, 0, 0]);
    }

    /// PEAK v1.0 example (no `$FILEVERSION`, no Type column). Previously every line was skipped.
    #[test]
    fn pcan_trc_v1_0_without_type_column() {
        let v10 = "\
;##########################################################################
;   Columns description:
;----+-   ---+---  ----+---  +  -+ -- -- ...
     1)      1841  0001  8  00 11 22 33 44 55 66 77
     2)      1842  0008  4  ERROR 00 19 08 08
     3)      1843  FFFFFFFF  4  00 00 00 04 -- -- -- -- BUSLIGHT
     4)      1844  0100  3  RTR
";
        let e = parse_trace_text("v10.trc", v10).expect("parse trc v1.0");
        assert_eq!(e.len(), 3, "the FFFFFFFF error warning is skipped");
        assert_eq!(
            rows(&e)[0],
            (
                0,
                0,
                0x001,
                0,
                vec![0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]
            )
        );
        assert_eq!(e[1].rel_us, 1_000);
        assert_eq!(e[1].frame.flags, nexus_core::FLAG_ERROR);
        assert_eq!(e[1].frame.arb_id, 0x8);
        assert_eq!(e[1].frame.payload(), &[0x00, 0x19, 0x08, 0x08]);
        assert_eq!(e[2].frame.arb_id, 0x100);
        assert_eq!(e[2].frame.flags, RTR);
        assert_eq!(e[2].frame.dlc, 3);
    }
}

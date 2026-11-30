//! NexusCANCloud parity harness (qa-tester, spec `docs/specs/recording-review.md` §6).
//!
//! Dumps the native `nexus-trace` parse of every file listed in `NEXUS_TRACE_PARITY_IN`
//! (one absolute path per line) as JSON to `NEXUS_TRACE_PARITY_OUT`, using the exact entry point
//! and options of the cloud WASM wrapper (`parse_trace_bytes_detected_with_options`). The cloud
//! test suite (`tests/integration/trace-wasm-parity.test.ts`) compares this dump frame by frame
//! with the WASM `parseTrace` output. Without the env vars the test is a no-op.

use nexus_trace::{parse_trace_bytes_detected_with_options, TraceParseOptions, MAX_MF4_FRAMES};
use std::fmt::Write as _;

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[test]
fn dump_native_trace_parse_for_cloud_parity() {
    let (Ok(list), Ok(out_path)) = (
        std::env::var("NEXUS_TRACE_PARITY_IN"),
        std::env::var("NEXUS_TRACE_PARITY_OUT"),
    ) else {
        return;
    };
    let max_mf4_frames = std::env::var("NEXUS_TRACE_PARITY_MAX_MF4")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(MAX_MF4_FRAMES);
    let options = TraceParseOptions { max_mf4_frames };

    let mut json = String::from("[");
    for (i, path) in list
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .enumerate()
    {
        if i > 0 {
            json.push(',');
        }
        let bytes = std::fs::read(path).expect("read parity fixture");
        let file_name = std::path::Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let _ = write!(json, "{{\"path\":{},", json_str(path));
        match parse_trace_bytes_detected_with_options(file_name, &bytes, &options) {
            Ok(parsed) => {
                let _ = write!(
                    json,
                    "\"ok\":true,\"format\":\"{}\",\"frames\":[",
                    parsed.format.as_str()
                );
                for (j, e) in parsed.entries.iter().enumerate() {
                    if j > 0 {
                        json.push(',');
                    }
                    let f = &e.frame;
                    let mut hex = String::with_capacity(f.payload().len() * 2);
                    for b in f.payload() {
                        let _ = write!(hex, "{b:02x}");
                    }
                    let _ = write!(
                        json,
                        "[{},{},{},{},{},\"{}\"]",
                        e.rel_us, f.arb_id, f.bus_id, f.flags, f.dlc, hex
                    );
                }
                json.push_str("]}");
            }
            Err(err) => {
                let _ = write!(json, "\"ok\":false,\"error\":{}}}", json_str(err.message()));
            }
        }
    }
    json.push(']');
    std::fs::write(&out_path, json).expect("write parity dump");
}

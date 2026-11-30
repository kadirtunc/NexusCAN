//! WP-6 regression tests: hostile / malformed trace inputs found by (or written for) the
//! `crates/nexus-hal/fuzz` cargo-fuzz targets. They run in the normal stable `cargo test`.
//!
//! The pure parser cases moved to `crates/nexus-trace/tests/hostile_traces.rs` together with the
//! parsers; the cases here also exercise the `nexus-hal` DTO plane / IPC import path (through the
//! historical `nexus_hal::pipeline::replay` re-exports).
//!
//! Every input here must be handled without panicking; the parsers return `Ok` (possibly with
//! fewer frames) or a typed `HalError`, never abort the process.

use nexus_hal::pipeline::replay::{
    compile_chronological_frames, entries_to_chronological_dtos, parse_trace_bytes,
    parse_trace_text, CompiledReplayEntry,
};

fn assert_sorted_and_normalized(entries: &[CompiledReplayEntry]) {
    if let Some(first) = entries.first() {
        assert_eq!(first.rel_us, 0);
    }
    assert!(entries.windows(2).all(|w| w[0].rel_us <= w[1].rel_us));
}

/// Finite but huge timestamps saturate `f64 as i128` to `i128::MAX` / `i128::MIN`; the origin
/// normalization `ts - origin` used to overflow (panic in debug, silent wrap in release).
#[test]
fn extreme_finite_timestamps_do_not_overflow_origin_normalization() {
    let cases: [(&str, &str); 4] = [
        ("x.log", "(1e300) can0 123#00\n(-1e300) can0 124#01\n"),
        (
            "x.asc",
            "date Thu Jan 1\n1e300 1 123 Rx d 1 00\n-1e300 1 124 Rx d 1 01\n",
        ),
        ("x.log", "1e300 can0 123#00\n-1e300 can0 124#01\n"),
        (
            "x.csv",
            "Index,Time_s,Bus,Protocol,ID_Hex,Direction,DLC,Symbol,Data_Hex,Decoded_Signals\n\
             1,1e300,1,CC,0x123,Rx,1,\"\",\"00\",\"\"\n\
             2,-1e300,1,CC,0x124,Rx,1,\"\",\"01\",\"\"\n",
        ),
    ];
    for (name, content) in cases {
        let entries = parse_trace_text(name, content).expect("text parser returns Ok");
        assert_sorted_and_normalized(&entries);
        if entries.len() == 2 {
            // The earliest (-1e300) frame is the origin; the other one saturates at u64::MAX.
            assert_eq!(entries[0].frame.arb_id, 0x124);
            assert_eq!(entries[1].rel_us, u64::MAX);
        }
        let dtos = entries_to_chronological_dtos(&entries);
        assert_eq!(compile_chronological_frames(&dtos).len(), entries.len());
    }
}

/// Binary garbage routed through the IPC import path with each supported extension.
#[test]
fn binary_garbage_through_every_extension_does_not_panic() {
    let mut garbage = Vec::with_capacity(4096);
    let mut x = 0x1234_5678u32;
    for _ in 0..4096 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        garbage.push((x & 0xFF) as u8);
    }
    for name in ["g.trc", "g.asc", "g.log", "g.csv", "g.blf"] {
        let _ = parse_trace_bytes(name, &garbage);
    }
    let mut logg = garbage.clone();
    logg[..4].copy_from_slice(b"LOGG");
    let _ = parse_trace_bytes("g.trc", &logg);
}

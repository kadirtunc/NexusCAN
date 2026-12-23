//! Wire envelope of a remote `nexuscan agent` / NexusCANCloud live stream (contract
//! remote-device-v1 §1) and its conversion into [`RawCanFrame`]s (§3.4).
//!
//! Minimal serde mirror of `nexus_cloud::BridgeTelemetryFrame`: only the fields the desktop uses;
//! unknown fields are ignored so newer agents stay compatible.

use nexus_core::frame::{
    RawCanFrame, EXT_CAN_ID_MASK, FLAG_BRS, FLAG_ERROR, FLAG_EXTENDED, FLAG_FD, FLAG_HW_TIMESTAMP,
    FLAG_TX, MAX_CAN_FD_DLC, MAX_CLASSICAL_CAN_DLC, STD_CAN_ID_MASK,
};
use serde::Deserialize;

use crate::traits::BusState;

/// One server → client text message. `kind` is the `type` tag; other tags' payloads are ignored.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Envelope {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub snapshot: Option<SnapshotWire>,
    /// `HELLO` only (logging).
    #[serde(default)]
    pub agent_name: Option<String>,
    /// `HELLO` only (logging).
    #[serde(default)]
    pub interface: Option<String>,
    /// `HELLO` / `BUS_MODE`: Listen-Only in effect on the agent (missing on old agents).
    #[serde(default)]
    pub listen_only: Option<bool>,
    /// `HELLO` only: compatibility field for agents advertising consent as `swAllowTx`.
    #[serde(default)]
    pub sw_allow_tx: Option<bool>,
    /// `HELLO` only: remote TX consent. Actual software TX state is `txArmed`.
    #[serde(default)]
    pub tx_allowed: Option<bool>,
    /// `BUS_MODE` only.
    #[serde(default)]
    pub ok: Option<bool>,
    /// `BUS_MODE` / `TX_ERROR`.
    #[serde(default)]
    pub error: Option<String>,
    /// `BUS_MODE` only (remote-tx-v1 §1.2): TX armed on the agent (missing on old agents).
    #[serde(default)]
    pub tx_armed: Option<bool>,
    /// `TX_ERROR` only: `seq` of the rejected `TX_FRAME`.
    #[serde(default)]
    pub seq: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SnapshotWire {
    #[serde(default)]
    pub recent_chronological: Vec<ChronoWire>,
    #[serde(default)]
    pub chrono_seq_start: Option<u64>,
    #[serde(default)]
    pub chrono_truncated: Option<bool>,
    #[serde(default)]
    pub dropped_frames: u64,
    #[serde(default)]
    pub buses: Vec<BusWire>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChronoWire {
    pub timestamp_us: u64,
    pub arb_id: u32,
    #[serde(default)]
    pub is_extended: bool,
    #[serde(default)]
    pub is_fd: bool,
    #[serde(default)]
    pub is_brs: bool,
    #[serde(default)]
    pub is_tx: bool,
    #[serde(default)]
    pub is_error: bool,
    pub dlc: u8,
    #[serde(default)]
    pub raw_bytes: Vec<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BusWire {
    #[serde(default)]
    pub bus_state: BusStateWire,
    #[serde(default)]
    pub tx_error_count: u32,
    #[serde(default)]
    pub rx_error_count: u32,
}

#[derive(Debug, Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum BusStateWire {
    #[default]
    Active,
    Warning,
    Passive,
    BusOff,
    #[serde(other)]
    Other,
}

impl SnapshotWire {
    /// Worst remote controller state + max TEC/REC. A remote `Disconnected` bus is not mapped
    /// to [`BusState::Disconnected`]: that would make the local pipeline drop this channel.
    pub(crate) fn health(&self) -> (BusState, u32, u32) {
        let mut state = BusState::Active;
        let (mut tec, mut rec) = (0, 0);
        for b in &self.buses {
            let s = match b.bus_state {
                BusStateWire::Warning => BusState::Warning,
                BusStateWire::Passive => BusState::Passive,
                BusStateWire::BusOff => BusState::BusOff,
                BusStateWire::Active | BusStateWire::Other => BusState::Active,
            };
            if s.to_u8() > state.to_u8() {
                state = s;
            }
            tec = tec.max(b.tx_error_count);
            rec = rec.max(b.rx_error_count);
        }
        (state, tec, rec)
    }
}

/// Per-connection stream state: continuity, remote drop baseline and clock offset.
#[derive(Debug, Default)]
pub(crate) struct WireDecoder {
    expected_seq: Option<u64>,
    remote_dropped: Option<u64>,
    ts_offset: Option<u64>,
    last_remote_ts: u64,
    /// Cumulative frames lost (seq gaps + remote drop increase + skipped malformed records).
    pub lost: u64,
}

impl WireDecoder {
    /// New WebSocket session: the agent may have restarted, so continuity baselines reset
    /// (the clock offset is re-derived when remote time jumps backwards).
    pub(crate) fn reset_stream(&mut self) {
        self.expected_seq = None;
        self.remote_dropped = None;
    }

    /// Converts one snapshot's chronological records, calling `emit` per valid frame.
    pub(crate) fn decode(
        &mut self,
        snap: &SnapshotWire,
        bus_id: u8,
        now_us: impl Fn() -> u64,
        mut emit: impl FnMut(RawCanFrame),
    ) {
        let mut skip = 0usize;
        match (snap.chrono_seq_start, self.expected_seq) {
            (Some(start), Some(exp)) if start > exp => self.lost += start - exp,
            // Overlap with records already delivered: drop the duplicates.
            (Some(start), Some(exp)) if start < exp => {
                skip = usize::try_from(exp - start).unwrap_or(usize::MAX);
            }
            // Continuity unknown but the agent reports omitted frames: count at least one.
            (None, _) if snap.chrono_truncated == Some(true) => self.lost += 1,
            _ => {}
        }
        self.expected_seq = snap.chrono_seq_start.map(|s| {
            (s + snap.recent_chronological.len() as u64).max(self.expected_seq.unwrap_or(0))
        });

        if let Some(prev) = self.remote_dropped {
            self.lost += snap.dropped_frames.saturating_sub(prev);
        }
        self.remote_dropped = Some(snap.dropped_frames);

        for rec in snap.recent_chronological.iter().skip(skip) {
            match self.convert(rec, bus_id, &now_us) {
                Some(f) => emit(f),
                None => self.lost += 1,
            }
        }
    }

    fn convert(
        &mut self,
        r: &ChronoWire,
        bus_id: u8,
        now_us: &impl Fn() -> u64,
    ) -> Option<RawCanFrame> {
        let len = r.raw_bytes.len();
        let max = if r.is_fd {
            MAX_CAN_FD_DLC
        } else {
            MAX_CLASSICAL_CAN_DLC
        };
        if len > max || usize::from(r.dlc) != len {
            return None;
        }
        if self.ts_offset.is_none() || r.timestamp_us < self.last_remote_ts {
            self.ts_offset = Some(now_us().wrapping_sub(r.timestamp_us));
        }
        self.last_remote_ts = r.timestamp_us;
        let mut flags = FLAG_HW_TIMESTAMP;
        let id_mask = if r.is_extended || r.is_error {
            EXT_CAN_ID_MASK
        } else {
            STD_CAN_ID_MASK
        };
        for (on, bit) in [
            (r.is_extended, FLAG_EXTENDED),
            (r.is_fd, FLAG_FD),
            (r.is_brs, FLAG_BRS),
            (r.is_error, FLAG_ERROR),
            (r.is_tx, FLAG_TX),
        ] {
            if on {
                flags |= bit;
            }
        }
        let mut data = [0u8; 64];
        data[..len].copy_from_slice(&r.raw_bytes);
        Some(RawCanFrame {
            timestamp_us: r.timestamp_us.wrapping_add(self.ts_offset.unwrap_or(0)),
            arb_id: r.arb_id & id_mask,
            bus_id,
            dlc: r.dlc,
            flags,
            _reserved: 0,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(ts: u64, fd: bool, bytes: Vec<u8>) -> ChronoWire {
        ChronoWire {
            timestamp_us: ts,
            arb_id: 0x18FF_50E5,
            is_extended: true,
            is_fd: fd,
            is_brs: fd,
            is_tx: false,
            is_error: false,
            dlc: bytes.len() as u8,
            raw_bytes: bytes,
        }
    }

    fn snap(start: u64, recs: Vec<ChronoWire>, dropped: u64) -> SnapshotWire {
        SnapshotWire {
            recent_chronological: recs,
            chrono_seq_start: Some(start),
            dropped_frames: dropped,
            ..Default::default()
        }
    }

    fn run(d: &mut WireDecoder, s: &SnapshotWire) -> Vec<RawCanFrame> {
        let mut v = Vec::new();
        d.decode(s, 3, || 1_000_000, |f| v.push(f));
        v
    }

    #[test]
    fn remote_fd64_converts_with_local_bus_and_flags() {
        let mut d = WireDecoder::default();
        let bytes: Vec<u8> = (0..64).collect();
        let out = run(
            &mut d,
            &snap(
                0,
                vec![rec(500, true, bytes.clone()), rec(700, false, vec![1, 2])],
                0,
            ),
        );
        assert_eq!(out.len(), 2);
        let f = out[0];
        assert_eq!((f.bus_id, f.dlc, f.arb_id), (3, 64, 0x18FF_50E5));
        assert_eq!(&f.data[..], &bytes[..]);
        assert_eq!(
            f.flags,
            FLAG_HW_TIMESTAMP | FLAG_EXTENDED | FLAG_FD | FLAG_BRS
        );
        assert_eq!(f.timestamp_us, 1_000_000);
        assert_eq!(
            out[1].timestamp_us - f.timestamp_us,
            200,
            "remote spacing kept"
        );
        assert_eq!(d.lost, 0);
    }

    #[test]
    fn remote_malformed_records_skipped_and_counted() {
        let mut d = WireDecoder::default();
        let mut bad_dlc = rec(1, false, vec![1, 2, 3]);
        bad_dlc.dlc = 8;
        let recs = vec![
            rec(1, true, vec![0; 65]),
            rec(2, false, vec![0; 12]),
            bad_dlc,
            rec(3, false, vec![9]),
        ];
        let out = run(&mut d, &snap(0, recs, 0));
        assert_eq!(out.len(), 1);
        assert_eq!(d.lost, 3);
    }

    #[test]
    fn remote_seq_gap_and_remote_drops_counted_overlap_deduped() {
        let mut d = WireDecoder::default();
        assert_eq!(
            run(
                &mut d,
                &snap(10, vec![rec(1, false, vec![]), rec(2, false, vec![])], 5)
            )
            .len(),
            2
        );
        // Expected 12, got 15 → 3 lost; remote dropped 5 → 9 → 4 lost.
        assert_eq!(
            run(&mut d, &snap(15, vec![rec(3, false, vec![])], 9)).len(),
            1
        );
        assert_eq!(d.lost, 7);
        // Overlap: 15 already delivered, 16 is new.
        assert_eq!(
            run(
                &mut d,
                &snap(15, vec![rec(3, false, vec![]), rec(4, false, vec![])], 9)
            )
            .len(),
            1
        );
        assert_eq!(d.lost, 7);
        d.reset_stream();
        assert_eq!(
            run(&mut d, &snap(0, vec![rec(1, false, vec![])], 0)).len(),
            1
        );
        assert_eq!(d.lost, 7, "agent restart is not loss");
    }

    #[test]
    fn remote_real_bridge_frame_parses() {
        // Captured from a serialized `nexus_cloud::BridgeTelemetryFrame` (nexus-hal must not link nexus-cloud).
        let json = serde_json::json!({
          "snapshot": {
            "activeIdsCount": 0,
            "buses": [],
            "chronoSeqStart": 42,
            "decodedSignalsCount": 0,
            "droppedFrames": 4,
            "estimatedBusLoadPct": 0.0,
            "fpsRx": 0.0,
            "fpsTx": 0.0,
            "frames": [],
            "recentChronological": [
              {
                "arbId": 419385573,
                "busId": 0,
                "dlc": 12,
                "isBrs": true,
                "isError": false,
                "isExtended": true,
                "isFd": true,
                "isTx": false,
                "messageKey": "EXT:0x18FF50E5",
                "rawBytes": [
                  7,
                  7,
                  7,
                  7,
                  7,
                  7,
                  7,
                  7,
                  7,
                  7,
                  7,
                  7
                ],
                "timestampUs": 9
              }
            ],
            "seq": 7,
            "timestampUs": 123,
            "totalFramesRx": 0,
            "totalFramesTx": 0,
            "txPanicLatched": false
          },
          "type": "TELEMETRY_SNAPSHOT"
        })
        .to_string();
        let env: Envelope = serde_json::from_str(&json).expect("envelope");
        assert_eq!(env.kind, "TELEMETRY_SNAPSHOT");
        let s = env.snapshot.expect("snapshot");
        assert_eq!(
            (
                s.chrono_seq_start,
                s.dropped_frames,
                s.recent_chronological.len()
            ),
            (Some(42), 4, 1)
        );
        assert_eq!(s.recent_chronological[0].raw_bytes.len(), 12);
    }
}

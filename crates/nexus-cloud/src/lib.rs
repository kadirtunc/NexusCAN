//! # nexus-cloud
//!
//! Shared Read-Only Cloud bridge building blocks for `NexusCAN` (`NexusCAN` <-> `NexusCANCloud`):
//! wire protocol, cadence/backoff, pairing types and URL safety. The single WebSocket client
//! that uses them is `nexus-cli`'s `ws_bridge` (Faz 6 WP-2).
//!
//! ### Core Architectural Guarantees
//! 1. **Zero Local Hot-Path Backpressure:** Subscribes exclusively via
//!    `tokio::sync::broadcast::Receiver<BridgeTelemetryFrame>`. Slow or disconnected
//!    WAN links trigger `RecvError::Lagged(skipped)` drops without ever blocking
//!    local 60 FPS `NexusCAN` CAN / CAN-FD analysis.
//! 2. **Compile-Time & Runtime Read-Only Safety:** No `nexus-hal` dependency and no
//!    remote CAN `TX` or `Arm Active Bus` message variants exist.
//! 3. **Two-Plane SHA-256 Schema Deduplication & Adaptive Cadence (`2Hz`..`60Hz`).**

#![forbid(unsafe_code)]

pub mod cadence;
pub mod pairing;
pub mod protocol;
pub mod sha256;
pub mod url_safety;

pub use cadence::{CadenceDecimator, ExponentialBackoff};
pub use pairing::{
    DeviceApiToken, DevicePairingState, PairingCode, PairingError, DEVICE_TOKEN_PREFIX,
    PAIRING_PREFIX,
};
pub use protocol::{
    parse_inbound_cloud_message, BridgeHelloFrame, BridgeStreamStateKind, BridgeTargetHz,
    BridgeTelemetryFrame, BusHealthWireDto, BusStateKind, CaptureStatusFrame,
    ChronologicalFrameWireDto, CloudProtocolError, CycleHealthKind, FrameTelemetryWireDto,
    InboundCloudMessage, LiveSignalWireDto, RateControlFrame, SchemaAckFrame, SchemaAckStatus,
};
pub use sha256::{sha256_digest, sha256_hex};
pub use url_safety::{is_loopback_host, redact_url, TLS_NOT_SUPPORTED_MSG};

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn pairing_code_and_redacted_token_validation() {
        let code = PairingCode::parse(" nxc-9f3a-b72c ").expect("valid pairing code");
        assert_eq!(code.as_str(), "NXC-9F3A-B72C");

        assert!(PairingCode::parse("NXC-123-4567").is_err());
        assert!(PairingCode::parse("BAD-9F3A-B72C").is_err());
        assert!(PairingCode::parse("NXC-9F3$-B72C").is_err());

        let tok = DeviceApiToken::parse("nxc_tok_9f3a88cc771122334455").expect("valid token");
        let debug_str = format!("{tok:?}");
        let display_str = format!("{tok}");
        assert!(!debug_str.contains("88cc771122334455"));
        assert!(!display_str.contains("88cc771122334455"));
        assert!(debug_str.contains("[REDACTED]"));
        assert_eq!(
            tok.bearer_header_value(),
            "Bearer nxc_tok_9f3a88cc771122334455"
        );
    }

    #[test]
    fn pairing_state_accepts_one_approval_only() {
        let mut state = DevicePairingState::begin("NXC-9F3A-B72C", "poll").unwrap();
        assert!(state.complete_approval("proj", "not-a-token").is_err());
        assert!(matches!(state, DevicePairingState::PendingApproval { .. }));
        state
            .complete_approval("proj", "nxc_tok_abcdef0123456789")
            .unwrap();
        assert!(
            matches!(&state, DevicePairingState::Paired { project_id, .. } if project_id == "proj")
        );
        assert_eq!(
            state.complete_approval("proj", "nxc_tok_abcdef0123456789"),
            Err(PairingError::NotPending)
        );
    }

    #[test]
    fn read_only_cloud_safety_blocks_remote_can_tx_and_arm_bus() {
        let forbidden_payloads = [
            r#"{"type":"TX","arbId":257,"data":[1,2,3,4]}"#,
            r#"{"type":"CAN_TX","arbId":257}"#,
            r#"{"type":"SEND_FRAME","busId":0}"#,
            r#"{"type":"CMD_ARM_ACTIVE_BUS","busId":0}"#,
            r#"{"type":"ARM_ACTIVE_BUS"}"#,
            r#"{"type":"PERIODIC_TX","cycleMs":10}"#,
        ];

        for bad_json in forbidden_payloads {
            let err = parse_inbound_cloud_message(bad_json)
                .expect_err("actuation command must be rejected");
            assert!(
                matches!(err, CloudProtocolError::ForbiddenRemoteActuationCommand(_)),
                "Expected ForbiddenRemoteActuationCommand, got {err:?}"
            );
        }

        let unknown_err =
            parse_inbound_cloud_message(r#"{"type":"REMOTE_SHELL_EXEC"}"#).unwrap_err();
        assert!(matches!(
            unknown_err,
            CloudProtocolError::UnknownInboundCommand(_)
        ));
    }

    #[test]
    fn cadence_decimator_accurately_scales_60hz_to_20hz_and_2hz() {
        // Simulate 3 seconds of 60Hz snapshots (180 frames at 16,666 us intervals)
        let mut dec_20 = CadenceDecimator::new(BridgeTargetHz::Hz20);
        let mut emitted_20 = 0usize;
        for i in 0..180u64 {
            if dec_20.should_emit(i * 16_666) {
                emitted_20 += 1;
            }
        }
        // 3 sec * 20 Hz = 60 frames
        assert_eq!(emitted_20, 60);

        let mut dec_2 = CadenceDecimator::new(BridgeTargetHz::Hz2);
        let mut emitted_2 = 0usize;
        for i in 0..180u64 {
            if dec_2.should_emit(i * 16_666) {
                emitted_2 += 1;
            }
        }
        // 3 sec * 2 Hz = 6 frames
        assert_eq!(emitted_2, 6);

        let mut dec_60 = CadenceDecimator::new(BridgeTargetHz::Hz60);
        let mut emitted_60 = 0usize;
        for i in 0..180u64 {
            if dec_60.should_emit(i * 16_666) {
                emitted_60 += 1;
            }
        }
        assert_eq!(emitted_60, 180);
    }

    #[test]
    fn exponential_backoff_clamps_and_resets() {
        let mut backoff = ExponentialBackoff::new(500, 5_000);
        assert_eq!(backoff.next_delay(), Duration::from_millis(500));
        assert_eq!(backoff.next_delay(), Duration::from_millis(1_000));
        assert_eq!(backoff.next_delay(), Duration::from_millis(2_000));
        assert_eq!(backoff.next_delay(), Duration::from_millis(4_000));
        assert_eq!(backoff.next_delay(), Duration::from_millis(5_000));
        assert_eq!(backoff.next_delay(), Duration::from_millis(5_000));
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_millis(500));
    }
}

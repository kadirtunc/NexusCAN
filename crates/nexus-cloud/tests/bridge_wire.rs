//! Every cloud -> agent frame of the shared wire fixtures (WP-12) must parse. The agent -> cloud
//! fixtures are checked in `nexus-cli` (`ws_bridge`), which builds those frames.

use nexus_cloud::{parse_inbound_cloud_message, InboundCloudMessage, SchemaAckStatus};
use serde_json::Value;

fn parse(name: &str) -> InboundCloudMessage {
    let path = format!(
        "{}/tests/fixtures/bridge-wire/inbound_{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(file["direction"], "inbound", "{path}");
    parse_inbound_cloud_message(&file["frame"].to_string())
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[test]
fn inbound_fixtures_parse_to_the_expected_messages() {
    use InboundCloudMessage as M;
    assert!(
        matches!(parse("schema_ack_known"), M::SchemaAck(a) if a.status == SchemaAckStatus::Known && a.dbc_version_id.as_deref() == Some("ver-1"))
    );
    assert!(
        matches!(parse("schema_ack_upload_required"), M::SchemaAck(a) if a.status == SchemaAckStatus::UploadRequired)
    );
    assert!(matches!(parse("rate_control"), M::RateControl(r) if r.target_hz.as_u8() == 2));
    assert!(matches!(parse("capture_status"), M::CaptureStatus(c) if !c.capturing));
    assert!(matches!(parse("capture_status_suspended"), M::CaptureStatus(c) if c.capturing));
    assert!(matches!(
        parse("ping"),
        M::Ping {
            timestamp_ms: 1_700_000_000_123
        }
    ));
    assert!(matches!(
        parse("pong"),
        M::Pong {
            timestamp_ms: 1_700_000_000_123
        }
    ));
    assert!(
        matches!(parse("bridge_error"), M::BridgeError { code, .. } if code == "INVALID_TELEMETRY_SNAPSHOT")
    );
}

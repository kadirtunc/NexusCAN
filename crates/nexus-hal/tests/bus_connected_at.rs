//! `BusHealthDto.connectedAtMs`: set on connect (Unix epoch ms), kept across a Listen-Only ↔
//! Active mode switch (which reopens the channel), and reset by a fresh connect.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nexus_hal::{ChannelConfigDto, PipelineEngine, MOCK0_DEVICE_ID};

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn connect(engine: &PipelineEngine) -> u64 {
    let cfg = ChannelConfigDto {
        bus_id: 0,
        listen_only: true,
        mock_fps_preset: Some(500),
        ..ChannelConfigDto::default()
    };
    let dto = engine
        .cmd_connect_bus(MOCK0_DEVICE_ID.to_string(), cfg)
        .expect("connect");
    dto.connected_at_ms.expect("connectedAtMs set on connect")
}

#[test]
fn connected_at_survives_mode_switch_and_resets_on_reconnect() {
    let engine = PipelineEngine::new();
    let before = now_ms();
    let t0 = connect(&engine);
    assert!(t0 >= before && t0 <= now_ms(), "t0={t0} before={before}");

    let json = serde_json::to_value(engine.flush_snapshot_now().expect("snap")).expect("json");
    assert_eq!(
        json["buses"][0]["connectedAtMs"].as_u64(),
        Some(t0),
        "{json}"
    );

    std::thread::sleep(Duration::from_millis(20));
    let active = engine.cmd_set_bus_mode(0, false, false).expect("to active");
    assert_eq!(
        active.connected_at_ms,
        Some(t0),
        "mode switch must keep the connect time"
    );
    let back = engine
        .cmd_set_bus_mode(0, true, false)
        .expect("to listen-only");
    assert_eq!(back.connected_at_ms, Some(t0));

    engine.cmd_disconnect_bus(0).expect("disconnect");
    let t1 = connect(&engine);
    assert!(
        t1 > t0,
        "reconnect must restart the counter: t0={t0} t1={t1}"
    );
    engine.cmd_disconnect_bus(0).expect("disconnect");
}

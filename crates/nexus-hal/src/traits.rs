//! Two-layer Hardware Abstraction Layer traits separating device discovery (`AdapterDriver`)
//! from zero-allocation hot-path frame I/O (`CanChannel`).

use crate::dto::{AdapterCapabilitiesDto, ChannelConfigDto, DeviceDescriptorDto};
use crate::error::AdapterError;
use nexus_core::RawCanFrame;
use serde::{Deserialize, Serialize};

/// Type alias for [`AdapterCapabilitiesDto`] on HAL traits.
pub type AdapterCapabilities = AdapterCapabilitiesDto;

/// Type alias for [`DeviceDescriptorDto`] on HAL traits.
pub type DeviceDescriptor = DeviceDescriptorDto;

/// Type alias for [`ChannelConfigDto`] on HAL traits.
pub type ChannelConfig = ChannelConfigDto;

/// Hardware acceptance filter rule (`(arb_id & mask) == (id & mask)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanFilter {
    pub id: u32,
    pub mask: u32,
    /// `Some(true)` matches Extended-only, `Some(false)` matches Standard-only, `None` matches either.
    pub extended: Option<bool>,
}

/// ISO 11898-1 CAN controller error confinement state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BusState {
    Active,
    Warning,
    Passive,
    BusOff,
    Disconnected,
}

impl BusState {
    /// Returns the exact camelCase string expected by [`crate::dto::BusHealthDto`].
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Warning => "warning",
            Self::Passive => "passive",
            Self::BusOff => "busOff",
            Self::Disconnected => "disconnected",
        }
    }

    /// Encodes as `u8` for lock-free atomic sharing between bus I/O thread and 60Hz aggregator.
    #[inline]
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Active => 0,
            Self::Warning => 1,
            Self::Passive => 2,
            Self::BusOff => 3,
            Self::Disconnected => 4,
        }
    }

    /// Decodes from `u8` atomic representation.
    #[inline]
    pub const fn from_u8(val: u8) -> Self {
        match val {
            0 => Self::Active,
            1 => Self::Warning,
            2 => Self::Passive,
            3 => Self::BusOff,
            _ => Self::Disconnected,
        }
    }
}

/// How a requested `Listen-Only` mode is actually enforced on an open channel (D-005).
///
/// CLAUDE.md §3.4: a passive channel must not influence the bus. A software TX lock alone
/// is NOT sufficient on a physical controller, because the controller still drives the
/// ACK slot (and error frames) for every frame it receives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListenOnlyEnforcement {
    /// The controller itself is in listen-only / silent mode (no ACK, no error frames).
    Hardware,
    /// Only NexusCAN's software TX lock is active; the physical controller may still ACK.
    SoftwareOnly,
    /// Virtual / synthetic channel (`vcan*`, `vxcan*`, `mock*`): no physical ACK exists.
    Virtual,
}

impl ListenOnlyEnforcement {
    /// Wire string used in [`crate::dto::BusHealthDto::listen_only_enforcement`].
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hardware => "hardware",
            Self::SoftwareOnly => "softwareOnly",
            Self::Virtual => "virtual",
        }
    }
}

/// Upper bound of frames a deferred-TX driver may have awaiting a verdict.
pub const MAX_DEFERRED_TX: usize = 10;

/// Outcome of a frame accepted by `send_frame_deferred` with `Some(slot)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxVerdict {
    /// `< MAX_DEFERRED_TX`
    pub slot: u8,
    /// Host monotonic time the adapter echo reached the driver.
    pub timestamp_us: u64,
    /// `None` = confirmed.
    pub failure: Option<&'static str>,
}

/// Low-overhead snapshot of CAN controller health counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BusHealthSnapshot {
    pub state: BusState,
    pub tx_error_count: u32,
    pub rx_error_count: u32,
}

/// Hardware / software TX mode a remote `nexuscan agent` reported in its HELLO
/// (contract remote-agent-hw-mode-v1 §0). Owned by the agent; the desktop only reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteAgentMode {
    /// Agent controller in normal (ACK) mode; `false` = hardware Listen-Only.
    pub hw_allow_tx: bool,
    /// Agent lets `/ws/live` clients arm TX.
    pub sw_allow_tx: bool,
}

impl Default for BusHealthSnapshot {
    fn default() -> Self {
        Self {
            state: BusState::Active,
            tx_error_count: 0,
            rx_error_count: 0,
        }
    }
}

/// Layer 1 HAL Trait: Driver-level device enumeration and channel factory.
pub trait AdapterDriver: Send + Sync {
    /// Unique machine identifier (`"mock"`, `"socketcan"`, `"gs_usb"`, `"slcan"`, `"pcan"`).
    fn driver_id(&self) -> &'static str;

    /// Human-readable driver backend title.
    fn display_name(&self) -> &'static str;

    /// Discovers all currently attached or virtual CAN channels managed by this driver.
    fn discover_devices(&self) -> Result<Vec<DeviceDescriptor>, AdapterError>;

    /// Opens a configured CAN / CAN-FD channel ready for `recv_batch` / `send_frame`.
    fn open_channel(
        &self,
        device: &DeviceDescriptor,
        config: &ChannelConfig,
    ) -> Result<Box<dyn CanChannel>, AdapterError>;
}

/// Layer 2 HAL Trait: Dedicated hot-path channel I/O owned by a single bus reader/writer thread.
pub trait CanChannel: Send {
    /// Returns the static descriptor for this open channel.
    fn descriptor(&self) -> &DeviceDescriptor;

    /// Returns hardware capabilities for this channel.
    fn capabilities(&self) -> &AdapterCapabilities;

    /// Cleanly closes the underlying adapter handle.
    fn close(&mut self) -> Result<(), AdapterError>;

    /// Reads up to `out_batch.len()` frames into a pre-allocated slice without heap allocations.
    ///
    /// Waits up to `timeout_ms` for the first frame so idle channels consume ~0% CPU and shut down
    /// cleanly within `< 25 ms`, then drains remaining queued frames non-blockingly.
    fn recv_batch(
        &mut self,
        out_batch: &mut [RawCanFrame],
        timeout_ms: u32,
    ) -> Result<usize, AdapterError>;

    /// Transmits a single CAN / CAN-FD frame onto the bus.
    ///
    /// Must return [`AdapterError::ListenOnlyMode`] if the channel was opened with `listen_only = true`.
    fn send_frame(&mut self, frame: &RawCanFrame) -> Result<(), AdapterError>;

    /// Like [`Self::send_frame`], for drivers that learn the outcome later. `Some(slot)`: the
    /// result arrives through [`Self::take_tx_verdict`]. `None`: the return value is the result.
    fn send_frame_deferred(&mut self, frame: &RawCanFrame) -> Result<Option<u8>, AdapterError> {
        self.send_frame(frame).map(|()| None)
    }

    /// `false`: no free TX slot, do not hand the channel another frame.
    fn tx_ready(&self) -> bool {
        true
    }

    /// Next deferred TX outcome. `recv_batch` stops at an adapter echo and returns the frames
    /// collected before it (possibly none), so the caller processes the batch first and then
    /// drains verdicts; this keeps bus order between confirmations and RX.
    fn take_tx_verdict(&mut self) -> Option<TxVerdict> {
        None
    }

    /// Applies hardware/kernel acceptance filters (`empty` = accept all frames).
    fn set_filters(&mut self, filters: &[CanFilter]) -> Result<(), AdapterError>;

    /// Queries the current controller error state and TEC/REC counters.
    fn health(&self) -> BusHealthSnapshot;

    /// How `Listen-Only` is enforced for this channel. Only meaningful when the channel was
    /// opened with `listen_only = true`. The conservative default is
    /// [`ListenOnlyEnforcement::SoftwareOnly`]; drivers that put the controller into a real
    /// silent mode (or are virtual) override it.
    fn listen_only_enforcement(&self) -> ListenOnlyEnforcement {
        ListenOnlyEnforcement::SoftwareOnly
    }

    /// Panic Stop hook: discards TX work queued **inside the adapter** (device-side TX queue,
    /// device-resident periodic transmit jobs) and returns the controller to listen-only where
    /// the adapter supports it. Called by the bus-io thread (the channel owner) exactly once per
    /// Panic Stop, after the software TX gate is already latched.
    ///
    /// The default is a no-op: drivers whose TX path ends at the host (`send_frame` returns once
    /// the frame left NexusCAN) have nothing to discard. Must be bounded (≤ 100 ms) and must not
    /// panic; errors are logged by the pipeline, never escalated.
    fn abort_pending_tx(&mut self) -> Result<(), AdapterError> {
        Ok(())
    }

    /// Arm Active Bus hook: called by the bus-io thread (the channel owner) when the operator
    /// arms (`true`) or when TX is disarmed / Panic-stopped / torn down (`false`). An `Err` on
    /// arm makes the arm fail (the bus stays disarmed). Disarm must not block for long and its
    /// error is only logged. Default: no adapter-side arm state (local adapters).
    fn set_tx_armed(&mut self, _armed: bool) -> Result<(), AdapterError> {
        Ok(())
    }

    /// Cumulative number of received frames the driver itself had to discard (e.g. its bounded
    /// RX overflow ring was full). Polled by the bus-io thread on its health tick and added to
    /// the pipeline's `dropped_frames`, so driver-side loss is never silent. Must not block or
    /// allocate. Default: drivers without an internal RX buffer never drop.
    fn driver_dropped_frames(&self) -> u64 {
        0
    }

    /// Human-readable summary of the bit timing the driver actually programmed (e.g. a sample
    /// point chosen by search), logged once on connect. Cold path. Default: nothing to report.
    fn bit_timing_note(&self) -> Option<String> {
        None
    }

    /// Why the channel reported [`BusState::Disconnected`] / `ChannelClosed` on its own (e.g.
    /// "WebSocket ended: …"), for the `bus.hot_unplugged` log. Read once by the bus-io thread when
    /// it gives the channel up (cold path). Default: the driver does not track a cause.
    fn disconnect_reason(&self) -> Option<String> {
        None
    }

    /// Mode last reported by a remote agent (polled on the bus-io health tick). Must not block.
    /// Default: not a remote-agent channel.
    fn remote_agent_mode(&self) -> Option<RemoteAgentMode> {
        None
    }
}

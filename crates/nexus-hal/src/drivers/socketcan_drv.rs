//! Linux Native SocketCAN (`can*`, `vcan*`, `slcan*`) CAN 2.0 & CAN-FD adapter driver.
//!
//! Strictly gated behind `#[cfg(target_os = "linux")]` so Windows and macOS builds never depend
//! on Linux kernel headers or `socketcan`/`nix` crates.

use crate::dto::{AdapterCapabilitiesDto, DeviceDescriptorDto};
use crate::error::AdapterError;
use crate::traits::{
    AdapterCapabilities, AdapterDriver, BusHealthSnapshot, BusState, CanChannel, CanFilter,
    ChannelConfig, DeviceDescriptor, ListenOnlyEnforcement,
};
use nexus_core::{
    now_monotonic_us, BusId, CanIdKey, RawCanFrame, EXT_CAN_ID_MASK, FLAG_BRS, FLAG_ERROR,
    FLAG_ESI, FLAG_EXTENDED, FLAG_FD, FLAG_RTR, STD_CAN_ID_MASK,
};
use nix::libc;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::socket::{setsockopt, sockopt};
use socketcan::nl::{CanCtrlModes, InterfaceDetails, Mtu};
use socketcan::{
    CanAnyFrame, CanCtrlMode, CanDataFrame, CanFdFrame, CanFdSocket, CanFilter as ScFilter,
    CanInterface, CanRemoteFrame, CanSocket, EmbeddedFrame, ExtendedId, Frame as ScFrameTrait, Id,
    Socket, SocketOptions, StandardId,
};
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SYS_CLASS_NET: &str = "/sys/class/net";

/// `sizeof(struct can_frame)` / `sizeof(struct canfd_frame)`: bytes one `recvmsg` returns.
const CAN_MTU: usize = std::mem::size_of::<libc::can_frame>();
const CANFD_MTU: usize = std::mem::size_of::<libc::canfd_frame>();

/// Linux `CAN_EFF_FLAG` (bit 31 of `can_id`): frame uses a 29-bit extended identifier.
const LINUX_CAN_EFF_FLAG: u32 = 0x8000_0000;

/// MED-07: maps a [`CanFilter`] to the kernel `struct can_filter` `(can_id, can_mask)` pair.
///
/// The kernel compares `CAN_EFF_FLAG` as part of the id only when it is set in the mask:
/// * `extended == Some(true)`  → EFF bit set in id and mask: 29-bit frames only.
/// * `extended == Some(false)` → EFF bit clear in id, set in mask: 11-bit frames only.
/// * `extended == None`        → EFF bit clear in the mask: matches both formats.
pub(crate) fn kernel_filter(f: &CanFilter) -> (u32, u32) {
    match f.extended {
        Some(true) => (
            (f.id & EXT_CAN_ID_MASK) | LINUX_CAN_EFF_FLAG,
            (f.mask & EXT_CAN_ID_MASK) | LINUX_CAN_EFF_FLAG,
        ),
        Some(false) => (
            f.id & STD_CAN_ID_MASK,
            (f.mask & STD_CAN_ID_MASK) | LINUX_CAN_EFF_FLAG,
        ),
        None => (f.id & EXT_CAN_ID_MASK, f.mask & EXT_CAN_ID_MASK),
    }
}
const ARPHRD_CAN: &str = "280";

/// Set to `1` to never touch the controller mode via netlink (Listen-Only then stays a
/// software-only TX lock and is reported as such). For sites where taking `canX` down for a
/// few milliseconds is not acceptable.
pub const ENV_DISABLE_HW_LISTEN_ONLY: &str = "NEXUS_SOCKETCAN_NO_HW_LISTEN_ONLY";

/// Kernel facts used to decide whether a SocketCAN netdev is virtual (`vcan` / `vxcan`).
///
/// The netlink link kind (`IFLA_INFO_KIND`) is not exposed by the `socketcan` crate's
/// `InterfaceDetails`, and querying it directly would need a new direct `neli` dependency. So
/// virtualness is derived from two facts that only a virtual CAN netdev has *together*:
/// * no `/sys/class/net/<iface>/device` link (no USB/PCI/SPI/platform parent device), and
/// * no CAN link data over netlink (`IFLA_INFO_DATA` / `IFLA_CAN_CTRLMODE`). Every kernel
///   `candev` driver (link kind `"can"`) reports a ctrlmode, `vcan` / `vxcan` never do.
///
/// `slcan` netdevs also lack a parent device, but they are `candev`s and report a ctrlmode,
/// so they are NOT virtual (their listen-only state is then decided by the ctrlmode logic).
/// The interface name is never consulted: a physical controller renamed to `vcan*` (udev rule,
/// `ip link set name`) stays physical.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IfaceKindFacts {
    /// `Some(true)` = `device` link present; `None` = unknown (interface missing, I/O error).
    has_parent_device: Option<bool>,
    /// `Some(true)` = netlink reported CAN ctrlmode data; `None` = netlink query failed.
    reports_can_ctrlmode: Option<bool>,
}

/// Pure classifier for [`IfaceKindFacts`]. Fail-safe: any unknown fact → NOT virtual, so the
/// interface goes through the hardware listen-only / fail-closed path.
const fn classify_virtual(facts: IfaceKindFacts) -> bool {
    matches!(
        facts,
        IfaceKindFacts {
            has_parent_device: Some(false),
            reports_can_ctrlmode: Some(false),
        }
    )
}

/// Reads [`IfaceKindFacts`] for `iface` (read-only sysfs + unprivileged netlink `GETLINK`).
fn iface_kind_facts(iface: &str) -> IfaceKindFacts {
    let dir = Path::new(SYS_CLASS_NET).join(iface);
    let has_parent_device = if dir.is_dir() {
        match fs::symlink_metadata(dir.join("device")) {
            Ok(_) => Some(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        }
    } else {
        None
    };
    let reports_can_ctrlmode = CanInterface::open(iface)
        .ok()
        .and_then(|nl| nl.details().ok())
        .map(|d| d.can.ctrl_mode.is_some());
    IfaceKindFacts {
        has_parent_device,
        reports_can_ctrlmode,
    }
}

/// `vcan` / `vxcan` have no physical controller (no ACK slot to suppress). Decided from kernel
/// facts, never from the name (see [`IfaceKindFacts`]); unknown → not virtual.
fn is_virtual_iface(iface: &str) -> bool {
    classify_virtual(iface_kind_facts(iface))
}

/// Outcome of trying to put a physical controller into listen-only ctrlmode (D-005).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HwListenOnlyOutcome {
    enforcement: ListenOnlyEnforcement,
    /// `true` when WE switched the controller into listen-only and must switch it back on close.
    restore_on_close: bool,
}

/// D-005: tries to put the CAN controller of `iface` into the kernel `listen-only` ctrlmode
/// (`ip link set canX type can listen-only on`) before our socket is opened.
///
/// * `vcan` / `vxcan` (by kernel facts, not by name; see [`is_virtual_iface`]) →
///   [`ListenOnlyEnforcement::Virtual`], only a read-only netlink query, no mode change.
/// * Controller already in listen-only → `Hardware` (left as is, not restored).
/// * Needs `CAP_NET_ADMIN`. The kernel refuses ctrlmode changes while the link is up
///   (`EBUSY`), so the link is taken down, reconfigured and brought up again (this resets the
///   controller and briefly interrupts other sockets on the interface).
/// * Any failure (no privilege, driver without listen-only support such as `slcan`, netlink
///   error) → `SoftwareOnly`; the link is brought back up if we took it down.
fn try_enable_hw_listen_only(iface: &str) -> HwListenOnlyOutcome {
    let software = HwListenOnlyOutcome {
        enforcement: ListenOnlyEnforcement::SoftwareOnly,
        restore_on_close: false,
    };
    if is_virtual_iface(iface) {
        return HwListenOnlyOutcome {
            enforcement: ListenOnlyEnforcement::Virtual,
            restore_on_close: false,
        };
    }
    if std::env::var(ENV_DISABLE_HW_LISTEN_ONLY).is_ok_and(|v| v.trim() == "1") {
        return software;
    }
    let Ok(nl) = CanInterface::open(iface) else {
        return software;
    };
    let Ok(details) = nl.details() else {
        return software;
    };
    let Some(modes) = details.can.ctrl_mode else {
        // No CAN link info (not a netlink-configurable CAN controller).
        return software;
    };
    if modes.has_mode(CanCtrlMode::ListenOnly) {
        return HwListenOnlyOutcome {
            enforcement: ListenOnlyEnforcement::Hardware,
            restore_on_close: false,
        };
    }

    let was_up = details.is_up;
    let applied = if nl.set_ctrlmode(CanCtrlMode::ListenOnly, true).is_ok() {
        true
    } else if was_up && nl.bring_down().is_ok() {
        let ok = nl.set_ctrlmode(CanCtrlMode::ListenOnly, true).is_ok();
        // Always try to bring the link back, whether or not the mode change worked.
        let up_ok = nl.bring_up().is_ok();
        if ok && !up_ok {
            // Leave the interface usable rather than silently half-configured.
            let _ = nl.set_ctrlmode(CanCtrlMode::ListenOnly, false);
            let _ = nl.bring_up();
            false
        } else {
            ok
        }
    } else {
        false
    };
    if !applied {
        return software;
    }
    let verified = nl
        .details()
        .ok()
        .and_then(|d| d.can.ctrl_mode)
        .is_some_and(|m: CanCtrlModes| m.has_mode(CanCtrlMode::ListenOnly));
    HwListenOnlyOutcome {
        enforcement: if verified {
            ListenOnlyEnforcement::Hardware
        } else {
            ListenOnlyEnforcement::SoftwareOnly
        },
        restore_on_close: true,
    }
}

/// Reverts [`try_enable_hw_listen_only`] (best effort, cold path on channel close).
fn restore_hw_listen_only(iface: &str) {
    let Ok(nl) = CanInterface::open(iface) else {
        return;
    };
    if nl.set_ctrlmode(CanCtrlMode::ListenOnly, false).is_ok() {
        return;
    }
    let was_up = nl.details().map(|d| d.is_up).unwrap_or(true);
    if was_up && nl.bring_down().is_ok() {
        let _ = nl.set_ctrlmode(CanCtrlMode::ListenOnly, false);
        let _ = nl.bring_up();
    }
}

/// Fail-closed gate (WP-5 `require_hardware_listen_only`), evaluated right after
/// [`try_enable_hw_listen_only`] and BEFORE any CAN socket is opened.
///
/// Returns `Err` when hardware listen-only was required but only `SoftwareOnly` could be
/// achieved; a ctrlmode change we made (applied but not verified) is reverted first. Note that
/// the failed attempt itself never leaves the controller in a different mode than we found it
/// (a link we took down to retry is brought back up).
///
/// Honest limit: if `iface` is already UP in normal mode, its controller ACKs frames on its own,
/// independent of NexusCAN (the kernel driver does that while the link is up, with or without
/// sockets). We cannot prevent that; fail-closed only guarantees NexusCAN does not run on it and
/// never presents it as passive.
fn fail_closed_gate(
    iface: &str,
    outcome: HwListenOnlyOutcome,
    required: bool,
) -> Result<(), AdapterError> {
    if !required || outcome.enforcement != ListenOnlyEnforcement::SoftwareOnly {
        return Ok(());
    }
    if outcome.restore_on_close {
        restore_hw_listen_only(iface);
    }
    let env_note = if std::env::var(ENV_DISABLE_HW_LISTEN_ONLY).is_ok_and(|v| v.trim() == "1") {
        format!(" Note: {ENV_DISABLE_HW_LISTEN_ONLY}=1 is set, which disables the netlink switch.")
    } else {
        String::new()
    };
    Err(AdapterError::hw_listen_only_unavailable(&format!(
        "SocketCAN interface '{iface}' could not be put into controller listen-only mode, so \
         it was not opened. Grant CAP_NET_ADMIN to NexusCAN (e.g. `sudo setcap \
         cap_net_admin+ep <binary>`), or configure the interface beforehand: `sudo ip link set \
         {iface} down && sudo ip link set {iface} type can listen-only on && sudo ip link set \
         {iface} up` (drivers without listen-only ctrlmode, such as slcand netdevs, cannot be \
         used fail-closed).{env_note}"
    )))
}

/// Linux SocketCAN auto-discovering hardware/virtual driver (`can*`, `vcan*`, `slcan*`).
#[derive(Clone, Copy, Debug, Default)]
pub struct SocketCanDriver;

/// Read-only settings of an active SocketCAN interface.
pub struct SocketCanLink {
    pub listen_only: Option<bool>,
    pub bitrate: Option<u32>,
    pub data_bitrate: Option<u32>,
    pub enable_fd: bool,
}

impl SocketCanDriver {
    /// Creates a new [`SocketCanDriver`].
    pub const fn new() -> Self {
        Self
    }

    /// Reads the running controller settings without changing the link.
    pub fn existing_link(iface: &str) -> Result<SocketCanLink, AdapterError> {
        let details = Self::existing_link_details(iface)?;
        Ok(SocketCanLink {
            listen_only: details
                .can
                .ctrl_mode
                .map(|mode| mode.has_mode(CanCtrlMode::ListenOnly)),
            bitrate: details
                .can
                .bit_timing
                .map(|timing| timing.bitrate)
                .filter(|&rate| rate != 0),
            data_bitrate: details
                .can
                .data_bit_timing
                .map(|timing| timing.bitrate)
                .filter(|&rate| rate != 0),
            enable_fd: details.mtu == Some(Mtu::Fd),
        })
    }

    fn existing_link_details(iface: &str) -> Result<InterfaceDetails, AdapterError> {
        let link = CanInterface::open(iface)
            .map_err(|e| AdapterError::Driver(format!("SocketCAN '{iface}': {e}")))?;
        let details = link
            .details()
            .map_err(|e| AdapterError::Driver(format!("SocketCAN '{iface}': {e}")))?;
        if !details.is_up {
            return Err(AdapterError::Driver(format!(
                "SocketCAN interface '{iface}' is down. Start the preconfigured interface before starting the agent."
            )));
        }
        Ok(details)
    }
}

fn attached_listen_only(
    iface: &str,
    details: &InterfaceDetails,
    required: bool,
) -> Result<HwListenOnlyOutcome, AdapterError> {
    let enforcement = if details
        .can
        .ctrl_mode
        .is_some_and(|mode| mode.has_mode(CanCtrlMode::ListenOnly))
    {
        ListenOnlyEnforcement::Hardware
    } else if is_virtual_iface(iface) {
        ListenOnlyEnforcement::Virtual
    } else if required {
        return Err(AdapterError::hw_listen_only_unavailable(&format!(
            "SocketCAN interface '{iface}' must already be in hardware Listen-Only mode."
        )));
    } else {
        ListenOnlyEnforcement::SoftwareOnly
    };
    Ok(HwListenOnlyOutcome {
        enforcement,
        restore_on_close: false,
    })
}

impl AdapterDriver for SocketCanDriver {
    fn driver_id(&self) -> &'static str {
        "socketcan"
    }

    fn display_name(&self) -> &'static str {
        "Linux Native SocketCAN (Classical CAN & CAN-FD)"
    }

    fn discover_devices(&self) -> Result<Vec<DeviceDescriptor>, AdapterError> {
        let net_dir = Path::new(SYS_CLASS_NET);
        let entries = match fs::read_dir(net_dir) {
            Ok(rd) => rd,
            Err(_) => return Ok(Vec::new()),
        };

        let mut devices = Vec::new();
        for entry in entries.flatten() {
            let iface = entry.file_name().to_string_lossy().to_string();
            let iface_path = entry.path();

            let dev_type = match fs::read_to_string(iface_path.join("type")) {
                Ok(s) => s,
                Err(_) => continue,
            };
            if dev_type.trim() != ARPHRD_CAN {
                continue;
            }

            let mtu: u32 = fs::read_to_string(iface_path.join("mtu"))
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(16);
            let operstate = fs::read_to_string(iface_path.join("operstate"))
                .ok()
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_else(|| "unknown".to_string());

            let supports_fd = mtu >= 72;
            let is_virtual = is_virtual_iface(&iface);
            let mode_tag = if supports_fd {
                "CAN-FD"
            } else {
                "Classical CAN"
            };

            devices.push(DeviceDescriptorDto {
                device_id: format!("socketcan:{iface}"),
                driver_id: "socketcan".to_string(),
                channel_name: iface.clone(),
                display_name: format!("{iface} — SocketCAN {mode_tag} ({operstate})"),
                capabilities: AdapterCapabilitiesDto {
                    supports_fd,
                    supports_listen_only: true,
                    supports_hw_timestamps: false,
                    max_bitrate: if supports_fd { 8_000_000 } else { 1_000_000 },
                    is_virtual,
                },
            });
        }

        devices.sort_by(|a, b| a.channel_name.cmp(&b.channel_name));
        Ok(devices)
    }

    fn open_channel(
        &self,
        device: &DeviceDescriptor,
        config: &ChannelConfig,
    ) -> Result<Box<dyn CanChannel>, AdapterError> {
        let iface = &device.channel_name;
        let (want_fd, listen_only, hw_listen_only) = if config.socketcan_attach_only {
            let details = Self::existing_link_details(iface)?;
            let outcome =
                attached_listen_only(iface, &details, config.requires_hardware_listen_only())?;
            (
                details.mtu == Some(Mtu::Fd) && config.enable_fd,
                config.listen_only || outcome.enforcement == ListenOnlyEnforcement::Hardware,
                Some(outcome),
            )
        } else {
            let outcome = if config.listen_only {
                let outcome = try_enable_hw_listen_only(iface);
                fail_closed_gate(iface, outcome, config.require_hardware_listen_only)?;
                Some(outcome)
            } else {
                None
            };
            (
                device.capabilities.supports_fd && config.enable_fd,
                config.listen_only,
                outcome,
            )
        };

        let inner = if want_fd {
            match CanFdSocket::open(iface) {
                Ok(sock) => {
                    sock.set_nonblocking(true)?;
                    // Kernel RX timestamp; on failure frames fall back to read time.
                    let _ = setsockopt(&sock, sockopt::ReceiveTimestampns, &true);
                    let _ = sock.set_error_filter_accept_all();
                    SocketHandle::Fd(sock)
                }
                Err(_) => {
                    let sock = CanSocket::open(iface)?;
                    sock.set_nonblocking(true)?;
                    // Kernel RX timestamp; on failure frames fall back to read time.
                    let _ = setsockopt(&sock, sockopt::ReceiveTimestampns, &true);
                    let _ = sock.set_error_filter_accept_all();
                    SocketHandle::Classical(sock)
                }
            }
        } else {
            let sock = CanSocket::open(iface)?;
            sock.set_nonblocking(true)?;
            // Kernel RX timestamp; on failure frames fall back to read time.
            let _ = setsockopt(&sock, sockopt::ReceiveTimestampns, &true);
            let _ = sock.set_error_filter_accept_all();
            SocketHandle::Classical(sock)
        };

        Ok(Box::new(SocketCanChannel {
            descriptor: device.clone(),
            bus_id: config.bus_id,
            listen_only,
            listen_only_enforcement: hw_listen_only
                .map_or(ListenOnlyEnforcement::SoftwareOnly, |o| o.enforcement),
            restore_hw_listen_only: hw_listen_only.is_some_and(|o| o.restore_on_close),
            closed: false,
            bus_state: BusState::Active,
            rx_error_count: 0,
            tx_error_count: 0,
            socket: Some(inner),
            ts_seen: false,
            frames_without_ts: 0,
        }))
    }
}

enum SocketHandle {
    Classical(CanSocket),
    Fd(CanFdSocket),
}

impl SocketHandle {
    fn as_borrowed_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Classical(s) => s.as_fd(),
            Self::Fd(s) => s.as_fd(),
        }
    }
}

/// Active Linux SocketCAN channel supporting `poll()` + `MSG_DONTWAIT` non-blocking burst drain.
pub struct SocketCanChannel {
    descriptor: DeviceDescriptor,
    bus_id: BusId,
    listen_only: bool,
    listen_only_enforcement: ListenOnlyEnforcement,
    /// We switched the controller into listen-only ctrlmode and must revert it on close.
    restore_hw_listen_only: bool,
    closed: bool,
    bus_state: BusState,
    rx_error_count: u32,
    tx_error_count: u32,
    socket: Option<SocketHandle>,
    /// A kernel RX timestamp cmsg has been seen on this socket.
    ts_seen: bool,
    /// Frames stamped with read time because no timestamp cmsg arrived.
    frames_without_ts: u32,
}

impl Drop for SocketCanChannel {
    fn drop(&mut self) {
        self.socket = None;
        self.revert_hw_listen_only();
    }
}

impl SocketCanChannel {
    fn revert_hw_listen_only(&mut self) {
        if std::mem::take(&mut self.restore_hw_listen_only) {
            restore_hw_listen_only(&self.descriptor.channel_name);
        }
    }

    #[inline]
    fn apply_error_frame_health(&mut self, raw: &RawCanFrame) {
        let (maybe_state, maybe_cnt) =
            crate::error_frame::extract_bus_health_from_error_frame(raw.arb_id, raw.payload());
        if let Some((tec, rec)) = maybe_cnt {
            self.tx_error_count = tec;
            self.rx_error_count = rec;
        } else {
            self.rx_error_count = self.rx_error_count.saturating_add(1);
        }
        if let Some(st) = maybe_state {
            self.bus_state = st;
        }
    }

    #[inline]
    fn mark_disconnected(&mut self) -> AdapterError {
        self.closed = true;
        self.socket = None;
        self.bus_state = BusState::Disconnected;
        self.revert_hw_listen_only();
        AdapterError::ChannelClosed
    }

    fn read_one_nonblocking(&mut self) -> Result<Option<RawCanFrame>, AdapterError> {
        let sock = self.socket.as_ref().ok_or(AdapterError::ChannelClosed)?;
        let fd = sock.as_borrowed_fd().as_raw_fd();
        let mut buf = [0u8; CANFD_MTU];

        let read_res = recv_frame_with_ts(fd, &mut buf).map(|(n, kernel_rt_us)| {
            let timestamp_us = match kernel_rt_us {
                Some(rt) => {
                    self.ts_seen = true;
                    realtime_to_monotonic_us(
                        rt,
                        duration_us(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()),
                        now_monotonic_us(),
                    )
                }
                None => {
                    self.frames_without_ts = self.frames_without_ts.saturating_add(1);
                    if !self.ts_seen && self.frames_without_ts == TS_MISSING_WARN_AFTER {
                        eprintln!(
                            "WARNING: nexus-hal: SocketCAN {}: no kernel RX timestamp after {} frames; using read time (cycle times will be wrong under load)",
                            self.descriptor.channel_name, TS_MISSING_WARN_AFTER
                        );
                    }
                    now_monotonic_us()
                }
            };
            (n, timestamp_us)
        });

        let read_res = read_res.and_then(|(n, ts)| {
            decode_frame_bytes(&buf[..n], self.bus_id, ts).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected CAN frame size {n}"),
                )
            })
        });

        match read_res {
            Ok(raw) => {
                if raw.is_error() {
                    self.apply_error_frame_health(&raw);
                }
                Ok(Some(raw))
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => Ok(None),
            Err(err) if is_fatal_socketcan_disconnect(&err) => Err(self.mark_disconnected()),
            Err(err) => Err(AdapterError::Io(err)),
        }
    }
}

/// `SO_TIMESTAMPNS_OLD` / `SO_TIMESTAMPNS_NEW` cmsg types (asm-generic: arm, x86, aarch64,
/// riscv). mips/sparc/parisc use different values and are not supported targets.
const SO_TIMESTAMPNS_OLD: libc::c_int = 35;
const SO_TIMESTAMPNS_NEW: libc::c_int = 64;
/// Frames read without any kernel timestamp before the one-time degradation warning.
const TS_MISSING_WARN_AFTER: u32 = 64;

/// Aligned fixed ancillary buffer: room for one 16-byte timestamp cmsg on every target, plus slack.
#[repr(C, align(8))]
struct CmsgBuf([u8; 64]);

/// `recvmsg` one frame into `buf` (stack only, no allocation). Returns bytes read and the kernel
/// `CLOCK_REALTIME` RX timestamp in µs, if a timestamp cmsg arrived.
#[allow(unsafe_code)]
fn recv_frame_with_ts(
    fd: std::os::fd::RawFd,
    buf: &mut [u8; CANFD_MTU],
) -> io::Result<(usize, Option<u64>)> {
    let mut cmsg = CmsgBuf([0; 64]);
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: msghdr is plain C data (zero is valid); iov/cmsg point to live stack buffers of the
    // stated lengths for the duration of the call; fd is borrowed from the open socket.
    let (n, mhdr) = unsafe {
        let mut mhdr: libc::msghdr = std::mem::zeroed();
        mhdr.msg_iov = &mut iov;
        mhdr.msg_iovlen = 1;
        mhdr.msg_control = cmsg.0.as_mut_ptr().cast();
        mhdr.msg_controllen = cmsg.0.len() as _;
        (libc::recvmsg(fd, &mut mhdr, libc::MSG_DONTWAIT), mhdr)
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if mhdr.msg_flags & libc::MSG_CTRUNC != 0 {
        return Ok((n as usize, None));
    }
    // SAFETY: mhdr was filled by the kernel and its control area still points into `cmsg`.
    Ok((n as usize, unsafe { parse_rx_timestamp_us(&mhdr) }))
}

/// Walks the cmsgs of `mhdr` and returns the first `SO_TIMESTAMPNS_{OLD,NEW}` timestamp in µs.
/// The payload layout is chosen by its size: OLD = native `{long, long}`, NEW = `{i64, i64}`.
///
/// # Safety
/// `mhdr.msg_control` must point to `mhdr.msg_controllen` readable bytes of valid cmsgs.
#[allow(unsafe_code, clippy::unnecessary_cast, clippy::useless_conversion)] // cmsg_len / c_long widths differ per target
unsafe fn parse_rx_timestamp_us(mhdr: &libc::msghdr) -> Option<u64> {
    const LONG: usize = std::mem::size_of::<libc::c_long>();
    // SAFETY: caller guarantees the control buffer; CMSG_* macros bounds-check against it.
    unsafe {
        let hdr_len = libc::CMSG_LEN(0) as usize;
        let mut c = libc::CMSG_FIRSTHDR(mhdr);
        while !c.is_null() {
            let h = std::ptr::read_unaligned(c);
            let payload_len = (h.cmsg_len as usize).saturating_sub(hdr_len);
            let data = libc::CMSG_DATA(c);
            if h.cmsg_level == libc::SOL_SOCKET {
                let ts = match (h.cmsg_type, payload_len) {
                    (SO_TIMESTAMPNS_NEW, 16) => Some((
                        std::ptr::read_unaligned(data.cast::<i64>()),
                        std::ptr::read_unaligned(data.add(8).cast::<i64>()),
                    )),
                    (SO_TIMESTAMPNS_OLD, l) if l == 2 * LONG => Some((
                        i64::from(std::ptr::read_unaligned(data.cast::<libc::c_long>())),
                        i64::from(std::ptr::read_unaligned(
                            data.add(LONG).cast::<libc::c_long>(),
                        )),
                    )),
                    _ => None,
                };
                if let Some((sec, nsec)) = ts {
                    let (sec, nsec) = (u64::try_from(sec).ok()?, u64::try_from(nsec).ok()?);
                    return Some(sec.saturating_mul(1_000_000).saturating_add(nsec / 1_000));
                }
            }
            c = libc::CMSG_NXTHDR(mhdr, c);
        }
    }
    None
}

#[inline]
fn duration_us(d: Duration) -> u64 {
    d.as_micros().min(u128::from(u64::MAX)) as u64
}

/// Maps a kernel `CLOCK_REALTIME` RX timestamp into the `now_monotonic_us()` domain by its age.
/// Saturating: a future kernel timestamp (clock step) maps to `mono_now`, never below zero.
#[inline]
fn realtime_to_monotonic_us(kernel_rt_us: u64, rt_now_us: u64, mono_now_us: u64) -> u64 {
    mono_now_us.saturating_sub(rt_now_us.saturating_sub(kernel_rt_us))
}

/// Decodes the raw `can_frame` (16 B) / `canfd_frame` (72 B) bytes read by `recvmsg`.
/// Returns `None` for any other size.
#[inline]
fn decode_frame_bytes(bytes: &[u8], bus_id: BusId, timestamp_us: u64) -> Option<RawCanFrame> {
    if bytes.len() != CAN_MTU && bytes.len() != CANFD_MTU {
        return None;
    }
    let can_id = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if bytes.len() == CAN_MTU {
        let mut f = socketcan::frame::can_frame_default();
        f.can_id = can_id;
        f.can_dlc = bytes[4].min(8);
        f.data.copy_from_slice(&bytes[8..CAN_MTU]);
        Some(convert_classical_frame(
            socketcan::CanFrame::from(f),
            bus_id,
            timestamp_us,
        ))
    } else {
        let mut f = socketcan::frame::canfd_frame_default();
        f.can_id = can_id;
        f.len = bytes[4].min(64);
        f.flags = bytes[5];
        f.data.copy_from_slice(&bytes[8..CANFD_MTU]);
        Some(convert_any_frame(
            CanAnyFrame::from(f),
            bus_id,
            timestamp_us,
        ))
    }
}

impl CanChannel for SocketCanChannel {
    fn descriptor(&self) -> &DeviceDescriptor {
        &self.descriptor
    }

    fn capabilities(&self) -> &AdapterCapabilities {
        &self.descriptor.capabilities
    }

    fn close(&mut self) -> Result<(), AdapterError> {
        self.closed = true;
        self.socket = None;
        self.revert_hw_listen_only();
        Ok(())
    }

    fn listen_only_enforcement(&self) -> ListenOnlyEnforcement {
        self.listen_only_enforcement
    }

    fn set_tx_armed(&mut self, armed: bool) -> Result<(), AdapterError> {
        if armed && self.listen_only {
            return Err(AdapterError::ListenOnlyMode);
        }
        Ok(())
    }

    fn recv_batch(
        &mut self,
        out_batch: &mut [RawCanFrame],
        timeout_ms: u32,
    ) -> Result<usize, AdapterError> {
        if self.closed || self.socket.is_none() {
            return Err(AdapterError::ChannelClosed);
        }
        if out_batch.is_empty() {
            return Ok(0);
        }

        let mut count = 0usize;

        // Fast-path: attempt immediate non-blocking read before invoking poll()
        if let Some(first) = self.read_one_nonblocking()? {
            out_batch[0] = first;
            count = 1;
        } else if timeout_ms > 0 {
            let poll_res = {
                let sock = self.socket.as_ref().ok_or(AdapterError::ChannelClosed)?;
                let mut fds = [PollFd::new(sock.as_borrowed_fd(), PollFlags::POLLIN)];
                let poll_timeout = PollTimeout::try_from(timeout_ms).unwrap_or(PollTimeout::MAX);
                poll(&mut fds, poll_timeout)
            };
            let poll_ready = match poll_res {
                Ok(n) => n > 0,
                Err(nix::errno::Errno::EINTR) => false,
                Err(errno) if is_fatal_socketcan_errno(errno) => {
                    return Err(self.mark_disconnected());
                }
                Err(errno) => return Err(AdapterError::Io(io::Error::from(errno))),
            };
            if !poll_ready {
                return Ok(0);
            }
        } else {
            return Ok(0);
        }

        // Burst-drain remaining ready frames from kernel socket buffer up to out_batch.len()
        while count < out_batch.len() {
            match self.read_one_nonblocking()? {
                Some(frame) => {
                    out_batch[count] = frame;
                    count += 1;
                }
                None => break,
            }
        }

        Ok(count)
    }

    fn send_frame(&mut self, frame: &RawCanFrame) -> Result<(), AdapterError> {
        if self.closed {
            return Err(AdapterError::ChannelClosed);
        }
        if self.listen_only {
            return Err(AdapterError::ListenOnlyMode);
        }

        let id = make_socketcan_id(frame.can_id_key())?;
        let payload = frame.payload();
        let sock = self.socket.as_ref().ok_or(AdapterError::ChannelClosed)?;

        match sock {
            SocketHandle::Classical(s) => {
                if frame.is_fd() {
                    return Err(AdapterError::UnsupportedCapability(
                        "Cannot transmit CAN-FD frame on Classical SocketCAN socket".to_string(),
                    ));
                }
                if frame.is_rtr() {
                    let rtr = CanRemoteFrame::new_remote(id, usize::from(frame.dlc.min(8)))
                        .ok_or_else(|| {
                            AdapterError::Driver("Invalid Classical CAN RTR DLC".to_string())
                        })?;
                    s.write_frame(&rtr).map_err(|e| {
                        self.tx_error_count = self.tx_error_count.saturating_add(1);
                        AdapterError::Io(e)
                    })?;
                } else {
                    let df = CanDataFrame::new(id, payload).ok_or_else(|| {
                        AdapterError::Driver("Invalid Classical CAN payload length".to_string())
                    })?;
                    s.write_frame(&df).map_err(|e| {
                        self.tx_error_count = self.tx_error_count.saturating_add(1);
                        AdapterError::Io(e)
                    })?;
                }
            }
            SocketHandle::Fd(s) => {
                if frame.is_fd() {
                    let mut fd_frame = CanFdFrame::new(id, payload).ok_or_else(|| {
                        AdapterError::Driver("Invalid CAN-FD payload length".to_string())
                    })?;
                    fd_frame.set_brs(frame.is_brs());
                    fd_frame.set_esi(frame.is_esi());
                    s.write_frame(&fd_frame).map_err(|e| {
                        self.tx_error_count = self.tx_error_count.saturating_add(1);
                        AdapterError::Io(e)
                    })?;
                } else if frame.is_rtr() {
                    let rtr = CanRemoteFrame::new_remote(id, usize::from(frame.dlc.min(8)))
                        .ok_or_else(|| {
                            AdapterError::Driver("Invalid Classical CAN RTR DLC".to_string())
                        })?;
                    s.write_frame(&rtr).map_err(|e| {
                        self.tx_error_count = self.tx_error_count.saturating_add(1);
                        AdapterError::Io(e)
                    })?;
                } else {
                    let df = CanDataFrame::new(id, payload).ok_or_else(|| {
                        AdapterError::Driver("Invalid Classical CAN payload length".to_string())
                    })?;
                    s.write_frame(&df).map_err(|e| {
                        self.tx_error_count = self.tx_error_count.saturating_add(1);
                        AdapterError::Io(e)
                    })?;
                }
            }
        }

        Ok(())
    }

    fn set_filters(&mut self, filters: &[CanFilter]) -> Result<(), AdapterError> {
        let sock = self.socket.as_ref().ok_or(AdapterError::ChannelClosed)?;
        if filters.is_empty() {
            match sock {
                SocketHandle::Classical(s) => s.set_filter_accept_all()?,
                SocketHandle::Fd(s) => s.set_filter_accept_all()?,
            }
            return Ok(());
        }

        let sc_filters: Vec<ScFilter> = filters
            .iter()
            .map(|f| {
                let (id, mask) = kernel_filter(f);
                ScFilter::new(id, mask)
            })
            .collect();
        match sock {
            SocketHandle::Classical(s) => s.set_filters(&sc_filters)?,
            SocketHandle::Fd(s) => s.set_filters(&sc_filters)?,
        }
        Ok(())
    }

    fn health(&self) -> BusHealthSnapshot {
        if self.closed || self.socket.is_none() {
            return BusHealthSnapshot {
                state: BusState::Disconnected,
                tx_error_count: self.tx_error_count,
                rx_error_count: self.rx_error_count,
            };
        }

        let oper_path = Path::new(SYS_CLASS_NET)
            .join(&self.descriptor.channel_name)
            .join("operstate");
        let state = match fs::read_to_string(oper_path) {
            Ok(oper) if oper.trim().eq_ignore_ascii_case("down") => BusState::Disconnected,
            Ok(_) => self.bus_state,
            Err(_) => BusState::Disconnected,
        };

        BusHealthSnapshot {
            state,
            tx_error_count: self.tx_error_count,
            rx_error_count: self.rx_error_count,
        }
    }
}

#[inline]
fn is_fatal_socketcan_errno(errno: nix::errno::Errno) -> bool {
    matches!(
        errno,
        nix::errno::Errno::ENODEV
            | nix::errno::Errno::ENXIO
            | nix::errno::Errno::EIO
            | nix::errno::Errno::EBADF
            | nix::errno::Errno::ENETDOWN
            | nix::errno::Errno::ESHUTDOWN
    )
}

#[inline]
fn is_fatal_socketcan_disconnect(err: &io::Error) -> bool {
    if matches!(
        err.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NotFound
    ) {
        return true;
    }
    err.raw_os_error()
        .map(nix::errno::Errno::from_raw)
        .is_some_and(is_fatal_socketcan_errno)
}

#[inline]
fn extract_clean_id_and_flag(id: Id) -> (u32, u8) {
    match id {
        Id::Standard(std_id) => (u32::from(std_id.as_raw()) & STD_CAN_ID_MASK, 0),
        Id::Extended(ext_id) => (ext_id.as_raw() & EXT_CAN_ID_MASK, FLAG_EXTENDED),
    }
}

#[inline]
fn make_socketcan_id(key: CanIdKey) -> Result<Id, AdapterError> {
    match key {
        CanIdKey::Standard(raw) => StandardId::new(raw)
            .map(Id::Standard)
            .ok_or_else(|| AdapterError::Driver(format!("Invalid 11-bit CAN ID 0x{raw:X}"))),
        CanIdKey::Extended(raw) => ExtendedId::new(raw)
            .map(Id::Extended)
            .ok_or_else(|| AdapterError::Driver(format!("Invalid 29-bit CAN ID 0x{raw:X}"))),
    }
}

#[inline]
fn convert_classical_frame(
    frame: socketcan::CanFrame,
    bus_id: BusId,
    timestamp_us: u64,
) -> RawCanFrame {
    let mut out = RawCanFrame::zeroed();
    out.timestamp_us = timestamp_us;
    out.bus_id = bus_id;

    match frame {
        socketcan::CanFrame::Data(df) => {
            let (arb_id, ext_flag) = extract_clean_id_and_flag(df.id());
            let bytes = df.data();
            let len = bytes.len().min(8);
            out.arb_id = arb_id;
            out.dlc = len as u8;
            out.flags = ext_flag;
            out.data[..len].copy_from_slice(&bytes[..len]);
        }
        socketcan::CanFrame::Remote(rf) => {
            let (arb_id, ext_flag) = extract_clean_id_and_flag(rf.id());
            out.arb_id = arb_id;
            out.dlc = (rf.dlc() as u8).min(8);
            out.flags = ext_flag | FLAG_RTR;
        }
        socketcan::CanFrame::Error(ef) => {
            out.arb_id = ef.id_word() & EXT_CAN_ID_MASK;
            let bytes = ef.data();
            let len = bytes.len().min(8);
            out.dlc = len as u8;
            out.flags = FLAG_ERROR;
            out.data[..len].copy_from_slice(&bytes[..len]);
        }
    }

    out
}

#[inline]
fn convert_any_frame(any: CanAnyFrame, bus_id: BusId, timestamp_us: u64) -> RawCanFrame {
    match any {
        CanAnyFrame::Normal(df) => {
            convert_classical_frame(socketcan::CanFrame::Data(df), bus_id, timestamp_us)
        }
        CanAnyFrame::Remote(rf) => {
            convert_classical_frame(socketcan::CanFrame::Remote(rf), bus_id, timestamp_us)
        }
        CanAnyFrame::Error(ef) => {
            convert_classical_frame(socketcan::CanFrame::Error(ef), bus_id, timestamp_us)
        }
        CanAnyFrame::Fd(fdf) => {
            let mut out = RawCanFrame::zeroed();
            out.timestamp_us = timestamp_us;
            out.bus_id = bus_id;
            let (arb_id, ext_flag) = extract_clean_id_and_flag(fdf.id());
            let bytes = fdf.data();
            let len = bytes.len().min(64);
            let mut flags = ext_flag | FLAG_FD;
            if fdf.is_brs() {
                flags |= FLAG_BRS;
            }
            if fdf.is_esi() {
                flags |= FLAG_ESI;
            }
            out.arb_id = arb_id;
            out.dlc = len as u8;
            out.flags = flags;
            out.data[..len].copy_from_slice(&bytes[..len]);
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kernel `can_filter` semantics: `(rx_id & mask) == (filter_id & mask)`.
    fn kernel_accepts(filter: (u32, u32), raw_can_id: u32) -> bool {
        (raw_can_id & filter.1) == (filter.0 & filter.1)
    }

    #[test]
    fn kernel_filter_sets_eff_flag_per_extended_selector() {
        let std_frame_0x123 = 0x123u32;
        let ext_frame_0x123 = 0x123u32 | LINUX_CAN_EFF_FLAG;

        let ext_only = kernel_filter(&CanFilter {
            id: 0x123,
            mask: 0x1FFF_FFFF,
            extended: Some(true),
        });
        assert_eq!(ext_only, (0x8000_0123, 0x9FFF_FFFF));
        assert!(kernel_accepts(ext_only, ext_frame_0x123));
        assert!(!kernel_accepts(ext_only, std_frame_0x123));

        let std_only = kernel_filter(&CanFilter {
            id: 0x123,
            mask: 0x7FF,
            extended: Some(false),
        });
        assert_eq!(std_only, (0x123, 0x8000_07FF));
        assert!(kernel_accepts(std_only, std_frame_0x123));
        assert!(!kernel_accepts(std_only, ext_frame_0x123));
        // Standard filter ids are masked to 11 bits.
        assert_eq!(
            kernel_filter(&CanFilter {
                id: 0xFFFF,
                mask: 0xFFFF,
                extended: Some(false)
            })
            .0,
            0x7FF
        );

        let both = kernel_filter(&CanFilter {
            id: 0x123,
            mask: 0x7FF,
            extended: None,
        });
        assert_eq!(both, (0x123, 0x7FF));
        assert!(kernel_accepts(both, std_frame_0x123));
        assert!(kernel_accepts(both, ext_frame_0x123));
        // Caller-supplied flag bits never leak into the kernel filter.
        assert_eq!(
            kernel_filter(&CanFilter {
                id: 0xE000_0123,
                mask: 0xFFFF_FFFF,
                extended: None
            }),
            (0x123, 0x1FFF_FFFF)
        );
    }

    #[test]
    fn virtual_classification_requires_both_kernel_facts() {
        let facts = |dev, ctrl| IfaceKindFacts {
            has_parent_device: dev,
            reports_can_ctrlmode: ctrl,
        };
        // vcan / vxcan: no parent device, no CAN link data.
        assert!(classify_virtual(facts(Some(false), Some(false))));
        // slcan: no parent device, but a candev with ctrlmode → physical path.
        assert!(!classify_virtual(facts(Some(false), Some(true))));
        // USB/PCI controller (whatever its name, e.g. renamed to `vcan0`).
        assert!(!classify_virtual(facts(Some(true), Some(true))));
        assert!(!classify_virtual(facts(Some(true), Some(false))));
        // Any unknown fact → fail-safe, not virtual.
        for f in [
            facts(None, Some(false)),
            facts(Some(false), None),
            facts(None, None),
        ] {
            assert!(!classify_virtual(f), "{f:?}");
        }
    }

    /// Names alone never make an interface virtual: missing `vcan*` / `vxcan*` names (facts
    /// unknown) go through the hardware path and degrade to `SoftwareOnly`.
    #[test]
    fn virtual_looking_names_are_not_trusted() {
        for name in ["vcan_nexus_missing", "vxcan_nexus_missing"] {
            assert!(!is_virtual_iface(name), "{name}");
            let out = try_enable_hw_listen_only(name);
            assert_eq!(out.enforcement, ListenOnlyEnforcement::SoftwareOnly);
            assert!(!out.restore_on_close);
        }
    }

    /// A real `vcan0` (when present) is classified virtual from kernel facts.
    #[test]
    fn real_vcan_is_virtual_when_present() {
        if !Path::new(SYS_CLASS_NET).join("vcan0").exists() {
            eprintln!("vcan0 not present; skipping");
            return;
        }
        let facts = iface_kind_facts("vcan0");
        assert_eq!(
            facts,
            IfaceKindFacts {
                has_parent_device: Some(false),
                reports_can_ctrlmode: Some(false),
            }
        );
        let out = try_enable_hw_listen_only("vcan0");
        assert_eq!(out.enforcement, ListenOnlyEnforcement::Virtual);
        assert!(!out.restore_on_close);
    }

    #[test]
    fn attach_only_respects_current_controller_mode_without_restoring_it() {
        let iface = "can_missing";
        let mut details = InterfaceDetails::new(1);
        details.can.ctrl_mode = Some(CanCtrlModes::from_mode(CanCtrlMode::ListenOnly, false));
        let outcome = attached_listen_only(iface, &details, false).unwrap();
        assert_eq!(outcome.enforcement, ListenOnlyEnforcement::SoftwareOnly);
        assert!(!outcome.restore_on_close);
        assert!(attached_listen_only(iface, &details, true)
            .unwrap_err()
            .is_hw_listen_only_unavailable());

        details.can.ctrl_mode = Some(CanCtrlModes::from_mode(CanCtrlMode::ListenOnly, true));
        let outcome = attached_listen_only(iface, &details, true).unwrap();
        assert_eq!(outcome.enforcement, ListenOnlyEnforcement::Hardware);
        assert!(!outcome.restore_on_close);
    }

    #[test]
    fn fail_closed_gate_only_rejects_required_software_only() {
        let sw = HwListenOnlyOutcome {
            enforcement: ListenOnlyEnforcement::SoftwareOnly,
            restore_on_close: false,
        };
        let err = fail_closed_gate("can_nexus_missing_wp5", sw, true).expect_err("must refuse");
        assert!(err.is_hw_listen_only_unavailable(), "{err}");
        assert!(err.to_string().contains("CAP_NET_ADMIN"), "{err}");
        assert!(fail_closed_gate("can_nexus_missing_wp5", sw, false).is_ok());
        for enforcement in [
            ListenOnlyEnforcement::Hardware,
            ListenOnlyEnforcement::Virtual,
        ] {
            let ok = HwListenOnlyOutcome {
                enforcement,
                restore_on_close: false,
            };
            assert!(fail_closed_gate("can_nexus_missing_wp5", ok, true).is_ok());
        }
    }

    /// The refusal happens before any socket is opened: on a missing physical interface the
    /// error is the fail-closed refusal, not the socket-open I/O error.
    #[test]
    fn open_refuses_before_socket_when_hw_listen_only_required() {
        let desc = DeviceDescriptorDto {
            device_id: "socketcan:can_nexus_missing_wp5".to_string(),
            driver_id: "socketcan".to_string(),
            channel_name: "can_nexus_missing_wp5".to_string(),
            display_name: String::new(),
            capabilities: AdapterCapabilitiesDto {
                supports_fd: false,
                supports_listen_only: true,
                supports_hw_timestamps: false,
                max_bitrate: 1_000_000,
                is_virtual: false,
            },
        };
        let cfg = ChannelConfig {
            listen_only: true,
            require_hardware_listen_only: true,
            ..ChannelConfig::default()
        };
        let err = match SocketCanDriver::new().open_channel(&desc, &cfg) {
            Ok(_) => panic!("must not open"),
            Err(e) => e,
        };
        assert!(err.is_hw_listen_only_unavailable(), "{err}");

        // Without the flag the same open proceeds to the socket (and fails there: no iface).
        let cfg = ChannelConfig {
            require_hardware_listen_only: false,
            ..cfg
        };
        let err = match SocketCanDriver::new().open_channel(&desc, &cfg) {
            Ok(_) => panic!("missing iface cannot open"),
            Err(e) => e,
        };
        assert!(!err.is_hw_listen_only_unavailable(), "{err}");
    }

    #[test]
    fn realtime_age_maps_into_monotonic_domain() {
        let mono_now = 5_000_000;
        let rt_now = 1_700_000_000_000_000;
        // Frame received 10 ms ago.
        assert_eq!(
            realtime_to_monotonic_us(rt_now - 10_000, rt_now, mono_now),
            mono_now - 10_000
        );
        // Future kernel timestamp (realtime step) clamps to now.
        assert_eq!(
            realtime_to_monotonic_us(rt_now + 1_000, rt_now, mono_now),
            mono_now
        );
        // Age larger than the monotonic origin saturates at zero.
        assert_eq!(realtime_to_monotonic_us(0, rt_now, mono_now), 0);
    }

    #[test]
    fn decodes_raw_frame_bytes_by_mtu() {
        let mut classic = [0u8; CAN_MTU];
        classic[..4].copy_from_slice(&(0x1234_5678u32 | LINUX_CAN_EFF_FLAG).to_ne_bytes());
        classic[4] = 3;
        classic[8..11].copy_from_slice(&[1, 2, 3]);
        let f = decode_frame_bytes(&classic, 2, 7).expect("classic");
        assert_eq!(
            (f.arb_id, f.dlc, f.flags, f.bus_id, f.timestamp_us),
            (0x1234_5678, 3, FLAG_EXTENDED, 2, 7)
        );
        assert_eq!(f.payload(), &[1, 2, 3]);

        let mut fd = [0u8; CANFD_MTU];
        fd[..4].copy_from_slice(&0x123u32.to_ne_bytes());
        fd[4] = 64;
        fd[5] = libc::CANFD_BRS as u8;
        fd[71] = 0xAA;
        let f = decode_frame_bytes(&fd, 0, 1).expect("fd");
        assert_eq!((f.arb_id, f.dlc, f.flags), (0x123, 64, FLAG_FD | FLAG_BRS));
        assert_eq!(f.data[63], 0xAA);

        assert!(decode_frame_bytes(&fd[..20], 0, 1).is_none());
    }

    /// Hand-built cmsg buffers for both kernel timestamp encodings.
    #[test]
    #[allow(unsafe_code)]
    fn parses_old_and_new_timestamp_cmsgs() {
        fn parse(cmsg_type: libc::c_int, payload: &[u8]) -> Option<u64> {
            let mut cmsg = CmsgBuf([0; 64]);
            // SAFETY: buffer is aligned and large enough for one cmsg with a <=16-byte payload.
            unsafe {
                let mut mhdr: libc::msghdr = std::mem::zeroed();
                mhdr.msg_control = cmsg.0.as_mut_ptr().cast();
                mhdr.msg_controllen = libc::CMSG_SPACE(payload.len() as u32) as _;
                let c = libc::CMSG_FIRSTHDR(&mhdr);
                (*c).cmsg_level = libc::SOL_SOCKET;
                (*c).cmsg_type = cmsg_type;
                (*c).cmsg_len = libc::CMSG_LEN(payload.len() as u32) as _;
                std::ptr::copy_nonoverlapping(payload.as_ptr(), libc::CMSG_DATA(c), payload.len());
                parse_rx_timestamp_us(&mhdr)
            }
        }
        let want = 1_700_000_000u64 * 1_000_000 + 123_456;
        let mut new = [0u8; 16];
        new[..8].copy_from_slice(&1_700_000_000i64.to_ne_bytes());
        new[8..].copy_from_slice(&123_456_789i64.to_ne_bytes());
        assert_eq!(parse(SO_TIMESTAMPNS_NEW, &new), Some(want));

        let sec = 1_700_000_000 as libc::c_long;
        let nsec = 123_456_789 as libc::c_long;
        let mut old = Vec::new();
        old.extend_from_slice(&sec.to_ne_bytes());
        old.extend_from_slice(&nsec.to_ne_bytes());
        assert_eq!(parse(SO_TIMESTAMPNS_OLD, &old), Some(want));

        // Wrong size for the type, or unrelated type: ignored.
        assert_eq!(parse(SO_TIMESTAMPNS_NEW, &new[..12]), None);
        assert_eq!(parse(1, &new), None);
    }

    /// Frames queued in the socket and drained in one burst keep their kernel RX spacing.
    #[test]
    fn vcan_burst_keeps_kernel_rx_spacing() {
        if !Path::new(SYS_CLASS_NET).join("vcan0").exists() {
            eprintln!("vcan0 not present; skipping");
            return;
        }
        // The monotonic epoch starts lazily at first use; age it past the burst so the
        // realtime->monotonic mapping is not clamped to 0 in a freshly started test process.
        let _ = now_monotonic_us();
        std::thread::sleep(Duration::from_millis(200));
        let desc = DeviceDescriptorDto {
            device_id: "socketcan:vcan0".to_string(),
            driver_id: "socketcan".to_string(),
            channel_name: "vcan0".to_string(),
            display_name: String::new(),
            capabilities: AdapterCapabilitiesDto {
                supports_fd: false,
                supports_listen_only: true,
                supports_hw_timestamps: false,
                max_bitrate: 1_000_000,
                is_virtual: true,
            },
        };
        let cfg = ChannelConfig {
            listen_only: false,
            ..ChannelConfig::default()
        };
        let mut ch = SocketCanDriver::new()
            .open_channel(&desc, &cfg)
            .expect("open vcan0");
        let tx = CanSocket::open("vcan0").expect("tx socket");
        let id = StandardId::new(0x5A5).expect("id");
        // Warm-up frame (different ID, filtered out below): the kernel arms RX timestamping via a
        // deferred static key, so the first skb after SO_TIMESTAMPNS may be stamped at recv time.
        let warm = CanDataFrame::new(StandardId::new(0x111).expect("id"), &[0]).expect("frame");
        tx.write_frame(&warm).expect("write");
        std::thread::sleep(Duration::from_millis(20));
        for i in 0..3u8 {
            let frame = CanDataFrame::new(id, &[i]).expect("frame");
            tx.write_frame(&frame).expect("write");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(50));

        let mut batch = [RawCanFrame::zeroed(); 16];
        let n = ch.recv_batch(&mut batch, 10).expect("recv");
        let ours: Vec<u64> = batch[..n]
            .iter()
            .filter(|f| f.arb_id == 0x5A5)
            .map(|f| f.timestamp_us)
            .collect();
        assert_eq!(ours.len(), 3, "got {n} frames");
        for w in ours.windows(2) {
            let dt = w[1].saturating_sub(w[0]);
            assert!(
                (7_000..=13_000).contains(&dt),
                "delta {dt} us, expected ~10 ms; ts={ours:?} mono_now={} rt_now={}",
                now_monotonic_us(),
                duration_us(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                )
            );
        }
    }

    #[test]
    fn missing_interface_degrades_to_software_only() {
        let out = try_enable_hw_listen_only("can_nexus_missing_d005");
        assert_eq!(out.enforcement, ListenOnlyEnforcement::SoftwareOnly);
        assert!(!out.restore_on_close);
    }
}

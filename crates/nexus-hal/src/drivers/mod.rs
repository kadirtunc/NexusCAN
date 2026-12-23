//! Built-in cross-platform and OS-native CAN / CAN-FD adapter drivers.

pub mod cansub_drv;
pub mod gs_usb_drv;
pub mod mock_drv;
pub mod pcan_drv;
pub mod probe;
pub mod remote_drv;
mod remote_wire;
pub mod slcan_drv;
#[cfg(target_os = "linux")]
pub mod socketcan_drv;

#[cfg(target_os = "macos")]
pub mod kvaser_usb_drv;

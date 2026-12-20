//! The JTAG side of an Espressif chip's built-in USB-Serial-JTAG controller: its command protocol, and a
//! JTAG adapter over it for [`lamella_jtag`].
//!
//! The controller is a USB full-speed composite device: a CDC-ACM serial port, and a vendor-specific
//! interface whose JTAG command processor drives the chip's internal TAP. Commands go to that
//! interface's bulk OUT endpoint as nibbles, two to a byte; captured TDO bits come back on its bulk IN
//! endpoint; a few slower operations are control requests. The protocol is the ESP32-C6 Technical
//! Reference Manual's (version 1.2), sections 32.3.3 to 32.3.6. [`command`] encodes and decodes it,
//! [`control`] holds the control requests, and [`EspUsbJtag`] is the adapter over a [`Link`]; the
//! `usbbulk` feature adds the USB link itself. [`chip`] names the chip behind the controller from
//! its JTAG chain and its identity eFuses. [`flash`] reaches the SPI flash beside the chip from a
//! routine run in its RAM, and [`watchdog`] stops the watchdogs that would reset the chip while
//! its hart is halted.

#![forbid(unsafe_code)]

mod adapter;
pub mod chip;
pub mod command;
pub mod control;
pub mod flash;
pub mod watchdog;
#[cfg(feature = "usbbulk")]
pub mod usb;

pub use adapter::{EspUsbJtag, Link, LinkError};

/// Espressif's USB vendor id and the USB-Serial-JTAG controller's product id, from the chip table.
pub use lamella_esp_chip::{ESPRESSIF_VID, USB_SERIAL_JTAG_PID};

/// The JTAG interface's `bInterfaceClass`: vendor-specific.
pub const JTAG_INTERFACE_CLASS: u8 = 0xFF;
/// The JTAG interface's `bInterfaceSubClass`.
pub const JTAG_INTERFACE_SUBCLASS: u8 = 0xFF;
/// The JTAG interface's `bInterfaceProtocol`.
pub const JTAG_INTERFACE_PROTOCOL: u8 = 0x01;

#[cfg(test)]
mod tests;

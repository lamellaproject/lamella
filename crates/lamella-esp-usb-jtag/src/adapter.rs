//! The JTAG adapter: [`lamella_jtag::JtagAdapter`] over the JTAG interface's endpoints and control
//! requests, reached through a [`Link`].

use crate::command::{CAPTURE_BUFFER_BITS, CommandStream};
use crate::control::{
    CAPABILITIES_DESCRIPTOR, CAPABILITIES_REQUEST_LENGTH, Capabilities, IoLines, VEND_JTAG_GETTDO, VEND_JTAG_SETDIV,
    VEND_JTAG_SETIO, parse_capabilities,
};
use core::fmt;
use lamella_jtag::{Bits, JtagAdapter, JtagError};

/// The JTAG interface's transfers: its bulk OUT endpoint for commands, its bulk IN endpoint for
/// captured bits, and the device's control pipe. A USB device implements it (with the `usbbulk`
/// feature); a model of the command processor implements it in tests.
pub trait Link {
    /// Sends one transfer of command bytes to the OUT endpoint.
    fn write_commands(&mut self, bytes: &[u8]) -> Result<(), LinkError>;

    /// Receives one transfer of captured bytes from the IN endpoint into `buffer`, returning how many
    /// bytes it held: zero for a zero-length packet.
    fn read_captures(&mut self, buffer: &mut [u8]) -> Result<usize, LinkError>;

    /// Sends a vendor request to the device with no data stage, `wIndex` the JTAG interface.
    fn vendor_out(&mut self, request: u8, value: u16) -> Result<(), LinkError>;

    /// Sends a vendor request to the device with a data stage into `buffer`, `wIndex` the JTAG
    /// interface, returning how many bytes came back.
    fn vendor_in(&mut self, request: u8, value: u16, buffer: &mut [u8]) -> Result<usize, LinkError>;

    /// Sends the standard `GET_DESCRIPTOR` request to the device with `wValue` at `value` and `wIndex`
    /// 0, returning how many bytes came back into `buffer`.
    fn get_descriptor(&mut self, value: u16, buffer: &mut [u8]) -> Result<usize, LinkError>;
}

/// A failure of a [`Link`]: what the transport said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkError(pub String);

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LinkError {}

/// How many zero-length or short reads in a row an execute tolerates before it gives up on the
/// captured bits it is waiting for.
const READ_ATTEMPTS: usize = 64;

/// The JTAG adapter of an Espressif chip's USB-Serial-JTAG controller.
///
/// Clocks queue in a [`CommandStream`]; [`JtagAdapter::execute`] sends it as transfers that each
/// capture at most half the response capture unit's buffering, reading each transfer's captured bits
/// back before sending the next, so the command stream never pauses for want of a read.
pub struct EspUsbJtag<L: Link> {
    link: L,
    stream: CommandStream,
    max_capture_bits: usize,
}

impl<L: Link> EspUsbJtag<L> {
    /// An adapter over `link`.
    pub fn new(link: L) -> Self {
        Self { link, stream: CommandStream::new(), max_capture_bits: CAPTURE_BUFFER_BITS / 2 }
    }

    /// The link, for what only it offers.
    pub fn link_mut(&mut self) -> &mut L {
        &mut self.link
    }

    /// Reads the JTAG capabilities descriptor.
    ///
    /// # Errors
    /// [`JtagError::Adapter`] when the request failed or the descriptor did not read.
    pub fn capabilities(&mut self) -> Result<Capabilities, JtagError> {
        let mut buffer = [0u8; CAPABILITIES_REQUEST_LENGTH];
        let count = self.link.get_descriptor(CAPABILITIES_DESCRIPTOR, &mut buffer).map_err(adapter_error)?;
        parse_capabilities(&buffer[..count]).map_err(|error| JtagError::Adapter(error.to_string()))
    }

    /// Sets the TCK divider with `VEND_JTAG_SETDIV`.
    ///
    /// # Errors
    /// [`JtagError::Adapter`] when the request failed.
    pub fn set_divider(&mut self, divider: u16) -> Result<(), JtagError> {
        self.link.vendor_out(VEND_JTAG_SETDIV, divider).map_err(adapter_error)
    }

    /// Drives the lines directly with `VEND_JTAG_SETIO`, around the command processor.
    ///
    /// # Errors
    /// [`JtagError::Adapter`] when the request failed.
    pub fn set_lines(&mut self, lines: IoLines) -> Result<(), JtagError> {
        self.link.vendor_out(VEND_JTAG_SETIO, lines.value()).map_err(adapter_error)
    }

    /// Reads TDO directly with `VEND_JTAG_GETTDO`, around the response capture unit.
    ///
    /// # Errors
    /// [`JtagError::Adapter`] when the request failed or returned no byte.
    pub fn read_tdo(&mut self) -> Result<bool, JtagError> {
        let mut byte = [0u8; 1];
        let count = self.link.vendor_in(VEND_JTAG_GETTDO, 0, &mut byte).map_err(adapter_error)?;
        if count == 0 {
            return Err(JtagError::Adapter(String::from("VEND_JTAG_GETTDO returned no byte")));
        }
        Ok(byte[0] & 1 == 1)
    }

    /// Queues a command setting the SRST line, which resets the chip's digital system while high but
    /// not the USB-Serial-JTAG controller itself.
    pub fn system_reset(&mut self, asserted: bool) {
        self.stream.system_reset(asserted);
    }
}

impl<L: Link> JtagAdapter for EspUsbJtag<L> {
    fn clock(&mut self, tms: bool, tdi: bool, capture: bool, count: u32) {
        self.stream.clock(tms, tdi, capture, count);
    }

    fn execute(&mut self, tdo: &mut Bits) -> Result<(), JtagError> {
        let stream = std::mem::take(&mut self.stream);
        let mut response = Vec::new();
        let mut packet = [0u8; 64];
        for transfer in stream.into_transfers(self.max_capture_bits) {
            self.link.write_commands(&transfer.bytes).map_err(adapter_error)?;
            let expected = transfer.response_len();
            response.clear();
            let mut idle_reads = 0;
            while response.len() < expected {
                let count = self.link.read_captures(&mut packet).map_err(adapter_error)?;
                if count == 0 {
                    idle_reads += 1;
                    if idle_reads >= READ_ATTEMPTS {
                        return Err(JtagError::Adapter(format!(
                            "{} of {expected} captured bytes came back before the device stopped sending",
                            response.len()
                        )));
                    }
                    continue;
                }
                response.extend_from_slice(&packet[..count]);
            }
            transfer.unpack(&response, tdo).map_err(|expected| {
                JtagError::Adapter(format!(
                    "{} captured bytes came back where {expected} were expected",
                    response.len()
                ))
            })?;
        }
        Ok(())
    }
}

fn adapter_error(error: LinkError) -> JtagError {
    JtagError::Adapter(error.0)
}

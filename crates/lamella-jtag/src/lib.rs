//! A JTAG Test Access Port driver over any adapter that clocks TCK with TMS and TDI and captures TDO:
//! the TAP controller's state walk, instruction and data register scans, and scan-chain discovery.
//!
//! The controller follows IHI 0031G (ADIv5.2), B3.2.3, Figure B3-2, which draws it after IEEE Std
//! 1149.1. An adapter implements [`JtagAdapter`]; a [`Tap`] queues resets, idle cycles and register
//! scans on it and runs them in batches; [`chain`] measures what a chain holds from its reset state.

#![forbid(unsafe_code)]

mod bits;
pub mod chain;
mod idcode;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
mod state;
mod tap;

pub use bits::Bits;
pub use idcode::{Idcode, Jep106};
pub use state::TapState;
pub use tap::{ChainPosition, JtagAdapter, JtagError, ScanId, Tap};

#[cfg(test)]
mod tests;

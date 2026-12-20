//! A RISC-V debug host independent of its transport: the Debug Module of the RISC-V Debug
//! Specification, driven through any link that implements its Debug Module Interface ([`Dmi`]).
//!
//! [`JtagDtm`] is one such link, the JTAG Debug Transport Module of the specification's section 6.1,
//! over any [`lamella_jtag::JtagAdapter`].

mod abstract_memory;
mod dm;
mod identity;
pub mod jtag_dtm;
mod memory;
mod program_buffer;
mod run_control;
#[cfg(any(test, feature = "sim"))]
pub mod sim;
mod system_bus;
mod target;
mod triggers;

pub use dm::{Dm, DmError, DmInfo, DmStatus, Dmi, DmiOp, cmderr, csr, fpr, gpr, reg};
pub use identity::{HartIdentity, MARCHID, MIMPID, MVENDORID};
pub use jtag_dtm::{DtmError, Dtmcs, JtagDtm};
pub use run_control::{DCSR, DPC, HaltCause};
pub use system_bus::{AccessSize, BATCH_WORDS, SystemBus};
pub use target::{BackgroundCall, DebugTransport, RiscvTarget};
pub use triggers::{TriggerInfo, WatchKind};

#[cfg(test)]
mod model_tests;
#[cfg(test)]
mod tests;

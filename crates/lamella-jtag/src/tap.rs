//! The adapter seam, and a TAP driven through it: resets, idle cycles and register scans, queued and
//! run in batches.

use crate::{Bits, TapState};
use core::fmt;

/// A JTAG adapter that clocks TCK with TMS and TDI held, and captures TDO on the clocks asked for.
///
/// Clocks are queued, and nothing reaches the wire until [`JtagAdapter::execute`], so an adapter whose
/// link carries many clocks in one transfer can batch a whole sequence of scans.
pub trait JtagAdapter {
    /// Queues `count` TCK cycles with TMS at `tms` and TDI at `tdi`, capturing TDO on each when
    /// `capture`.
    fn clock(&mut self, tms: bool, tdi: bool, capture: bool, count: u32);

    /// Queues one TCK cycle for each bit of `tdi`, in order, with TMS low on all but the last and at
    /// `tms_last` on the last, capturing TDO on each when `capture`: the shape of a register scan's
    /// shift. An adapter with a faster form of it overrides this.
    fn shift(&mut self, tdi: &Bits, tms_last: bool, capture: bool) {
        let last = tdi.len().saturating_sub(1);
        for (index, bit) in tdi.iter().enumerate() {
            self.clock(index == last && tms_last, bit, capture, 1);
        }
    }

    /// Runs every queued cycle and appends the TDO bits captured, in the order they were captured, to
    /// `tdo`.
    ///
    /// # Errors
    /// [`JtagError::Adapter`] when the link to the adapter failed. What reached the wire before the
    /// failure is unknown, so the TAP's state is too.
    fn execute(&mut self, tdo: &mut Bits) -> Result<(), JtagError>;
}

/// A failure of the TAP layer or of the adapter beneath it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JtagError {
    /// The adapter or its link failed; carries what it said.
    Adapter(String),
    /// The adapter returned a different number of captured bits than the queued scans captured.
    CaptureLength {
        /// The bits the queued scans captured.
        expected: usize,
        /// The bits the adapter returned.
        got: usize,
    },
    /// A scan was asked of a TAP whose state is unknown: none has been reset since it was created, or
    /// since an adapter failure left the state unknown.
    StateUnknown,
    /// A scan-chain measurement found nothing that reads as a chain: carries what it saw.
    Chain(String),
}

impl fmt::Display for JtagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JtagError::Adapter(message) => write!(f, "JTAG adapter error: {message}"),
            JtagError::CaptureLength { expected, got } => {
                write!(f, "the adapter returned {got} captured bits where the scans captured {expected}")
            }
            JtagError::StateUnknown => f.write_str("the TAP's state is unknown; reset it first"),
            JtagError::Chain(what) => write!(f, "the scan chain could not be read: {what}"),
        }
    }
}

impl std::error::Error for JtagError {}

/// Where a TAP sits in its scan chain: how many bits of the other TAPs' registers lie between it and
/// TDO, and between it and TDI, in each kind of scan. A TAP alone on its chain has zero on every side.
///
/// In an instruction scan the other TAPs are given all ones, which selects BYPASS in each; in a data
/// scan each of them then contributes its one-bit BYPASS register.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChainPosition {
    /// Instruction register bits of the TAPs between this one and TDO.
    pub ir_tdo_side: usize,
    /// Instruction register bits of the TAPs between this one and TDI.
    pub ir_tdi_side: usize,
    /// TAPs between this one and TDO, one BYPASS bit each in a data scan.
    pub dr_tdo_side: usize,
    /// TAPs between this one and TDI, one BYPASS bit each in a data scan.
    pub dr_tdi_side: usize,
}

impl ChainPosition {
    /// The position of the TAP at `index` in a chain whose TAPs' instruction registers are
    /// `ir_lengths` bits long, both counted nearest TDO first, as [`crate::chain::read_idcodes`]
    /// lists the chain. `None` for an `index` past the chain's end.
    pub fn in_chain(index: usize, ir_lengths: &[usize]) -> Option<Self> {
        if index >= ir_lengths.len() {
            return None;
        }
        Some(Self {
            ir_tdo_side: ir_lengths[..index].iter().sum(),
            ir_tdi_side: ir_lengths[index + 1..].iter().sum(),
            dr_tdo_side: index,
            dr_tdi_side: ir_lengths.len() - index - 1,
        })
    }
}

/// A handle to a queued scan's captured bits: an index into what the next [`Tap::execute`] returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanId(usize);

impl ScanId {
    /// The index of this scan's bits among those [`Tap::execute`] returns.
    pub const fn index(self) -> usize {
        self.0
    }
}

/// A TAP reached through a [`JtagAdapter`].
///
/// Operations queue clocks on the adapter and return at once; [`Tap::execute`] runs them and returns
/// each capturing scan's bits. Every scan starts and ends in Run-Test/Idle.
pub struct Tap<A: JtagAdapter> {
    adapter: A,
    position: ChainPosition,
    /// The state the controller reaches once everything queued has run, or `None` when unknown.
    state: Option<TapState>,
    /// The bit count of each capturing scan queued since the last execute, in order.
    queued: Vec<usize>,
}

impl<A: JtagAdapter> Tap<A> {
    /// A TAP alone on its chain. Its state is unknown until [`Tap::reset`].
    pub fn new(adapter: A) -> Self {
        Self::with_position(adapter, ChainPosition::default())
    }

    /// A TAP at `position` in its chain. Its state is unknown until [`Tap::reset`].
    pub fn with_position(adapter: A, position: ChainPosition) -> Self {
        Self { adapter, position, state: None, queued: Vec::new() }
    }

    /// The adapter, for what only it offers.
    pub fn adapter_mut(&mut self) -> &mut A {
        &mut self.adapter
    }

    /// Gives the adapter back.
    pub fn into_adapter(self) -> A {
        self.adapter
    }

    /// The state the controller reaches once everything queued has run, or `None` when unknown.
    pub const fn state(&self) -> Option<TapState> {
        self.state
    }

    /// Where this TAP sits in its chain.
    pub const fn position(&self) -> ChainPosition {
        self.position
    }

    /// Moves this TAP to `position` in its chain, for the scans queued from now on.
    pub fn set_position(&mut self, position: ChainPosition) {
        self.position = position;
    }

    /// Queues a reset of the controller by TMS alone, then a move to Run-Test/Idle.
    ///
    /// Five TCK cycles with TMS high reach Test-Logic-Reset from any state (IHI 0031G, B3.2.3), and
    /// there the instruction register holds IDCODE (B3.3). The walk can pass through an Update state on
    /// its way, with that state's effect.
    pub fn reset(&mut self) {
        self.adapter.clock(true, false, false, 5);
        self.adapter.clock(false, false, false, 1);
        self.state = Some(TapState::RunTestIdle);
    }

    /// Queues `cycles` TCK cycles in Run-Test/Idle, moving there first when the controller is elsewhere.
    ///
    /// # Errors
    /// [`JtagError::StateUnknown`] before the first [`Tap::reset`].
    pub fn idle(&mut self, cycles: u32) -> Result<(), JtagError> {
        self.walk_to(TapState::RunTestIdle)?;
        if cycles > 0 {
            self.adapter.clock(false, false, false, cycles);
        }
        Ok(())
    }

    /// Queues an instruction register scan that shifts `tdi` into this TAP's instruction register and
    /// all ones into every other TAP's, which selects BYPASS in them. With `capture`, returns the handle
    /// of the bits this TAP's register shifted out.
    ///
    /// # Errors
    /// [`JtagError::StateUnknown`] before the first [`Tap::reset`].
    pub fn scan_ir(&mut self, tdi: &Bits, capture: bool) -> Result<Option<ScanId>, JtagError> {
        let (before, after) = (self.position.ir_tdo_side, self.position.ir_tdi_side);
        self.scan(TapState::ShiftIr, tdi, capture, before, after, true)
    }

    /// Queues a data register scan of this TAP's selected data register, shifting `tdi` in. Every other
    /// TAP is expected in BYPASS. With `capture`, returns the handle of the bits the register shifted
    /// out.
    ///
    /// # Errors
    /// [`JtagError::StateUnknown`] before the first [`Tap::reset`].
    pub fn scan_dr(&mut self, tdi: &Bits, capture: bool) -> Result<Option<ScanId>, JtagError> {
        let (before, after) = (self.position.dr_tdo_side, self.position.dr_tdi_side);
        self.scan(TapState::ShiftDr, tdi, capture, before, after, false)
    }

    /// Runs everything queued and returns the bits of each capturing scan, in the order the scans were
    /// queued: [`ScanId::index`] indexes it.
    ///
    /// # Errors
    /// [`JtagError::Adapter`] when the adapter failed, and [`JtagError::CaptureLength`] when it returned
    /// a different number of bits than the scans captured. Either way the TAP's state is unknown after.
    pub fn execute(&mut self) -> Result<Vec<Bits>, JtagError> {
        let lengths = std::mem::take(&mut self.queued);
        let expected: usize = lengths.iter().sum();
        let mut captured = Bits::with_capacity(expected);
        if let Err(error) = self.adapter.execute(&mut captured) {
            self.state = None;
            return Err(error);
        }
        if captured.len() != expected {
            self.state = None;
            return Err(JtagError::CaptureLength { expected, got: captured.len() });
        }
        let mut out = Vec::with_capacity(lengths.len());
        let mut start = 0;
        for length in lengths {
            out.push(captured.slice(start, length));
            start += length;
        }
        Ok(out)
    }

    /// Queues a walk from the current state to `to`.
    fn walk_to(&mut self, to: TapState) -> Result<(), JtagError> {
        let from = self.state.ok_or(JtagError::StateUnknown)?;
        for tms in from.path_to(to) {
            self.adapter.clock(tms, false, false, 1);
        }
        self.state = Some(to);
        Ok(())
    }

    /// Queues one scan: a walk to `shift`, the shift itself with the other TAPs' bits on either side,
    /// and a walk through Update to Run-Test/Idle.
    fn scan(
        &mut self,
        shift: TapState,
        tdi: &Bits,
        capture: bool,
        tdo_side: usize,
        tdi_side: usize,
        pad_with_ones: bool,
    ) -> Result<Option<ScanId>, JtagError> {
        self.walk_to(TapState::RunTestIdle)?;
        let total = tdo_side + tdi.len() + tdi_side;
        if total == 0 {
            let capture_state =
                if shift == TapState::ShiftIr { TapState::CaptureIr } else { TapState::CaptureDr };
            self.walk_to(capture_state)?;
            self.adapter.clock(true, false, false, 1);
        } else {
            self.walk_to(shift)?;
            let mut sent = 0;
            let pad = |adapter: &mut A, count: usize, sent: &mut usize| {
                for _ in 0..count {
                    *sent += 1;
                    adapter.clock(*sent == total, pad_with_ones, false, 1);
                }
            };
            pad(&mut self.adapter, tdo_side, &mut sent);
            if !tdi.is_empty() {
                self.adapter.shift(tdi, sent + tdi.len() == total, capture);
                sent += tdi.len();
            }
            pad(&mut self.adapter, tdi_side, &mut sent);
        }
        self.adapter.clock(true, false, false, 1);
        self.adapter.clock(false, false, false, 1);
        self.state = Some(TapState::RunTestIdle);
        if capture && !tdi.is_empty() {
            self.queued.push(tdi.len());
            Ok(Some(ScanId(self.queued.len() - 1)))
        } else {
            Ok(None)
        }
    }
}

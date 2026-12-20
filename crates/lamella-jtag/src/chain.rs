//! Measuring a scan chain from its TAPs' reset state: the IDCODEs in it, and its total instruction
//! register length.

use crate::{Bits, Idcode, JtagAdapter, JtagError, Tap};

/// The most TAPs a measurement reads before it gives up on finding the end of the chain.
pub const MAX_CHAIN_TAPS: usize = 16;

/// The longest total instruction register a measurement looks for.
pub const MAX_CHAIN_IR_BITS: usize = 256;

/// One TAP of a measured chain, as its reset state shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainEntry {
    /// A TAP whose reset instruction selects IDCODE, with its value.
    Idcode(Idcode),
    /// A TAP whose reset instruction selects BYPASS, which captures a single 0 (IHI 0031G, B3.4.2).
    Bypass,
}

/// Reads the chain's TAPs from their reset state, nearest TDO first.
///
/// After a reset every TAP's instruction register selects IDCODE, or BYPASS on a TAP without one. An
/// IDCODE's bit 0 is 1 and a BYPASS register captures 0, so the captured bits read as a sequence of
/// 32-bit IDCODEs and single 0 bits. The scan shifts in ones, so once the chain's own registers have
/// shifted out, the captured bits are all ones: 32 of them in a row ends the chain, since no IDCODE is
/// all ones. The scan's Update-DR changes nothing, since IDCODE is read-only and BYPASS ignores it.
///
/// # Errors
/// [`JtagError::Chain`] when no end was found within [`MAX_CHAIN_TAPS`] TAPs, or an IDCODE read as
/// implausible; and the adapter's errors.
pub fn read_idcodes<A: JtagAdapter>(tap: &mut Tap<A>) -> Result<Vec<ChainEntry>, JtagError> {
    let length = 32 * (MAX_CHAIN_TAPS + 1);
    tap.reset();
    let scan = tap.scan_dr(&Bits::repeat(true, length), true)?;
    let captured = tap.execute()?;
    let bits = &captured[scan.map_or(0, |id| id.index())];
    let mut entries = Vec::new();
    let mut at = 0;
    while at + 32 <= bits.len() {
        if bits.value(at, 32) == u64::from(u32::MAX) {
            if entries.is_empty() {
                return Err(JtagError::Chain(String::from(
                    "every captured bit was 1: no TAP answered, or TDO is stuck high",
                )));
            }
            return Ok(entries);
        }
        if bits.get(at) == Some(false) {
            entries.push(ChainEntry::Bypass);
            at += 1;
        } else {
            let id = Idcode(bits.value(at, 32) as u32);
            if !id.is_plausible() {
                return Err(JtagError::Chain(format!("an implausible IDCODE {:#010x}", id.0)));
            }
            entries.push(ChainEntry::Idcode(id));
            at += 32;
        }
        if entries.len() > MAX_CHAIN_TAPS {
            break;
        }
    }
    Err(JtagError::Chain(format!(
        "no end of the chain within {MAX_CHAIN_TAPS} TAPs; TDO may be stuck"
    )))
}

/// Measures the chain's total instruction register length: the sum of every TAP's.
///
/// An instruction scan first fills every instruction register with ones, then shifts a single 0 in and
/// counts the clocks until it comes out on TDO. The scan ends with ones in every instruction register
/// again, which selects BYPASS in every TAP; a reset afterwards restores IDCODE.
///
/// # Errors
/// [`JtagError::Chain`] when the 0 never came out within [`MAX_CHAIN_IR_BITS`] clocks (TDO stuck high),
/// or bits came out low while the registers were full of ones (TDO stuck low); and the adapter's
/// errors.
pub fn measure_ir_length<A: JtagAdapter>(tap: &mut Tap<A>) -> Result<usize, JtagError> {
    let fill = MAX_CHAIN_IR_BITS;
    let mut tdi = Bits::repeat(true, fill);
    tdi.push(false);
    tdi.extend(&Bits::repeat(true, fill));
    tap.reset();
    let scan = tap.scan_ir(&tdi, true)?;
    let captured = tap.execute()?;
    tap.reset();
    tap.execute()?;
    let bits = &captured[scan.map_or(0, |id| id.index())];
    let zero = (fill..bits.len()).find(|&index| bits.get(index) == Some(false));
    match zero {
        Some(index) => {
            let length = index - fill;
            if (index + 1..bits.len()).any(|later| bits.get(later) == Some(false)) {
                return Err(JtagError::Chain(String::from(
                    "more than one 0 came out of a register filled with ones; TDO may be stuck low",
                )));
            }
            if length == 0 {
                return Err(JtagError::Chain(String::from("the 0 came straight through; no TAP in the chain")));
            }
            Ok(length)
        }
        None => Err(JtagError::Chain(format!(
            "the 0 shifted in never came out within {MAX_CHAIN_IR_BITS} clocks; TDO may be stuck high"
        ))),
    }
}

/// Checks `ir_lengths`, each TAP's instruction register length counted nearest TDO first, against the
/// chain itself, with `tap` at no position: one length for each TAP [`read_idcodes`] reads; together
/// the total [`measure_ir_length`] measures; and each TAP's part of what an instruction scan captures
/// reading as an instruction register captures, a 1 in its least significant bit and a 0 above it
/// (IHI 0031G, B3.3). A scan measures only the total, so the lengths come from what the chain is
/// known to be; this refuses lengths that put a TAP where no capture begins.
///
/// The scan shifts in ones, which selects BYPASS in every TAP, and a reset afterwards restores the
/// reset instruction in each.
///
/// # Errors
/// [`JtagError::Chain`] for lengths that are not one for each TAP, a TAP of no bits, lengths whose sum
/// is not the total, or a TAP whose part does not read as a capture; and the adapter's errors.
pub fn check_ir_lengths<A: JtagAdapter>(tap: &mut Tap<A>, ir_lengths: &[usize]) -> Result<(), JtagError> {
    let taps = read_idcodes(tap)?.len();
    if ir_lengths.len() != taps || ir_lengths.contains(&0) {
        return Err(JtagError::Chain(format!(
            "the lengths {ir_lengths:?} are not one length of at least a bit for each of the chain's {taps} TAPs"
        )));
    }
    let total = measure_ir_length(tap)?;
    let sum: usize = ir_lengths.iter().sum();
    if sum != total {
        return Err(JtagError::Chain(format!(
            "the lengths {ir_lengths:?} add up to {sum} bits, and the chain's instruction registers hold {total}"
        )));
    }
    tap.reset();
    let scan = tap.scan_ir(&Bits::repeat(true, total), true)?;
    let captured = tap.execute()?;
    tap.reset();
    tap.execute()?;
    let bits = &captured[scan.map_or(0, |id| id.index())];
    let mut at = 0;
    for (index, &length) in ir_lengths.iter().enumerate() {
        let captures = bits.get(at) == Some(true) && (length == 1 || bits.get(at + 1) == Some(false));
        if !captures {
            return Err(JtagError::Chain(format!(
                "the lengths {ir_lengths:?} put TAP {index} (nearest TDO first) at bit {at} of the capture, which \
                 does not read as an instruction register's: {:#x}",
                bits.value(at, length.min(64))
            )));
        }
        at += length;
    }
    Ok(())
}

//! A chip's ROM in its serial loader, asked one thing after another in a single visit.

use core::ops::Range;
use std::time::Instant;

use lamella_esp_chip::EspChip;
use lamella_esp_serial::session::Dialect;
use lamella_esp_serial::{deflate, md5, Command, Connector, FlashParams, ResetInto, SecurityInfo, Session};
use lamella_esp_serial_host::{drive_timed, reset, Outcome, Port, PortError};
use lamella_flash_backend::progress::{self, ChunkLines};

/// How much of the flash one digest compares: one 64 KiB erase block.
const PIECE: usize = 0x1_0000;
/// How many pieces, spread over a span, are compared first. Where the flash holds none of them, the whole span is
/// written without asking for the others.
const SAMPLE: usize = 8;
/// The flash's smallest erase unit.
const SECTOR: usize = 0x1000;

/// What a chip's ROM says it is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Identity {
    pub mac: [u8; 6],
    pub revision: (u8, u8),
    pub security: SecurityInfo,
}

/// What it took for a span of the flash to hold its bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Brought {
    /// The sectors erased: none where the flash held the bytes already.
    pub sectors: usize,
    /// The bytes written.
    pub bytes: usize,
}

/// Why a job in the loader ended without its answer.
pub(super) type Stopped = Box<Outcome>;

/// The loader behind `port`. The chip is reset into it by the first job, and stays in it from one job to the next,
/// until [`Loader::leave`] or [`Loader::let_go`] resets the chip into its flash.
pub(super) struct Loader<P: Port> {
    port: P,
    connector: Connector,
    dialect: Dialect,
    params: FlashParams,
    /// Whether the chip was taken out of its program, and not yet reset into its flash again.
    taken: bool,
    /// Whether the chip is in its loader, and answers there.
    entered: bool,
    /// Whether the flash is attached there and described.
    attached: bool,
    /// Whether a job may have erased something.
    touched: bool,
}

impl<P: Port> Loader<P> {
    pub fn new(port: P, connector: Connector, dialect: Dialect, params: FlashParams) -> Self {
        Loader { port, connector, dialect, params, taken: false, entered: false, attached: false, touched: false }
    }

    pub fn connector(&self) -> Connector {
        self.connector
    }

    pub fn port(&self) -> &P {
        &self.port
    }

    pub fn into_port(self) -> P {
        self.port
    }

    /// Whether a job may have erased something in the flash.
    pub fn touched(&self) -> bool {
        self.touched
    }

    /// Does one job in the loader, which it leaves the chip in, and calls `answered` for each answer.
    fn run(&mut self, session: Session, answered: &mut dyn FnMut(Command)) -> Result<Outcome, Stopped> {
        let uses_the_flash = session.uses_the_flash();
        let session = session.staying();
        let mut session = if self.entered { session.from_the_loader(self.attached) } else { session };
        self.taken = true;
        let outcome = drive_timed(&mut session, &mut self.port, &mut |_| {}, &mut |command, _| answered(command));
        let failed = matches!(outcome, Outcome::Refused(_) | Outcome::Transport(_));
        self.entered = !failed;
        self.attached = !failed && (self.attached || uses_the_flash);
        if failed { Err(Box::new(outcome)) } else { Ok(outcome) }
    }

    /// Which chip the ROM is in, which has to be `chip`.
    pub fn identify(&mut self, chip: &EspChip) -> Result<Identity, Stopped> {
        match self.run(Session::identify(self.connector, chip, self.dialect), &mut |_| {})? {
            Outcome::Identified { mac, revision, security } => Ok(Identity { mac, revision, security }),
            other => Err(Box::new(other)),
        }
    }

    /// The `len` bytes of the flash from `offset`.
    pub fn read(&mut self, offset: u32, len: u32) -> Result<Vec<u8>, Stopped> {
        let session = Session::read_flash(self.connector, self.dialect, self.params, offset, len);
        match self.run(session, &mut |_| {})? {
            Outcome::Read(bytes) => Ok(bytes),
            other => Err(Box::new(other)),
        }
    }

    /// Whether the flash holds `bytes` from `offset`, by the digest that the ROM works out of it.
    fn holds(&mut self, offset: u32, bytes: &[u8]) -> Result<bool, Stopped> {
        let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        let session = Session::digest_of(self.connector, self.dialect, self.params, offset, len);
        match self.run(session, &mut |_| {})? {
            Outcome::Hashed(digest) => Ok(digest == md5(bytes)),
            other => Err(Box::new(other)),
        }
    }

    /// The parts of `bytes` that the flash does not hold from `offset`, each a run of whole pieces.
    pub fn differing(&mut self, offset: u32, bytes: &[u8]) -> Result<Vec<Range<usize>>, Stopped> {
        let pieces = pieces(offset, bytes.len());
        let mut held: Vec<Option<bool>> = vec![None; pieces.len()];
        let spread = pieces.len().div_ceil(SAMPLE).max(1);
        for (at, piece) in pieces.iter().enumerate().step_by(spread) {
            held[at] = Some(self.holds(offset + piece.start as u32, &bytes[piece.clone()])?);
        }
        let some_are_held = held.contains(&Some(true));
        let mut runs: Vec<Range<usize>> = Vec::new();
        for (piece, held) in pieces.into_iter().zip(held) {
            let held = match held {
                Some(held) => held,
                None => some_are_held && self.holds(offset + piece.start as u32, &bytes[piece.clone()])?,
            };
            match runs.last_mut() {
                _ if held => {}
                Some(run) if run.end == piece.start => run.end = piece.end,
                _ => runs.push(piece),
            }
        }
        Ok(runs)
    }

    /// Writes each of `runs`, parts of `bytes`, to the flash from `offset`, where `bytes` begin, and has each
    /// checked by the ROM's digest of it. `say` takes the lines of a write's progress.
    pub fn write(
        &mut self,
        offset: u32,
        bytes: &[u8],
        runs: &[Range<usize>],
        say: &mut dyn FnMut(&str),
    ) -> Result<Brought, Stopped> {
        let mut brought = Brought::default();
        let total = runs.iter().map(Range::len).sum();
        let mut lines = ChunkLines::new(Instant::now());
        for run in runs {
            let part = &bytes[run.clone()];
            let session = Session::write_flash_compressed(
                self.connector,
                self.dialect,
                self.params,
                offset + run.start as u32,
                part.to_vec(),
                deflate::Method::Fixed,
            );
            let (before, packets) = (brought.bytes, session.total_blocks().max(1));
            let mut sent = 0;
            self.touched = true;
            self.run(session, &mut |command| {
                if command == Command::FlashDeflData {
                    sent += 1;
                    let done = before + part.len() * sent / packets;
                    if let Some(line) = lines.completed(done, total, Instant::now()) {
                        say(&line);
                    }
                }
            })?;
            brought.sectors += run.len().div_ceil(SECTOR);
            brought.bytes += run.len();
        }
        Ok(brought)
    }

    /// Makes the flash hold `bytes` from `offset`, writing the pieces it does not hold already.
    pub fn bring(&mut self, offset: u32, bytes: &[u8], say: &mut dyn FnMut(&str)) -> Result<Brought, Stopped> {
        let runs = self.differing(offset, bytes)?;
        if runs.is_empty() {
            return Ok(Brought::default());
        }
        say(progress::ERASING);
        let brought = self.write(offset, bytes, &runs, say)?;
        say(progress::COMPLETE);
        Ok(brought)
    }

    /// Resets the chip out of its loader into what its flash holds.
    pub fn leave(&mut self) -> Result<(), PortError> {
        (self.taken, self.entered, self.attached) = (false, false, false);
        reset(&mut self.port, self.connector, ResetInto::Flash, &mut |_| {})
    }

    /// Lets a chip go on with what its flash holds after a refusal, as long as nothing in the flash was touched: also
    /// one that is another chip than the one meant, and one that stopped answering. A chip whose flash was left half
    /// written stays in its loader.
    pub fn let_go(&mut self) {
        if self.taken && !self.touched {
            let _ = self.leave();
        }
    }
}

/// `len` bytes from the flash offset `offset`, cut at the flash's 64 KiB blocks.
fn pieces(offset: u32, len: usize) -> Vec<Range<usize>> {
    let mut pieces = Vec::new();
    let mut start = 0;
    while start < len {
        let end = (start + PIECE - (offset as usize + start) % PIECE).min(len);
        pieces.push(start..end);
        start = end;
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **A SPAN IS CUT AT THE FLASH's BLOCKS**, whatever offset it begins at, and the pieces are the whole of it.
    #[test]
    fn a_span_is_cut_at_the_flashs_blocks() {
        assert_eq!(pieces(0x2000, 0x2_0000), [0..0xE000, 0xE000..0x1_E000, 0x1_E000..0x2_0000]);
        assert_eq!(pieces(0x1_0000, 0x1_0000), [0..0x1_0000]);
        assert_eq!(pieces(0x1_0000, 1), [0..1]);
        assert_eq!(pieces(0x1_0000, 0), []);
    }
}

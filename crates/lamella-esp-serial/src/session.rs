//! Driving one job of a ROM's loader from start to finish: the order of commands, and what to do with each
//! answer.
//!
//! A job writes an image, asks which chip it is, reads the flash or asks for a digest of it. On its own it
//! resets the chip into the loader first and, after a write, out of it again. Several jobs go through one visit:
//! each but the last leaves the chip in the loader ([`Session::staying`]), and each but the first begins there
//! ([`Session::from_the_loader`]).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use lamella_esp_chip::{EspChip, FlashSupply, RegisterChange, RevisionField, RomSerial};

use crate::{
    deflate, request, response, Action, Command, Connector, FrameReader, ResetInto, Response,
    ResponseError, StatusLen, READ_FLASH_MOST, SYNC_PAYLOAD,
};

/// The ways this protocol differs BETWEEN PARTS, gathered in one place.
///
/// # Why these are parameters and not constants
///
/// The vendor publishes this protocol per chip and warns in writing that it differs between chips.
/// Every field here is a difference this project has actually run into, and each one shares an
/// unpleasant property: **guessing wrong does not fail cleanly.** A wrong status length mis-slices any
/// response carrying a payload, and a wrong argument count is refused with an error that says only
/// "invalid message".
///
/// So a part is described rather than assumed: its row in the chip table (`lamella_esp_chip`) carries
/// only values established against the part itself, and [`Dialect::of`] reads them from there. **A
/// part with no row needs its values established, not guessed** -- and doing so is cheap: drive a
/// small write and read what is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dialect {
    /// How many trailing status bytes this target's responses carry.
    pub status_len: StatusLen,
    /// Whether this target's flash-write declaration takes a fifth argument word.
    ///
    /// Newer parts take one more word than older ones on the command that opens a write. **Sending
    /// four to a part that wants five is refused as an invalid message** -- an error that names nothing
    /// about argument counts, so it is not discoverable from the failure.
    pub flash_begin_takes_fifth_word: bool,
    /// Where this target's RTC watchdog has its registers, with the super watchdog's behind them. A job that uses the flash
    /// over the chip's own USB serial port stops both first, because the reset over that port reaches neither. `None`
    /// leaves them as they are, for a caller that does not know which chip it speaks to.
    pub rtc_watchdog: Option<u32>,
    /// Where this target keeps its revision, which says whether its flash needs what `flash_supply` gives.
    pub revision: RevisionField,
    /// How this target's flash gets its supply, where its ROM can leave it off: a job that uses the flash switches it on
    /// first.
    pub flash_supply: Option<FlashSupply>,
}

impl Dialect {
    /// The dialect `chip`'s ROM speaks, from its row of the chip table, which the JTAG route reads
    /// too.
    ///
    /// # Errors
    /// [`NoDialect`] for a chip whose row does not say how its ROM speaks the protocol.
    pub const fn of(chip: &EspChip) -> Result<Dialect, NoDialect> {
        match chip.rom_serial {
            Some(row) => Ok(Dialect::from_row(chip, row)),
            None => Err(NoDialect { chip: chip.name }),
        }
    }

    /// The dialect that `chip`'s row states, with `row` as its serial facts.
    #[must_use]
    pub const fn from_row(chip: &EspChip, row: RomSerial) -> Dialect {
        Dialect {
            status_len: StatusLen(row.status_bytes as usize),
            flash_begin_takes_fifth_word: row.flash_begin_takes_fifth_word,
            rtc_watchdog: Some(chip.watchdogs.rtc),
            revision: chip.revision,
            flash_supply: row.flash_supply,
        }
    }

    /// The ESP32-C6.
    ///
    /// Its write declaration takes the fifth argument word -- four are refused -- and its responses
    /// carry the four-byte status form, which a verification reply shows as a 32-character digest
    /// followed by four status bytes in a 36-byte body.
    pub const ESP32C6: Dialect = match Dialect::of(&lamella_esp_chip::ESP32_C6) {
        Ok(dialect) => dialect,
        Err(_) => panic!("the chip table says how the ESP32-C6's ROM speaks the serial download protocol"),
    };
}

/// A chip whose row of the chip table does not say how its ROM speaks the serial download protocol,
/// so nothing can be said to that ROM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoDialect {
    /// The chip's name.
    pub chip: &'static str,
}

impl core::fmt::Display for NoDialect {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "the chip table does not say how the {}'s ROM speaks the serial download protocol", self.chip)
    }
}

/// The attached flash chip's geometry, as the loader needs it described.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlashParams {
    /// The chip's total size in bytes.
    pub total_size: u32,
    /// Erase-block size.
    pub block_size: u32,
    /// Erase-sector size -- the smallest erasable unit, and so the granularity a write erases at.
    pub sector_size: u32,
    /// Programming page size.
    pub page_size: u32,
    /// Which status-register bits the loader should mind.
    pub status_mask: u32,
}

impl FlashParams {
    /// The geometry a serial NOR flash of `total_size` bytes conventionally has: 64 KiB erase blocks,
    /// 4 KiB sectors, 256-byte pages.
    ///
    /// These are the near-universal values for this class of part rather than something read from a
    /// particular chip's datasheet, which is why the type stays constructible field by field: a part
    /// that differs must be described rather than assumed.
    #[must_use]
    pub const fn serial_nor(total_size: u32) -> FlashParams {
        FlashParams {
            total_size,
            block_size: 64 * 1024,
            sector_size: 4 * 1024,
            page_size: 256,
            status_mask: 0xFFFF,
        }
    }
}

/// How much of the image travels in one data command.
///
/// A choice of this crate's rather than a published limit: the write is declared up front with its
/// packet size, so the loader is told what to expect rather than assuming. One sector keeps a single
/// packet small enough to be uncontroversial for any receive buffer while still amortizing the
/// per-packet exchange over a useful amount of data. It is a constant rather than a parameter
/// because a caller has no information with which to choose better.
const BLOCK: usize = 4096;

/// How many times to send the establishing command before giving up.
///
/// A target may be mid-boot, or may need its reset to settle, so the first attempts going unanswered
/// is expected rather than exceptional -- which is precisely why this has a bound. Without one, a
/// board that will never answer looks identical to one that is nearly ready.
const SYNC_ATTEMPTS: u32 = 10;

/// How long an answer may take, in milliseconds, once the stream is established: every answer but the
/// digest's, whose wait [`DIGEST_WAIT_MS_PER_MIB`] lengthens.
const ANSWER_WAIT_MS: u32 = 3_000;

/// How long the answer to a READ_FLASH may take before the session makes another request behind it, in milliseconds. Over the chip's own USB port
/// the ROM sends what it has behind every newline byte, and it does not end an answer whose last packet is full. A USB host hands on such a packet
/// only once a shorter one has followed it, so the rest of that answer comes with the answer to the next request.
const READ_WAIT_MS: u32 = 100;

/// How much longer the digest's answer may take for each MiB of the image, in milliseconds. The ROM
/// reads the whole image back from its flash to hash it before it answers, so the wait grows with the
/// image; this is about twice the slowest rate a ROM was measured to hash at.
const DIGEST_WAIT_MS_PER_MIB: u32 = 4_000;

/// How much longer the declaration's answer may take for each 64 KiB block of flash the declared
/// region reaches, in milliseconds. The ROM may erase the whole declared region before it answers, as
/// Espressif's serial protocol document says it does, and a flash may take up to about this long to
/// erase one such block, by its own description.
const ERASE_WAIT_MS_PER_BLOCK: u32 = 2_000;

/// How long the answer to a compressed packet may take for each megabyte that the packet inflates to, in milliseconds, where that is
/// longer than [`ANSWER_WAIT_MS`]: the ROM erases and writes those bytes before it answers. It is what Espressif's own tools allow.
const WRITE_WAIT_MS_PER_MB: u64 = 40_000;

/// The size of the erase block [`ERASE_WAIT_MS_PER_BLOCK`] is counted in: 64 KiB.
const ERASE_BLOCK_BYTES: u64 = 64 * 1024;

/// How many bytes from the flash's start a session has the ROM hash [`TIMES_COMPARED`] times before it relies on what the
/// ROM says of the flash, or fewer on a smaller flash.
const COMPARED_BYTES: u32 = 64 * 1024;

/// How often the ROM hashes the same bytes before a session relies on it. A ROM answers every request for a flash that it
/// does not reach with success: it reads noise there, an erase does nothing, and one answer alone does not show it.
const TIMES_COMPARED: usize = 3;

/// What the host should do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Perform this, then poll again.
    Do(Action),
    /// An answer is outstanding: read from the line, feed what arrives, then poll again. If nothing
    /// arrives within `timeout_ms`, feed nothing and poll again -- the session decides whether that
    /// is a retry or a failure, because only it knows which command is outstanding.
    Await {
        /// How long to wait before giving up on this read and polling again.
        timeout_ms: u32,
    },
    /// The write finished AND the target's own read-back of flash matched the image (see the module
    /// docs).
    Done {
        /// The digest the DEVICE reported over the range written, exactly as it arrived -- kept so a
        /// caller can display it, not so a caller can check it. Reaching this variant already means
        /// it matched.
        device_digest: Vec<u8>,
        /// Which encoding the target answered in, since this differs between the ROM loader and a RAM
        /// one and a caller reporting the digest wants to say which it is showing.
        encoding: DigestEncoding,
    },
    /// The write failed, with the reason.
    Failed(Error),
    /// An identification ([`Session::identify`]) asked the ROM which chip it is in and read the chip's
    /// identity eFuses. Nothing was erased or written, and the chip is still in download mode.
    Identified {
        /// The MAC address, most significant byte first, as the controller's USB serial number gives
        /// it.
        mac: [u8; 6],
        /// The chip revision vM.X, as (M, X).
        revision: (u8, u8),
        /// What the ROM answered when it was asked which chip it is in.
        security: SecurityInfo,
    },
    /// The flash's bytes, from a session that reads them ([`Session::read_flash`]).
    Read(Vec<u8>),
    /// The MD5 of the flash's bytes, from a session that asks for it ([`Session::digest_of`]).
    Hashed([u8; crate::digest::DIGEST_LEN]),
}

/// What a chip's ROM answers when it is asked which chip it is in ([`Command::GetSecurityInfo`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityInfo {
    /// Its flags, one bit for each feature: [`secure_boot`](Self::secure_boot) and
    /// [`secure_download`](Self::secure_download) read two of them.
    pub flags: u32,
    /// The eFuse field that turns flash encryption on and off, one more bit burned each time.
    pub flash_crypt_count: u8,
    /// The chip's number, the one an image's header names its chip by.
    pub chip_id: u32,
}

impl SecurityInfo {
    /// How many bytes the answer has.
    const LEN: usize = 20;

    /// The answer `data` holds, or `None` where it is too short for one.
    fn read(data: &[u8]) -> Option<SecurityInfo> {
        let word = |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        (data.len() >= SecurityInfo::LEN).then(|| SecurityInfo { flags: word(0), flash_crypt_count: data[4], chip_id: word(12) })
    }

    /// Whether secure boot is on: the chip starts only an image signed for it.
    #[must_use]
    pub const fn secure_boot(&self) -> bool {
        self.flags & 1 != 0
    }

    /// Whether the chip allows only the secure download mode, in which its ROM reads no register and no flash.
    #[must_use]
    pub const fn secure_download(&self) -> bool {
        self.flags & 1 << 2 != 0
    }

    /// Whether flash encryption is on, as it is while an odd number of the count's bits are burned: the chip
    /// decrypts what it reads from its flash.
    #[must_use]
    pub const fn flash_encryption(&self) -> bool {
        self.flash_crypt_count.count_ones() % 2 == 1
    }
}

/// How many words an identification reads: the MAC address's low and high words, then the revision.
const IDENTITY_WORDS: usize = 3;

/// Why a session stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The target never answered the establishing command. Almost always a board not in download
    /// mode, or a connector whose control signals do not reach its reset -- not a protocol fault.
    NoResponse,
    /// The target answered the establishing command, and then a later one did not come back: the chip stopped or
    /// was reset, or its cable came out.
    WentQuiet {
        /// The command that was not answered.
        command: u8,
    },
    /// The target answered a command with a failure status.
    Rejected {
        /// Which command.
        command: u8,
        /// The target's error byte.
        error: u8,
    },
    /// A frame arrived that could not be read as a response.
    Malformed(ResponseError),
    /// The target answered a different command than the one outstanding. Kept distinct from
    /// [`Error::Malformed`] because it means the conversation has desynchronized rather than that a
    /// packet was corrupt, and the remedy differs: resynchronize, do not retry the command.
    OutOfStep {
        /// What was outstanding.
        expected: u8,
        /// What answered.
        got: u8,
    },
    /// The chip is another one than the caller named. Nothing but its ROM's own answer was read.
    AnotherChip {
        /// The name of the chip the caller named.
        expected: &'static str,
        /// The number of the chip that answered.
        found: u32,
    },
    /// The chip allows only the secure download mode, so nothing can be read from it.
    SecureDownloadOnly,
    /// The target gave different digests of the same bytes of its flash, one after the other, so it does not read what the
    /// flash holds. Nothing was erased or written before it was asked.
    ReadsDiffer {
        /// How many bytes from the flash's start each digest covers.
        len: u32,
    },
    /// The target answered a command with fewer bytes than the command's answer has, or other ones.
    Unexpected {
        /// Which command.
        command: u8,
        /// How many bytes it answered.
        len: usize,
    },
    /// The image does not fit the chip as described.
    DoesNotFit {
        /// Where the write would end.
        end: u64,
        /// The chip's size.
        capacity: u32,
    },
    /// **The target read its own flash back and it does not match the image.** The write completed at
    /// the protocol level -- every block was acknowledged and its per-block checksum accepted -- and
    /// the contents are still wrong, which is precisely the case the specification says the per-block
    /// checksum does not cover.
    NotVerified {
        /// The digest the target reported, exactly as it arrived on the wire.
        device: Vec<u8>,
        /// The digest of the image, in the encoding the target appeared to be using -- or the
        /// hexadecimal form when the target's answer matched neither length, so the two are
        /// comparable by eye in a report.
        expected: Vec<u8>,
    },
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use crate::{rom_error, Opcode};
        match self {
            Error::NoResponse => f.write_str(
                "the chip did not answer the ROM's SYNC, so it is not in its download mode: the reset into \
                 it did not take, or this port does not reach the chip's ROM",
            ),
            Error::WentQuiet { command } => write!(
                f,
                "the chip's ROM did not answer {}, though it had answered before it: the chip stopped or was reset, \
                 or its cable came out",
                Opcode(*command)
            ),
            Error::Rejected { command, error } => write!(
                f,
                "the ROM refused {} with error {error:#04x}: {}",
                Opcode(*command),
                rom_error(*error)
            ),
            Error::Malformed(why) => write!(f, "a response could not be read: {why}"),
            Error::OutOfStep { expected, got } => write!(
                f,
                "the ROM answered {} while {} was outstanding, so the conversation is out of step",
                Opcode(*got),
                Opcode(*expected)
            ),
            Error::AnotherChip { expected, found } => {
                write!(f, "the chip that answers is ")?;
                match u16::try_from(*found).ok().and_then(lamella_esp_chip::chip_by_number) {
                    Some(chip) => write!(f, "an {}", chip.name)?,
                    None => write!(f, "one that this build does not know, number {found}")?,
                }
                write!(f, ", and not an {expected}")
            }
            Error::SecureDownloadOnly => f.write_str(
                "the chip's eFuses allow only its secure download mode, in which the ROM reads back neither a \
                 register nor the flash, so nothing written could be checked",
            ),
            Error::ReadsDiffer { len } => write!(
                f,
                "the ROM read the same {len} bytes of the flash several times and worked out different MD5s, so what it \
                 reads there cannot be relied on, and a write could not be checked. Take the board off its power for \
                 some seconds, then try again"
            ),
            Error::Unexpected { command, len } => {
                write!(f, "the ROM answered {} with {len} bytes, which is not that command's answer", Opcode(*command))
            }
            Error::DoesNotFit { end, capacity } => write!(
                f,
                "the image would end at flash offset {end:#x}, past the end of the {capacity} B flash"
            ),
            Error::NotVerified { device, expected } => write!(
                f,
                "the ROM's MD5 of the flash it wrote is {}, and the image's is {}: the flash does not hold \
                 the image",
                Digest(device),
                Digest(expected)
            ),
        }
    }
}

/// A digest as a report shows it: its own characters where it arrived as the 32 hexadecimal
/// characters the ROM sends, and otherwise each byte in hexadecimal.
struct Digest<'a>(&'a [u8]);

impl core::fmt::Display for Digest<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0.len() == crate::digest::DIGEST_LEN * 2 && self.0.iter().all(u8::is_ascii_hexdigit) {
            for &byte in self.0 {
                write!(f, "{}", char::from(byte))?;
            }
        } else {
            for byte in self.0 {
                write!(f, "{byte:02x}")?;
            }
        }
        Ok(())
    }
}

/// Which form the target answered the verification command in.
///
/// **The ROM and a RAM loader do not agree on this**, and the length is the only way to tell them
/// apart from the wire. It is reported rather than assumed for the same reason [`StatusLen`] is a
/// parameter: a wrong guess here does not fail loudly, it makes a correct flash write look corrupt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestEncoding {
    /// Thirty-two lowercase hexadecimal characters.
    AsciiHex,
    /// Sixteen raw bytes.
    Raw,
}

/// Which command the session is waiting on, and what to do with its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Emitting the reset sequence; nothing is outstanding.
    Resetting,
    /// Establishing the byte stream, with attempts remaining.
    Syncing(u32),
    /// Asking the ROM which chip it is in.
    AskingWhichChip,
    /// Reading the chip's identity eFuses: which of the [`IDENTITY_WORDS`] is outstanding.
    ReadingIdentity(usize),
    /// Stopping the watchdogs that the reset into the loader did not reach.
    StoppingWatchdogs,
    /// Asking for the chip's revision, which says whether its ROM leaves the flash without its supply.
    AskingRevision,
    /// Asking for the eFuse that has the ROM switch the supply on itself.
    AskingSupplyFuse,
    /// Making the changes that give the flash its supply, which is ready so many milliseconds after them.
    Supplying(&'static [RegisterChange], u32),
    /// Attaching the flash chip to the loader's controller.
    Attaching,
    /// Describing the chip's geometry.
    DescribingChip,
    /// Asking for the digest of the same bytes again and again: how many of the answers agree so far.
    Comparing(usize),
    /// Declaring the write.
    Beginning,
    /// Sending block `n` of the image.
    Sending(usize),
    /// Asking for the digest, the write's last request.
    Verifying,
    /// Reading the flash, a piece at a time.
    ReadingFlash,
    /// Making another request behind a READ_FLASH whose answer has not come whole, and awaiting that answer still.
    FetchingPiece,
    /// Awaiting the answer to that other request, now that the piece has come.
    PieceFetched,
    /// Asking for a digest of the flash, for a caller that compares it.
    Hashing,
    /// Emitting the final reset; nothing is outstanding.
    Finishing,
    /// Nothing more to do.
    Complete,
}

/// What a session does in the loader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Job {
    /// Writes its image and checks it by the target's digest.
    Write,
    /// Asks the ROM which chip it is in, and reads the identity eFuses where this chip's row has them.
    Identify(EspChip),
    /// Reads this many bytes of the flash.
    Read(u32),
    /// Asks for the digest of this many bytes of the flash.
    Digest(u32),
}

/// One job in the loader, driven by the caller.
#[derive(Debug)]
pub struct Session {
    job: Job,
    dialect: Dialect,
    params: FlashParams,
    offset: u32,
    image: Vec<u8>,
    phase: Phase,
    reader: FrameReader,
    /// Actions produced but not yet handed out -- a reset is many actions and the caller takes one at
    /// a time.
    queue: VecDeque<Action>,
    /// The reset sequence to emit once the write is done.
    finish_with: Vec<Action>,
    /// Where the RTC watchdog has its registers, where the reset into the loader did not reach it: a job that uses the
    /// flash stops it first, and the super watchdog with it.
    left_running: Option<u32>,
    /// The image compressed, when this session drives the compressed path -- **and the fact that it
    /// is the compressed path.**
    ///
    /// One field rather than a payload plus a flag, so the two cannot disagree about which commands
    /// the session is speaking, and so a plain write does not carry a second copy of its image.
    deflated: Option<Vec<u8>>,
    /// How many bytes of the image the target has inflated once it has the first data packet, the first two, and so on.
    inflated: Vec<usize>,
    /// The digest the device reported, once it has -- and once it has MATCHED.
    digest: Vec<u8>,
    /// Which encoding that digest arrived in; set with `digest`.
    encoding: Option<DigestEncoding>,
    /// Set when the session has decided it is over.
    failure: Option<Error>,
    /// What the ROM answered when it was asked which chip it is in.
    security: Option<SecurityInfo>,
    /// The identity words read so far, in [`identity_register`]'s order.
    identity: Vec<u32>,
    /// The flash's bytes read so far.
    read: Vec<u8>,
    /// The digest of the flash that a [`Job::Digest`] asked for.
    hashed: Option<[u8; crate::digest::DIGEST_LEN]>,
    /// The digest that each of the [`TIMES_COMPARED`] has to give, once the first of them came.
    compared: Option<[u8; crate::digest::DIGEST_LEN]>,
    /// How many answers the session has accepted: each moved it on by one step.
    accepted: usize,
}

/// The address of `chip`'s `n`th identity word: the MAC address's low word, its high word, then the
/// revision.
fn identity_register(chip: &EspChip, n: usize) -> u32 {
    [chip.mac_low, chip.mac_high, chip.revision.register][n]
}

/// `image` padded with FFh to a whole number of 4-byte words: the image a write sends.
///
/// **A ROM may write flash only in whole 4-byte words, as the ESP32-S31's does.** Without the
/// padding, the bytes that complete the word holding the image's last byte would be whatever the
/// ROM's memory held past the image, and a digest of the image alone would still match. FFh over the
/// sectors the declaration erases changes nothing, so the flash then holds the image and FFh after
/// it, and the declaration, the data and the digest all cover the padded image.
fn whole_words(mut image: Vec<u8>) -> Vec<u8> {
    image.resize(image.len().next_multiple_of(4), 0xFF);
    image
}

impl Session {
    /// Begins a write of `image` at `offset`, over `connector`.
    ///
    /// `dialect` carries the ways this protocol differs between parts, each of which is refused with
    /// an error that names something else -- see [`Dialect`].
    ///
    /// The image is padded with FFh to a whole number of 4-byte words before anything is sent, since
    /// a ROM may write only whole words, as the ESP32-S31's does: see [`whole_words`].
    #[must_use]
    pub fn write_flash(
        connector: Connector,
        dialect: Dialect,
        params: FlashParams,
        offset: u32,
        image: Vec<u8>,
    ) -> Session {
        Session::new(connector, dialect, params, offset, whole_words(image), None, Job::Write)
    }

    /// Begins a COMPRESSED write of `image` at `offset`: the same image, padded to a whole number of
    /// 4-byte words as [`Session::write_flash`] pads it, sent as a compressed stream that the target's
    /// own ROM inflates as it writes.
    ///
    /// Verification is unchanged and still means what it says -- the target reads its flash back and
    /// the digest is compared against the digest of the padded image, so reaching [`Step::Done`] means
    /// the UNCOMPRESSED bytes arrived, not merely that a stream was accepted.
    ///
    /// # What this costs and what it does not
    ///
    /// It saves transfer time in proportion to how well the image compresses and nothing else: the
    /// same range is erased, the same bytes end up in flash, and the same digest is checked. See
    /// [`deflate::Method`] for the two encoders, one of which deliberately compresses nothing and
    /// exists to tell a wrong command sequence apart from a wrong stream.
    ///
    /// **The erase this declares is rounded up** -- see [`Session::declared_extent`], which is where
    /// the whole reasoning about how far lives, because getting it wrong erases flash the caller did
    /// not ask about without any error saying so.
    #[must_use]
    pub fn write_flash_compressed(
        connector: Connector,
        dialect: Dialect,
        params: FlashParams,
        offset: u32,
        image: Vec<u8>,
        method: deflate::Method,
    ) -> Session {
        let image = whole_words(image);
        let (deflated, inflated) = deflate::zlib_in_packets(&image, method, BLOCK);
        Session { inflated, ..Session::new(connector, dialect, params, offset, image, Some(deflated), Job::Write) }
    }

    /// The constructors' common body.
    fn new(
        connector: Connector,
        dialect: Dialect,
        params: FlashParams,
        offset: u32,
        image: Vec<u8>,
        deflated: Option<Vec<u8>>,
        job: Job,
    ) -> Session {
        let extent = match job {
            Job::Read(len) | Job::Digest(len) => u64::from(len),
            Job::Write | Job::Identify(_) => image.len() as u64,
        };
        let end = u64::from(offset) + extent;
        let failure = (end > u64::from(params.total_size))
            .then_some(Error::DoesNotFit { end, capacity: params.total_size });
        Session {
            job,
            dialect,
            params,
            offset,
            image,
            phase: if failure.is_some() { Phase::Complete } else { Phase::Resetting },
            reader: FrameReader::new(),
            queue: crate::reset_sequence(connector, ResetInto::DownloadMode).into(),
            finish_with: crate::reset_sequence(connector, ResetInto::Flash),
            left_running: match connector {
                Connector::ChipUsbSerial => dialect.rtc_watchdog,
                Connector::UartBridge => None,
            },
            deflated,
            inflated: Vec::new(),
            digest: Vec::new(),
            encoding: None,
            failure,
            security: None,
            identity: Vec::new(),
            read: Vec::new(),
            hashed: None,
            compared: None,
            accepted: 0,
        }
    }

    /// Begins reading `len` bytes of the flash from `offset`, [`READ_FLASH_MOST`] at a time: [`Step::Read`] ends it.
    ///
    /// The ROM reads the flash itself, with no part of this crate in the chip's RAM. A request takes a fraction of
    /// a millisecond over the chip's own USB port, so this is for a header or a table. A whole image is compared by
    /// its digest, which the ROM works out in one request ([`Session::digest_of`]).
    #[must_use]
    pub fn read_flash(connector: Connector, dialect: Dialect, params: FlashParams, offset: u32, len: u32) -> Session {
        Session::new(connector, dialect, params, offset, Vec::new(), None, Job::Read(len))
    }

    /// Begins asking for the MD5 of `len` bytes of the flash from `offset`, which the ROM reads to work it out:
    /// [`Step::Hashed`] ends it.
    #[must_use]
    pub fn digest_of(connector: Connector, dialect: Dialect, params: FlashParams, offset: u32, len: u32) -> Session {
        Session::new(connector, dialect, params, offset, Vec::new(), None, Job::Digest(len))
    }

    /// The same session for a chip that an earlier one left in its loader ([`Session::staying`]): it neither resets
    /// the chip nor sends SYNC before its first request. Where the earlier one had `attached` the flash, this one
    /// does not attach and describe it again, nor see again whether the ROM reads it.
    #[must_use]
    pub fn from_the_loader(mut self, attached: bool) -> Session {
        if self.failure.is_none() {
            self.queue.clear();
            self.enter(if attached { self.once_the_flash_is_read() } else { self.first() });
        }
        self
    }

    /// The same session, leaving the chip in its loader at the end, where a write resets it into its flash.
    #[must_use]
    pub fn staying(mut self) -> Session {
        self.finish_with.clear();
        self
    }

    /// Whether the session attaches the flash, so that a session after it need not.
    #[must_use]
    pub fn uses_the_flash(&self) -> bool {
        !matches!(self.job, Job::Identify(_))
    }

    /// The first step in the loader, once it answers.
    fn first(&self) -> Phase {
        match self.job {
            Job::Identify(_) => Phase::AskingWhichChip,
            Job::Write | Job::Read(_) | Job::Digest(_) if self.left_running.is_some() => Phase::StoppingWatchdogs,
            Job::Write | Job::Read(_) | Job::Digest(_) => self.towards_the_flash(),
        }
    }

    /// The first step towards the flash itself: on a target whose ROM can leave it without its supply, whether it does.
    fn towards_the_flash(&self) -> Phase {
        if self.dialect.flash_supply.is_some() { Phase::AskingRevision } else { Phase::Attaching }
    }

    /// The step that a chip of the revision vM.X, given as (M, X), needs before its flash can be attached.
    fn supplying(&self, (major, minor): (u8, u8)) -> Phase {
        let revision = u16::from(major) * 100 + u16::from(minor);
        match self.dialect.flash_supply {
            Some(supply) if revision < supply.off_from => Phase::Attaching,
            Some(supply) if revision < supply.by_the_rom.from => Phase::Supplying(supply.on, supply.ready_after_ms),
            Some(_) => Phase::AskingSupplyFuse,
            None => Phase::Attaching,
        }
    }

    /// The job's own first step, once the flash is attached and described and the ROM was seen to read it.
    fn once_the_flash_is_read(&self) -> Phase {
        match self.job {
            Job::Write => Phase::Beginning,
            Job::Read(0) => Phase::Finishing,
            Job::Read(_) => Phase::ReadingFlash,
            Job::Digest(_) => Phase::Hashing,
            Job::Identify(_) => Phase::AskingWhichChip,
        }
    }

    /// The command whose answer the session awaits: the request it last wrote, while its answer has
    /// not come. `None` while the reset runs, while the closing reset runs, and once the session is
    /// over.
    #[must_use]
    pub fn outstanding(&self) -> Option<Command> {
        if self.queue.iter().any(|action| matches!(action, Action::Write(_))) {
            return None;
        }
        match self.phase {
            Phase::Syncing(_) => Some(Command::Sync),
            Phase::AskingWhichChip | Phase::PieceFetched => Some(Command::GetSecurityInfo),
            Phase::ReadingIdentity(_) | Phase::AskingRevision | Phase::AskingSupplyFuse => Some(Command::ReadReg),
            Phase::StoppingWatchdogs | Phase::Supplying(..) => Some(Command::WriteReg),
            Phase::Attaching => Some(Command::SpiAttach),
            Phase::DescribingChip => Some(Command::SpiSetParams),
            Phase::Beginning => Some(self.begin_command()),
            Phase::Sending(_) => Some(self.data_command()),
            Phase::Comparing(_) | Phase::Verifying | Phase::Hashing => Some(Command::SpiFlashMd5),
            Phase::ReadingFlash | Phase::FetchingPiece => Some(Command::ReadFlash),
            Phase::Resetting | Phase::Finishing | Phase::Complete => None,
        }
    }

    /// How many answers the session has accepted. Each one moved it on a step, so a host that notes
    /// the count when it writes a request knows that request's answer has come when the count grows.
    #[must_use]
    pub fn answers_accepted(&self) -> usize {
        self.accepted
    }

    /// Begins asking the ROM which chip it is, in `dialect`: the reset into download mode, the sync,
    /// the ROM's own answer to which chip it is in, and then a register read of each of `chip`'s identity
    /// eFuses, which [`Step::Identified`] reports.
    ///
    /// **A chip other than `chip` is refused by the ROM's answer, before a register is read**
    /// ([`Error::AnotherChip`]): the eFuses are at other addresses there, and a ROM that is asked for an address
    /// where its chip has nothing stops answering. So is a chip that allows only the secure download mode.
    ///
    /// **Nothing is erased or written, and the chip is left in download mode**, so a caller can check
    /// the identity against the board it meant before a write session's declaration erases anything.
    #[must_use]
    pub fn identify(connector: Connector, chip: &EspChip, dialect: Dialect) -> Session {
        Session::new(connector, dialect, FlashParams::serial_nor(0), 0, Vec::new(), None, Job::Identify(*chip)).staying()
    }

    /// The bytes the data commands carry: the compressed form when there is one, else the image.
    fn payload(&self) -> &[u8] {
        self.deflated.as_deref().unwrap_or(&self.image)
    }

    /// How many bytes of content will cross the wire, which for a compressed write is the compressed
    /// size -- the only place the saving is visible, since nothing else about the write changes.
    #[must_use]
    pub fn transfer_len(&self) -> usize {
        self.payload().len()
    }

    /// How many data commands the write takes.
    ///
    /// This counts what is SENT, so on the compressed path it is over the compressed bytes -- which is
    /// also what the declaration tells the target to expect.
    #[must_use]
    pub fn total_blocks(&self) -> usize {
        self.payload().len().div_ceil(BLOCK)
    }

    /// Whether the ROM's digest of the flash it wrote has matched the image's.
    ///
    /// True from that answer on, through the closing reset, so a host whose port fails during that
    /// reset can still say the image was written and verified.
    #[must_use]
    pub fn verified(&self) -> bool {
        self.encoding.is_some()
    }

    /// How many blocks have been acknowledged -- for a caller showing progress.
    #[must_use]
    pub fn blocks_sent(&self) -> usize {
        match self.phase {
            Phase::Sending(n) => n,
            Phase::Resetting | Phase::Syncing(_) | Phase::AskingWhichChip | Phase::StoppingWatchdogs
            | Phase::AskingRevision | Phase::AskingSupplyFuse | Phase::Supplying(..) | Phase::Attaching
            | Phase::DescribingChip | Phase::Comparing(_) | Phase::Beginning => 0,
            _ => self.total_blocks(),
        }
    }

    /// Tells the session the host waited and nothing arrived.
    ///
    /// This is a distinct call rather than an empty [`Session::feed`], because silence MEANS something
    /// and what it means depends on which command is outstanding. While establishing the stream it is
    /// ordinary -- the part may still be booting -- and costs one of a bounded number of attempts.
    /// While a piece of the flash is read, the answer may lie in the chip's USB port, and one other request
    /// fetches it. Otherwise it is a fault: a target that has answered once and then goes quiet is not going to
    /// be coaxed by repetition, and retrying forever would turn a broken board into a hang.
    pub fn timeout(&mut self) {
        match self.phase {
            Phase::Syncing(remaining) => {
                let left = remaining.saturating_sub(1);
                self.phase = Phase::Syncing(left);
                if left > 0 {
                    self.queue.push_back(Action::Write(request(Command::Sync, &SYNC_PAYLOAD)));
                }
            }
            Phase::ReadingFlash => self.enter(Phase::FetchingPiece),
            Phase::Resetting | Phase::Finishing | Phase::Complete => {}
            _ => self.failure = self.outstanding().map(|command| Error::WentQuiet { command: command as u8 }),
        }
    }

    /// Feeds bytes that arrived on the line.
    pub fn feed(&mut self, bytes: &[u8]) {
        for body in self.reader.push(bytes) {
            if self.failure.is_some() || self.phase == Phase::Complete {
                continue;
            }
            match response(&body, self.dialect.status_len) {
                Err(ResponseError::NotAResponse) => continue,
                Err(problem) => self.failure = Some(Error::Malformed(problem)),
                Ok(answer) => self.accept(answer),
            }
        }
    }

    /// What to do next.
    pub fn poll(&mut self) -> Step {
        if let Some(problem) = &self.failure {
            return Step::Failed(problem.clone());
        }
        if let Some(action) = self.queue.pop_front() {
            return Step::Do(action);
        }
        match self.phase {
            Phase::Resetting => {
                self.phase = Phase::Syncing(SYNC_ATTEMPTS);
                self.send(Command::Sync, &SYNC_PAYLOAD)
            }
            Phase::Syncing(0) => Step::Failed(Error::NoResponse),
            Phase::Syncing(_) => Step::Await { timeout_ms: 500 },
            Phase::Complete => match (self.job, self.security, self.encoding, self.hashed) {
                (Job::Identify(chip), Some(security), ..) if self.identity.len() == IDENTITY_WORDS => Step::Identified {
                    mac: chip.mac(self.identity[0], self.identity[1]),
                    revision: chip.revision.decode(self.identity[2]),
                    security,
                },
                (Job::Write, _, Some(encoding), _) => Step::Done { device_digest: self.digest.clone(), encoding },
                (Job::Read(len), ..) if self.read.len() == len as usize => Step::Read(self.read.clone()),
                (Job::Digest(_), _, _, Some(digest)) => Step::Hashed(digest),
                _ => Step::Failed(self.failure.clone().unwrap_or(Error::NoResponse)),
            },
            Phase::Finishing => {
                self.phase = Phase::Complete;
                self.queue.extend(self.finish_with.iter().cloned());
                self.poll()
            }
            _ => Step::Await { timeout_ms: self.answer_wait_ms() },
        }
    }

    /// How long to wait for the answer to the outstanding request: [`ANSWER_WAIT_MS`]; for the
    /// declaration longer, by the time the ROM may take to erase the region it declares; for a compressed
    /// packet as long as what it inflates to may take; for the digest longer, by the time the ROM may
    /// take to hash an image of this length; and for a piece of the flash [`READ_WAIT_MS`], and then the usual time.
    fn answer_wait_ms(&self) -> u32 {
        match self.phase {
            Phase::Beginning => {
                let start = u64::from(self.offset);
                let end = start + u64::from(self.declared_extent());
                let blocks = end.div_ceil(ERASE_BLOCK_BYTES) - start / ERASE_BLOCK_BYTES;
                let erasing = blocks * u64::from(ERASE_WAIT_MS_PER_BLOCK);
                ANSWER_WAIT_MS.saturating_add(u32::try_from(erasing).unwrap_or(u32::MAX))
            }
            Phase::Sending(n) => {
                let before = if n == 0 { 0 } else { self.inflated.get(n - 1).copied().unwrap_or_default() };
                let bytes = self.inflated.get(n).map_or(0, |all| all - before) as u64;
                ANSWER_WAIT_MS.max(u32::try_from(bytes * WRITE_WAIT_MS_PER_MB / 1_000_000).unwrap_or(u32::MAX))
            }
            Phase::Comparing(_) | Phase::Verifying | Phase::Hashing => {
                let hashing = (u64::from(self.digested().1) * u64::from(DIGEST_WAIT_MS_PER_MIB)).div_ceil(1024 * 1024);
                ANSWER_WAIT_MS.saturating_add(u32::try_from(hashing).unwrap_or(u32::MAX))
            }
            Phase::ReadingFlash => READ_WAIT_MS,
            _ => ANSWER_WAIT_MS,
        }
    }

    /// What the digest request covers: where in the flash it begins, and how many bytes.
    fn digested(&self) -> (u32, u32) {
        match (self.phase, self.job) {
            (Phase::Comparing(_), _) => (0, self.params.total_size.min(COMPARED_BYTES)),
            (_, Job::Digest(len)) => (self.offset, len),
            _ => (self.offset, self.image.len() as u32),
        }
    }

    /// Queues one command and reports it as the next action.
    fn send(&mut self, command: Command, data: &[u8]) -> Step {
        Step::Do(Action::Write(request(command, data)))
    }

    /// The command that opens this session's write.
    ///
    /// The begin and data commands come in matched pairs and **a session must not mix them**: the
    /// compressed declaration followed by plain data commands is answered as an out-of-step
    /// conversation on a good day and writes compressed bytes into flash verbatim on a bad one. Chosen
    /// in one place each so no call site can pair them up wrongly.
    fn begin_command(&self) -> Command {
        if self.deflated.is_some() {
            Command::FlashDeflBegin
        } else {
            Command::FlashBegin
        }
    }

    /// The command that carries one block of this session's write.
    fn data_command(&self) -> Command {
        if self.deflated.is_some() {
            Command::FlashDeflData
        } else {
            Command::FlashData
        }
    }

    /// Handles one well-formed response, advancing the phase.
    fn accept(&mut self, answer: Response) {
        let Some(expected) = self.outstanding() else {
            return;
        };
        let expected = expected as u8;
        if answer.command != expected {
            if answer.command == Command::Sync as u8 {
                return;
            }
            self.failure = Some(Error::OutOfStep { expected, got: answer.command });
            return;
        }
        if !answer.ok {
            self.failure = Some(Error::Rejected { command: expected, error: answer.error });
            return;
        }
        self.advance(answer);
    }

    /// Moves to the next phase after a successful answer.
    fn advance(&mut self, answer: Response) {
        self.accepted += 1;
        let next = match self.phase {
            Phase::Syncing(_) => self.first(),
            Phase::AskingWhichChip => {
                if let Err(problem) = self.check_which_chip(&answer) {
                    self.failure = Some(problem);
                    return;
                }
                Phase::ReadingIdentity(0)
            }
            Phase::StoppingWatchdogs => self.towards_the_flash(),
            Phase::AskingRevision => self.supplying(self.dialect.revision.decode(answer.value)),
            Phase::AskingSupplyFuse => match self.dialect.flash_supply {
                Some(supply) if supply.by_the_rom.efuse.is_set(answer.value) => Phase::Supplying(supply.by_the_rom.before, 0),
                Some(supply) => Phase::Supplying(supply.on, supply.ready_after_ms),
                None => Phase::Attaching,
            },
            Phase::Supplying(_, ready_after_ms) => {
                if ready_after_ms != 0 {
                    self.queue.push_back(Action::Delay(ready_after_ms));
                }
                Phase::Attaching
            }
            Phase::ReadingIdentity(n) => {
                self.identity.push(answer.value);
                if n + 1 < IDENTITY_WORDS { Phase::ReadingIdentity(n + 1) } else { Phase::Finishing }
            }
            Phase::Attaching => Phase::DescribingChip,
            Phase::DescribingChip => Phase::Comparing(0),
            Phase::Comparing(agree) => {
                let Some((digest, _)) = read_digest(&answer.data) else {
                    return self.unexpected(&answer);
                };
                if *self.compared.get_or_insert(digest) != digest {
                    self.failure = Some(Error::ReadsDiffer { len: self.digested().1 });
                    return;
                }
                if agree + 1 < TIMES_COMPARED { Phase::Comparing(agree + 1) } else { self.once_the_flash_is_read() }
            }
            Phase::Beginning => Phase::Sending(0),
            Phase::Sending(n) if n + 1 < self.total_blocks() => Phase::Sending(n + 1),
            Phase::Sending(_) => Phase::Verifying,
            Phase::Verifying => {
                match self.check_digest(&answer.data) {
                    Some(encoding) => {
                        self.digest = answer.data;
                        self.encoding = Some(encoding);
                        Phase::Finishing
                    }
                    None => {
                        self.failure = Some(Error::NotVerified {
                            device: answer.data,
                            expected: crate::digest::md5_hex(&self.image),
                        });
                        return;
                    }
                }
            }
            Phase::ReadingFlash | Phase::FetchingPiece => {
                let (_, len) = self.next_piece();
                match answer.data.get(..len as usize) {
                    Some(piece) => self.read.extend_from_slice(piece),
                    None => return self.unexpected(&answer),
                }
                if self.phase == Phase::FetchingPiece { Phase::PieceFetched } else { self.behind_a_piece() }
            }
            Phase::PieceFetched => self.behind_a_piece(),
            Phase::Hashing => match read_digest(&answer.data) {
                Some((digest, _)) => {
                    self.hashed = Some(digest);
                    Phase::Finishing
                }
                None => return self.unexpected(&answer),
            },
            other @ (Phase::Resetting | Phase::Finishing | Phase::Complete) => other,
        };
        self.enter(next);
    }

    /// Stops the session at an answer that is not one to its command.
    fn unexpected(&mut self, answer: &Response) {
        self.failure = Some(Error::Unexpected { command: answer.command, len: answer.data.len() });
    }

    /// Takes the ROM's answer to which chip it is in, which has to be the chip that the caller named, with a
    /// download mode in which it can be read.
    fn check_which_chip(&mut self, answer: &Response) -> Result<(), Error> {
        let Some(security) = SecurityInfo::read(&answer.data) else {
            return Err(Error::Unexpected { command: answer.command, len: answer.data.len() });
        };
        self.security = Some(security);
        if let Job::Identify(chip) = self.job
            && let Some(boot) = chip.boot
            && u32::from(boot.chip_id) != security.chip_id
        {
            return Err(Error::AnotherChip { expected: chip.name, found: security.chip_id });
        }
        if security.secure_download() { Err(Error::SecureDownloadOnly) } else { Ok(()) }
    }

    /// The next piece of the flash to read: where it begins, and how many bytes, none once all are read.
    fn next_piece(&self) -> (u32, u32) {
        let read = self.read.len() as u32;
        let len = if let Job::Read(len) = self.job { len } else { 0 };
        (self.offset + read, (len - read).min(READ_FLASH_MOST))
    }

    /// The phase behind a piece of the flash that was read: the next piece's, or the end.
    fn behind_a_piece(&self) -> Phase {
        if self.next_piece().1 == 0 { Phase::Finishing } else { Phase::ReadingFlash }
    }

    /// Makes `phase` the one the session is in, and queues the request that it begins with, so the caller's next poll hands it out.
    fn enter(&mut self, phase: Phase) {
        self.phase = phase;
        let next = match phase {
            Phase::AskingWhichChip | Phase::FetchingPiece => Some((Command::GetSecurityInfo, Vec::new())),
            Phase::ReadingIdentity(n) => match self.job {
                Job::Identify(chip) => Some((Command::ReadReg, words(&[identity_register(&chip, n)]))),
                _ => None,
            },
            Phase::StoppingWatchdogs => {
                self.left_running.map(|rtc| (Command::WriteReg, words(&crate::watchdog::stopped(rtc).concat())))
            }
            Phase::AskingRevision => Some((Command::ReadReg, words(&[self.dialect.revision.register]))),
            Phase::AskingSupplyFuse => {
                self.dialect.flash_supply.map(|supply| (Command::ReadReg, words(&[supply.by_the_rom.efuse.register])))
            }
            Phase::Supplying(changes, _) => Some((Command::WriteReg, entries(changes))),
            // The ROM loader's attach request is 8 bytes: the connection word, zero for the chip's
            // own SPI flash, then the legacy flash mode flag, normally zero (the Serial Protocol
            // document, "SPI Attach Command").
            Phase::Attaching => Some((Command::SpiAttach, words(&[0, 0]))),
            Phase::DescribingChip => Some((
                Command::SpiSetParams,
                words(&[
                    0,
                    self.params.total_size,
                    self.params.block_size,
                    self.params.sector_size,
                    self.params.page_size,
                    self.params.status_mask,
                ]),
            )),
            Phase::Beginning => Some((self.begin_command(), self.flash_begin_args())),
            Phase::Sending(_) => None,
            Phase::Comparing(_) | Phase::Verifying | Phase::Hashing => {
                let (offset, len) = self.digested();
                Some((Command::SpiFlashMd5, words(&[offset, len, 0, 0])))
            }
            Phase::ReadingFlash => {
                let (offset, len) = self.next_piece();
                Some((Command::ReadFlash, words(&[offset, len])))
            }
            Phase::Resetting | Phase::Syncing(_) | Phase::PieceFetched | Phase::Finishing | Phase::Complete => None,
        };
        if let Some((command, data)) = next {
            self.queue.push_back(Action::Write(request(command, &data)));
        }
        if let Phase::Sending(n) = phase {
            let (header, block) = self.block_parts(n);
            self.queue.push_back(Action::Write(crate::data_request(
                self.data_command(),
                &header,
                block,
            )));
        }
    }

    /// The extent the declaration's FIRST argument describes -- **and the two write paths do not mean
    /// the same quantity by it**, even though it is the same word in the same position.
    ///
    /// * The plain path declares the size to ERASE, and the image's own length is that.
    /// * The compressed path declares the size AFTER INFLATION, and without the RAM loader this crate
    ///   does not use the specification requires that rounded UP to the flash's erase granularity.
    ///
    /// The two words after it go the other way: they count the packets that will be SENT and how big
    /// they are, so on the compressed path those describe the COMPRESSED bytes. One word describes the
    /// image; the next two describe the transfer.
    ///
    /// **Sending the compressed size here instead erases less than the write goes on to fill, and
    /// still writes plausibly** -- every block is acknowledged and every per-block checksum passes,
    /// because none of them know how much was erased. The target's own read-back is the only thing that
    /// catches it, which is why this session does not treat that read-back as optional.
    ///
    /// # Which granularity, and why the SMALLER one
    ///
    /// The specification says "erase block", and this protocol's own chip-geometry command distinguishes
    /// a 64 KiB block from a 4 KiB sector, so the phrase can be read either way. This rounds to the
    /// SECTOR -- the smallest erasable unit -- and the reason is that **the two readings fail in
    /// opposite directions and only one of them fails loudly.**
    ///
    /// Declaring too little is refused, or writes into flash that was not erased and then fails
    /// verification: loud, and nothing outside the requested range is touched. Declaring too much
    /// ERASES FLASH THE CALLER DID NOT ASK ABOUT -- up to sixteen sectors of it -- and no error reports
    /// that, because verification covers the image's range and not the erase's. A write that quietly
    /// clears the next 60 KiB is the worse failure by a wide margin.
    ///
    /// It also leaves this path's erase footprint IDENTICAL to the plain path's: a plain write declares
    /// its exact length and the target erases whole sectors regardless. So the smaller reading adds no
    /// exposure the plain path does not already have, and the larger one would add a great deal.
    fn declared_extent(&self) -> u32 {
        if self.deflated.is_none() {
            return self.image.len() as u32;
        }
        let sector = self.params.sector_size.max(1) as usize;
        (self.image.len().div_ceil(sector) * sector) as u32
    }

    /// The arguments the write declaration carries: how much, in how many packets of what size, where
    /// -- and on some parts a fifth word.
    ///
    /// **The fifth word is not optional padding.** A part that wants it refuses four words as an
    /// invalid message, and a part that does not want it is equally entitled to refuse five, so this
    /// follows the dialect rather than sending the longer form to everyone. The specification gives the
    /// compressed declaration the same fifth word as the plain one, and for the same reason: it is
    /// passed to the ROM loader, which is the only loader this crate speaks to.
    fn flash_begin_args(&self) -> Vec<u8> {
        let mut args = alloc::vec![
            self.declared_extent(),
            self.total_blocks() as u32,
            BLOCK as u32,
            self.offset,
        ];
        if self.dialect.flash_begin_takes_fifth_word {
            args.push(0);
        }
        words(&args)
    }

    /// Whether `reported` is this image's digest, and in which encoding -- or `None` if it is neither.
    ///
    /// **Both encodings are accepted rather than one being chosen, because which one arrives is a
    /// property of the loader on the other end** and the specification documents this protocol per
    /// chip precisely because such things differ. Deciding by LENGTH is safe: the two forms are 32 and
    /// 16 bytes, so a reply cannot be read as the wrong one.
    fn check_digest(&self, reported: &[u8]) -> Option<DigestEncoding> {
        read_digest(reported).filter(|(digest, _)| *digest == crate::digest::md5(&self.image)).map(|(_, encoding)| encoding)
    }

    /// Block `n` of the image, as its four descriptive words and the bytes themselves -- **kept apart
    /// because the checksum covers only the second half.**
    ///
    /// Returning them separately rather than concatenated is what makes that impossible to get wrong at
    /// the call site: there is no combined payload for a caller to accidentally checksum. See
    /// [`crate::data_request`] for what the two halves become on the wire.
    ///
    /// The final block is NOT padded. The loader is told each packet's true length, and padding would
    /// write bytes the caller did not ask for past the end of its image -- into flash it may be using
    /// for something else. On the compressed path padding would be worse than that: trailing bytes past
    /// a stream's end are not part of the stream, and an inflater is entitled to treat them as a
    /// malformed one. The image itself ends on a whole 4-byte word, padded with FFh before it was
    /// split into blocks, because a ROM may write only whole words, as the ESP32-S31's does
    /// ([`whole_words`]).
    fn block_parts(&self, n: usize) -> (Vec<u8>, &[u8]) {
        let payload = self.payload();
        let start = n * BLOCK;
        let chunk = &payload[start..(start + BLOCK).min(payload.len())];
        (words(&[chunk.len() as u32, n as u32, 0, 0]), chunk)
    }
}

/// The digest that `reported` holds, in either of the forms it arrives in ([`DigestEncoding`]), which their
/// lengths tell apart; `None` for bytes of another length, or of the longer one that are no hexadecimal digits.
fn read_digest(reported: &[u8]) -> Option<([u8; crate::digest::DIGEST_LEN], DigestEncoding)> {
    if let Ok(raw) = reported.try_into() {
        return Some((raw, DigestEncoding::Raw));
    }
    if reported.len() != crate::digest::DIGEST_LEN * 2 {
        return None;
    }
    let mut digest = [0; crate::digest::DIGEST_LEN];
    for (byte, pair) in digest.iter_mut().zip(reported.chunks_exact(2)) {
        let digit = |at: usize| char::from(pair[at]).to_digit(16);
        *byte = u8::try_from(digit(0)? << 4 | digit(1)?).ok()?;
    }
    Some((digest, DigestEncoding::AsciiHex))
}

/// `changes` as the entries of one [`Command::WriteReg`] request, which the ROM takes in order.
fn entries(changes: &[RegisterChange]) -> Vec<u8> {
    changes.iter().flat_map(|change| words(&[change.register, change.set, change.set | change.clear, change.wait_us])).collect()
}

/// Little-endian words, which is how every argument in this protocol is carried.
fn words(values: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// A framed success response to `command` carrying `value` in its value word, as a register read is
/// answered. Test scaffolding, beside [`ok_response`].
#[cfg(test)]
fn value_response(command: u8, value: u32, status_len: StatusLen) -> Vec<u8> {
    let mut packet = alloc::vec![0x01, command];
    packet.extend_from_slice(&(status_len.0 as u16).to_le_bytes());
    packet.extend_from_slice(&value.to_le_bytes());
    packet.extend_from_slice(&alloc::vec![0u8; status_len.0]);
    crate::frame(&packet)
}

/// A framed success response to `command`, carrying `data`. Test scaffolding, kept beside the session
/// it feeds so the two cannot drift apart.
#[cfg(test)]
fn ok_response(command: u8, data: &[u8], status_len: StatusLen) -> Vec<u8> {
    let mut packet = alloc::vec![0x01, command];
    packet.extend_from_slice(&((data.len() + status_len.0) as u16).to_le_bytes());
    packet.extend_from_slice(&0u32.to_le_bytes());
    packet.extend_from_slice(data);
    packet.extend_from_slice(&alloc::vec![0u8; status_len.0]);
    crate::frame(&packet)
}

#[cfg(test)]
mod visit_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Drives a session to completion against a target that answers everything successfully, and
    /// returns the commands it sent in order.
    fn run(session: &mut Session, digest: &[u8]) -> (Vec<u8>, Step) {
        let mut sent = Vec::new();
        for _ in 0..10_000 {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => {
                    let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                    let command = body[1];
                    sent.push(command);
                    let payload: &[u8] =
                        if command == Command::SpiFlashMd5 as u8 { digest } else { &[] };
                    session.feed(&ok_response(command, payload, StatusLen::FOUR));
                }
                Step::Do(_) => {}
                Step::Await { .. } => {}
                done => return (sent, done),
            }
        }
        panic!("session did not finish");
    }

    fn session_for(image: Vec<u8>) -> Session {
        Session::write_flash(
            Connector::UartBridge,
            Dialect::ESP32C6,
            FlashParams::serial_nor(8 * 1024 * 1024),
            0x10_0000,
            image,
        )
    }

    /// Where every compressed-path test writes, and the geometry it writes to.
    const OFFSET: u32 = 0x10_0000;

    fn compressed_session_for(image: Vec<u8>, method: deflate::Method) -> Session {
        Session::write_flash_compressed(
            Connector::UartBridge,
            Dialect::ESP32C6,
            FlashParams::serial_nor(8 * 1024 * 1024),
            OFFSET,
            image,
            method,
        )
    }

    /// Drives a session as [`run`] does, but keeps each request's DATA as well as its opcode -- which is
    /// what the declaration's arguments have to be read out of.
    fn run_recording(session: &mut Session, digest: &[u8]) -> (Vec<(u8, Vec<u8>)>, Step) {
        let mut sent = Vec::new();
        for _ in 0..10_000 {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => {
                    let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                    let command = body[1];
                    sent.push((command, body[8..].to_vec()));
                    let payload: &[u8] =
                        if command == Command::SpiFlashMd5 as u8 { digest } else { &[] };
                    session.feed(&ok_response(command, payload, StatusLen::FOUR));
                }
                Step::Do(_) | Step::Await { .. } => {}
                done => return (sent, done),
            }
        }
        panic!("session did not finish");
    }

    /// Reads little-endian words out of a request's data.
    fn args(data: &[u8]) -> Vec<u32> {
        data.chunks_exact(4)
            .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
            .collect()
    }

    /// What the ROM of the chip numbered `chip_id` answers when it is asked which chip it is in.
    fn security_of(chip_id: u32) -> [u8; 20] {
        let mut answer = [0; 20];
        answer[12..16].copy_from_slice(&chip_id.to_le_bytes());
        answer
    }

    /// Drives an identification against an ESP32-C6's ROM that answers a register read with the word
    /// `memory` holds at its address; returns each request's opcode and argument words.
    fn run_identify(session: &mut Session, memory: &[(u32, u32)]) -> (Vec<(u8, Vec<u32>)>, Step) {
        let mut sent = Vec::new();
        for _ in 0..10_000 {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => {
                    let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                    let (command, data) = (body[1], args(&body[8..]));
                    let word = memory.iter().find(|(address, _)| data.first() == Some(address)).map_or(0, |(_, word)| *word);
                    let value = if command == Command::ReadReg as u8 { word } else { 0 };
                    if command == Command::GetSecurityInfo as u8 {
                        session.feed(&ok_response(command, &security_of(13), StatusLen::FOUR));
                    } else {
                        session.feed(&value_response(command, value, StatusLen::FOUR));
                    }
                    sent.push((command, data));
                }
                Step::Do(_) | Step::Await { .. } => {}
                done => return (sent, done),
            }
        }
        panic!("session did not finish");
    }

    /// **AN IDENTIFICATION ASKS THE ROM WHICH CHIP IT IS IN, THEN FOR THE CHIP's IDENTITY eFUSES**: after the
    /// sync, one register read for each of the MAC address's two words and for the revision, at
    /// the addresses the chip table's row gives, and nothing that attaches, erases or writes the
    /// flash. The chip is left in download mode, so no reset out of it follows.
    #[test]
    fn an_identification_reads_the_identity_efuses_and_names_the_chip() {
        let chip = lamella_esp_chip::ESP32_C6;
        let mut session = Session::identify(Connector::ChipUsbSerial, &chip, Dialect::ESP32C6);
        let memory = [(0x600B_0844, 0x0143_DDC8), (0x600B_0848, 0x0000_9CCC), (0x600B_0850, 2 << 18)];
        let (sent, outcome) = run_identify(&mut session, &memory);
        let opcodes: Vec<u8> = sent.iter().map(|(command, _)| *command).collect();
        let read = Command::ReadReg as u8;
        assert_eq!(opcodes, [Command::Sync as u8, Command::GetSecurityInfo as u8, read, read, read]);
        let addresses: Vec<u32> = sent[2..].iter().map(|(_, data)| data[0]).collect();
        assert_eq!(addresses, [0x600B_0844, 0x600B_0848, 0x600B_0850]);
        let security = SecurityInfo { flags: 0, flash_crypt_count: 0, chip_id: 13 };
        assert_eq!(outcome, Step::Identified { mac: [0x9C, 0xCC, 0x01, 0x43, 0xDD, 0xC8], revision: (0, 2), security });
        assert_eq!(session.poll(), outcome, "nothing follows the answer, a reset least of all");
    }

    /// **A REGISTER READ THE ROM REFUSES STOPS THE IDENTIFICATION, NAMING THE COMMAND.**
    #[test]
    fn a_refused_register_read_stops_the_identification() {
        let mut session = Session::identify(Connector::ChipUsbSerial, &lamella_esp_chip::ESP32_C6, Dialect::ESP32C6);
        let outcome = loop {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => {
                    let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                    let mut answer = alloc::vec![0x01, body[1], 4, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                    if body[1] == Command::ReadReg as u8 {
                        answer[8] = 1;
                        answer[9] = 0x05;
                    }
                    if body[1] == Command::GetSecurityInfo as u8 {
                        session.feed(&ok_response(body[1], &security_of(13), StatusLen::FOUR));
                    } else {
                        session.feed(&crate::frame(&answer));
                    }
                }
                Step::Do(_) | Step::Await { .. } => {}
                done => break done,
            }
        };
        assert_eq!(outcome, Step::Failed(Error::Rejected { command: Command::ReadReg as u8, error: 0x05 }));
    }

    /// A compressed write speaks the compressed command triple throughout, and **still verifies against
    /// the digest of the UNCOMPRESSED image** -- which is the property that makes it a write rather than
    /// a transfer that was accepted.
    #[test]
    fn a_compressed_write_issues_the_compressed_commands_and_still_verifies_the_image() {
        let image = alloc::vec![0xAB; 5000];
        let mut session = compressed_session_for(image.clone(), deflate::Method::Fixed);
        let truthful = crate::digest::md5_hex(&image);
        let (sent, done) = run_recording(&mut session, &truthful);
        let opcodes: Vec<u8> = sent.iter().map(|(command, _)| *command).collect();
        assert_eq!(
            opcodes,
            alloc::vec![
                Command::Sync as u8,
                Command::SpiAttach as u8,
                Command::SpiSetParams as u8,
                Command::SpiFlashMd5 as u8,
                Command::SpiFlashMd5 as u8,
                Command::SpiFlashMd5 as u8,
                Command::FlashDeflBegin as u8,
                Command::FlashDeflData as u8,
                Command::SpiFlashMd5 as u8,
            ]
        );
        assert_eq!(
            done,
            Step::Done { device_digest: truthful, encoding: DigestEncoding::AsciiHex }
        );
    }

    /// **THE ARGUMENT MEANINGS, PINNED.** The declaration's first word describes the IMAGE -- its
    /// inflated size, rounded up to a sector -- and the two after it describe the TRANSFER, which is
    /// the compressed byte count expressed as a packet count and a packet size.
    ///
    /// Sending the compressed size in the first word erases less than the write fills, and every
    /// acknowledgement still arrives: this test is the only thing that fails when they are swapped,
    /// short of a target's read-back.
    #[test]
    fn the_compressed_declaration_describes_the_image_then_the_transfer() {
        let image: Vec<u8> = (0..5000u32).map(|n| (n % 7) as u8).collect();
        let mut session = compressed_session_for(image.clone(), deflate::Method::Fixed);
        let compressed_len = session.transfer_len();
        assert!(compressed_len < image.len(), "the test needs an image that compresses");
        let (sent, _) = run_recording(&mut session, &crate::digest::md5_hex(&image));
        let (_, declaration) =
            sent.iter().find(|(command, _)| *command == Command::FlashDeflBegin as u8).expect("sent");
        let words = args(declaration);
        assert_eq!(words.len(), 5, "the fifth word this part requires");
        assert_eq!(words[0], 8192, "the UNCOMPRESSED 5,000 bytes rounded up to two 4 KiB sectors");
        assert_eq!(words[1], compressed_len.div_ceil(BLOCK) as u32, "packets of COMPRESSED bytes");
        assert_eq!(words[2], BLOCK as u32);
        assert_eq!(words[3], OFFSET);
        assert_ne!(words[0] as usize, compressed_len);
    }

    /// The data commands carry the compressed stream exactly: every byte, in order, and the last packet
    /// short rather than padded. **Trailing padding is worse here than on the plain path** -- bytes past
    /// a stream's end are not part of it, and an inflater may reject the whole thing.
    #[test]
    fn the_data_commands_carry_the_whole_compressed_stream_unpadded() {
        let image: Vec<u8> = (0..12_000u32).map(|n| (n % 251) as u8).collect();
        let expected = deflate::zlib(&image, deflate::Method::Fixed);
        let mut session = compressed_session_for(image.clone(), deflate::Method::Fixed);
        let (sent, done) = run_recording(&mut session, &crate::digest::md5_hex(&image));
        let mut carried = Vec::new();
        for (command, data) in &sent {
            if *command == Command::FlashDeflData as u8 {
                let declared = args(&data[..16])[0] as usize;
                assert_eq!(declared, data.len() - 16, "a packet declares the bytes it carries");
                carried.extend_from_slice(&data[16..]);
            }
        }
        assert_eq!(carried, expected, "the stream arrived byte for byte");
        assert!(matches!(done, Step::Done { .. }));
    }

    /// The verification digest covers the IMAGE's range in flash, not the compressed length and not the
    /// rounded erase extent. A digest over the compressed length would disagree for a reason that has
    /// nothing to do with the write; one over the rounded extent would include bytes the caller never
    /// supplied.
    #[test]
    fn the_verification_covers_the_image_range_not_the_transfer_or_the_erase() {
        let image = alloc::vec![0x5A; 5000];
        let mut session = compressed_session_for(image.clone(), deflate::Method::Fixed);
        let compressed_len = session.transfer_len();
        let (sent, _) = run_recording(&mut session, &crate::digest::md5_hex(&image));
        let (_, request) =
            sent.iter().rfind(|(command, _)| *command == Command::SpiFlashMd5 as u8).expect("sent");
        let words = args(request);
        assert_eq!(words[0], OFFSET);
        assert_eq!(words[1], image.len() as u32);
        assert_ne!(words[1] as usize, compressed_len);
        assert_ne!(words[1], 8192, "not the rounded erase extent");
    }

    /// The rounding itself, at the boundaries where an off-by-one lives -- and the plain path declaring
    /// the image's own length, padded only to a whole word and never rounded to a sector, because the
    /// same word means a different thing there.
    #[test]
    fn the_declared_extent_rounds_a_compressed_write_up_to_a_whole_sector() {
        for (length, expected) in [(1usize, 4096u32), (4095, 4096), (4096, 4096), (4097, 8192)] {
            let session =
                compressed_session_for(alloc::vec![0x11; length], deflate::Method::Fixed);
            assert_eq!(session.declared_extent(), expected, "a {length}-byte image");
            let plain = session_for(alloc::vec![0x11; length]);
            assert_eq!(
                plain.declared_extent(),
                length.next_multiple_of(4) as u32,
                "the plain path declares the image padded to a whole word, unrounded"
            );
        }
        let empty = compressed_session_for(Vec::new(), deflate::Method::Fixed);
        assert_eq!(empty.declared_extent(), 0);
    }

    /// **The rung that compresses nothing still drives the whole compressed path.** That is its entire
    /// purpose: it fails only if the command sequence or the declared sizes are wrong, so a rejection
    /// with it has one candidate cause instead of two.
    #[test]
    fn the_stored_method_drives_the_same_command_path() {
        let image: Vec<u8> = (0..9000u32).map(|n| (n % 13) as u8).collect();
        let mut session = compressed_session_for(image.clone(), deflate::Method::Stored);
        assert!(session.transfer_len() > image.len(), "storing costs a little rather than saving");
        let (sent, done) = run_recording(&mut session, &crate::digest::md5_hex(&image));
        assert!(sent.iter().any(|(command, _)| *command == Command::FlashDeflBegin as u8));
        assert!(sent.iter().all(|(command, _)| *command != Command::FlashBegin as u8));
        assert!(matches!(done, Step::Done { .. }));
    }

    /// The command order is the protocol's, and every command appears exactly where it should. The three digests
    /// before the declaration are of the same bytes, and see that the target reads its flash at all.
    #[test]
    fn a_write_issues_the_commands_in_order() {
        let image = alloc::vec![0xAB; 100];
        let mut session = session_for(image.clone());
        let truthful = crate::digest::md5_hex(&image);
        let (sent, done) = run(&mut session, &truthful);
        assert_eq!(
            sent,
            alloc::vec![
                Command::Sync as u8,
                Command::SpiAttach as u8,
                Command::SpiSetParams as u8,
                Command::SpiFlashMd5 as u8,
                Command::SpiFlashMd5 as u8,
                Command::SpiFlashMd5 as u8,
                Command::FlashBegin as u8,
                Command::FlashData as u8,
                Command::SpiFlashMd5 as u8,
            ]
        );
        assert_eq!(
            done,
            Step::Done { device_digest: truthful, encoding: DigestEncoding::AsciiHex }
        );
    }

    /// **THE ATTACH IS THE ROM LOADER's OWN EIGHT BYTES**, on both write paths: the connection word,
    /// then the legacy flash mode flag, both zero. The Serial Protocol document gives the ROM loader's
    /// request as 8 bytes, its second word the flag, normally zero. A 4-byte request is answered all
    /// the same, and the loader takes its flag from whatever its buffer held.
    #[test]
    fn the_attach_is_the_rom_loaders_eight_bytes_with_its_legacy_flag_zero() {
        let image = alloc::vec![0xAB; 5000];
        let plain = session_for(image.clone());
        let compressed = compressed_session_for(image.clone(), deflate::Method::Fixed);
        for mut session in [plain, compressed] {
            let (sent, _) = run_recording(&mut session, &crate::digest::md5_hex(&image));
            let attaches: Vec<&Vec<u8>> =
                sent.iter().filter(|(command, _)| *command == Command::SpiAttach as u8).map(|(_, data)| data).collect();
            assert_eq!(attaches, [&alloc::vec![0u8; 8]], "one attach, of two words, both zero");
        }
    }

    /// **NO END COMMAND: THE SESSION STAYS IN THE LOADER AND RESETS THE CHIP ITSELF.** The end
    /// command's word chooses between rebooting the chip (0) and running its user code (1); to stay
    /// in the loader it is not sent at all (the Serial Protocol document). The write is whole before
    /// it would come: the digest the loader reports reads the flash, and it is compared first.
    #[test]
    fn a_write_sends_no_end_command_and_closes_with_its_own_reset() {
        let image = alloc::vec![0xAB; 5000];
        let plain = session_for(image.clone());
        let compressed = compressed_session_for(image.clone(), deflate::Method::Fixed);
        for mut session in [plain, compressed] {
            let (sent, done) = run(&mut session, &crate::digest::md5_hex(&image));
            for end in [Command::FlashEnd as u8, Command::FlashDeflEnd as u8] {
                assert!(!sent.contains(&end), "{end:#04x} was sent: {sent:02x?}");
            }
            assert_eq!(sent.last(), Some(&(Command::SpiFlashMd5 as u8)), "the digest is the last request");
            assert!(matches!(done, Step::Done { .. }));
        }
    }

    /// **THE DEFECT THE COMPARISON EXISTS FOR, stated in a test.** Every block is acknowledged, every
    /// per-block checksum is accepted, and the flash contents are still wrong -- which is exactly the
    /// case the specification says the per-block checksum does not cover. A session that fetched the
    /// digest without comparing it would report [`Step::Done`] here, carrying the proof of its own
    /// failure in a field the caller was trusted to check.
    #[test]
    fn a_target_whose_flash_disagrees_is_a_failure_not_a_completed_write() {
        let image = alloc::vec![0xAB; 100];
        let mut session = session_for(image.clone());
        let wrong = crate::digest::md5_hex(&alloc::vec![0xAC; 100]);
        assert_eq!(wrong.len(), 32, "a wrong digest is the same shape as a right one");
        let (_, outcome) = run(&mut session, &wrong);
        assert_eq!(
            outcome,
            Step::Failed(Error::NotVerified {
                device: wrong,
                expected: crate::digest::md5_hex(&image),
            }),
            "a mismatch names both digests so a report can show them"
        );
    }

    /// Both digest encodings verify, because which one arrives is a property of the loader on the
    /// other end rather than something this crate chooses. The same image, the same session, two
    /// truthful answers in the two published forms.
    #[test]
    fn either_digest_encoding_verifies_and_says_which_it_was() {
        let image = alloc::vec![0x5A; 3];
        let written = whole_words(image.clone());
        for (reply, expected) in [
            (crate::digest::md5_hex(&written), DigestEncoding::AsciiHex),
            (crate::digest::md5(&written).to_vec(), DigestEncoding::Raw),
        ] {
            let mut session = session_for(image.clone());
            let (_, done) = run(&mut session, &reply);
            assert_eq!(done, Step::Done { device_digest: reply, encoding: expected });
        }
    }

    /// A digest of the right VALUE but the wrong LENGTH is not accepted -- which is what stops the
    /// two-encoding tolerance from becoming a way for a mis-sliced response to slip through. The
    /// hexadecimal form with two stray status bytes still attached is the concrete case, and it is the
    /// exact damage a wrong [`StatusLen`] does. The first digest that a session asks for shows it, before the write is
    /// declared.
    #[test]
    fn a_digest_with_status_bytes_still_attached_stops_the_session() {
        let image = alloc::vec![0x5A; 3];
        let mut mis_sliced = crate::digest::md5_hex(&image);
        mis_sliced.extend_from_slice(&[0x00, 0x00]);
        let mut session = session_for(image);
        let (sent, outcome) = run(&mut session, &mis_sliced);
        assert_eq!(outcome, Step::Failed(Error::Unexpected { command: Command::SpiFlashMd5 as u8, len: 34 }));
        assert!(!sent.contains(&(Command::FlashBegin as u8)), "nothing is erased: {sent:02x?}");
    }

    /// An image spanning several blocks sends one data command per block, and the LAST one is short
    /// rather than padded to a whole block -- padding would write bytes past the image, into flash the
    /// caller may be using for something else. The image itself is padded only to a whole word, so
    /// its last 7 bytes are sent as 8.
    #[test]
    fn the_last_block_is_short_not_padded() {
        let image_len = BLOCK * 2 + 7;
        let session = session_for(alloc::vec![0xCD; image_len]);
        assert_eq!(session.total_blocks(), 3);
        let mut lengths = Vec::new();
        for _ in 0..3 {
            let n = lengths.len();
            let (header, block) = session.block_parts(n);
            let declared = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
            lengths.push((declared as usize, block.len()));
        }
        assert_eq!(lengths, alloc::vec![(BLOCK, BLOCK), (BLOCK, BLOCK), (8, 8)]);
    }

    /// A target that never answers the establishing command fails with a reason a user can act on,
    /// after a bounded number of attempts -- not by hanging.
    #[test]
    fn a_silent_target_fails_as_no_response_rather_than_hanging() {
        let mut session = session_for(alloc::vec![0x00; 16]);
        for _ in 0..200 {
            match session.poll() {
                Step::Failed(problem) => {
                    assert_eq!(problem, Error::NoResponse);
                    return;
                }
                Step::Await { .. } => session.timeout(),
                _ => {}
            }
        }
        panic!("a silent target should have failed by now");
    }

    /// A rejection names the command and the error byte, so a caller reports WHICH step the target
    /// refused rather than "flashing failed".
    #[test]
    fn a_rejection_names_the_command_and_the_error() {
        let mut session = session_for(alloc::vec![0x00; 16]);
        loop {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => {
                    let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                    if body[1] == Command::Sync as u8 {
                        session.feed(&ok_response(Command::Sync as u8, &[], StatusLen::FOUR));
                    } else {
                        let mut packet = alloc::vec![0x01, body[1]];
                        packet.extend_from_slice(&4u16.to_le_bytes());
                        packet.extend_from_slice(&0u32.to_le_bytes());
                        packet.extend_from_slice(&[0x01, 0x05, 0x00, 0x00]);
                        session.feed(&crate::frame(&packet));
                    }
                }
                Step::Failed(problem) => {
                    assert_eq!(
                        problem,
                        Error::Rejected { command: Command::SpiAttach as u8, error: 0x05 }
                    );
                    return;
                }
                _ => {}
            }
        }
    }

    /// An image that would run past the end of the chip is refused BEFORE anything is written --
    /// a write that overruns has already erased whatever it reached.
    #[test]
    fn an_oversized_image_is_refused_before_the_first_byte_moves() {
        let mut session = Session::write_flash(
            Connector::UartBridge,
            Dialect::ESP32C6,
            FlashParams::serial_nor(1024),
            512,
            alloc::vec![0x00; 1024],
        );
        assert_eq!(
            session.poll(),
            Step::Failed(Error::DoesNotFit { end: 1536, capacity: 1024 })
        );
    }

    /// **A DEFECT SILICON FOUND: a data command's checksum covers the BLOCK, not the payload
    /// that carries it.** Computing it over both halves is refused, and refused with the target's
    /// checksum error -- which points at the arithmetic and says nothing about the extent, so the error
    /// actively misleads. The XOR fold made this worse than a random mistake would be: it is
    /// order-independent, so the wrong extent still produces a stable, plausible-looking byte.
    ///
    /// Asserted by recovering the checksum from the emitted frame and requiring it to equal the fold
    /// over the block, AND to differ from the fold over the whole payload. The second half is the red
    /// proof: without it, a session that checksummed everything would pass.
    #[test]
    fn a_data_command_checksums_the_block_and_not_its_header_words() {
        let image: Vec<u8> = (0..(BLOCK + 100)).map(|i| (i % 253) as u8).collect();
        let session = session_for(image);
        let (header, block) = session.block_parts(1);
        assert!(header.iter().any(|&b| b != 0), "the header words must not be all zero");

        let framed = crate::data_request(Command::FlashData, &header, block);
        let body = crate::unescape(&framed[1..framed.len() - 1]);
        let carried = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);

        let over_block = u32::from(crate::checksum(block));
        let mut whole = header.clone();
        whole.extend_from_slice(block);
        let over_everything = u32::from(crate::checksum(&whole));

        assert_eq!(carried, over_block, "the checksum is the fold over the block");
        assert_ne!(
            over_block, over_everything,
            "the two extents must differ here, or this test proves nothing"
        );
        assert_eq!(
            usize::from(u16::from_le_bytes([body[2], body[3]])),
            header.len() + block.len(),
            "the declared length covers the header words too"
        );
    }

    /// **A DEFECT SILICON FOUND: some parts want a fifth argument word on the write
    /// declaration.** Four words are refused as an invalid message, which names nothing about counts.
    /// Both arms are asserted, because sending five to a part that wants four is the same mistake in
    /// the other direction.
    #[test]
    fn the_write_declaration_follows_the_dialect_on_its_argument_count() {
        let image = alloc::vec![0x11; 10];
        for (takes_fifth, expected_words) in [(true, 5), (false, 4)] {
            let session = Session::write_flash(
                Connector::UartBridge,
                Dialect { flash_begin_takes_fifth_word: takes_fifth, ..Dialect::ESP32C6 },
                FlashParams::serial_nor(8 * 1024 * 1024),
                0x20_0000,
                image.clone(),
            );
            let args = session.flash_begin_args();
            assert_eq!(
                args.len(),
                expected_words * 4,
                "flash_begin_takes_fifth_word = {takes_fifth} means {expected_words} words"
            );
            assert_eq!(
                u32::from_le_bytes([args[0], args[1], args[2], args[3]]),
                12,
                "the declared size stays first"
            );
        }
    }

    /// **THE DEFECT SILICON FOUND, and no host-side test could have.** A real target answers ONE
    /// establishing command EIGHT times; the first reply advances the session, and the surplus seven
    /// arrive while the next command is outstanding. A test target that answers each request once does
    /// not have surplus replies, so this shape exists only against a part.
    ///
    /// The session must survive it, and this drives the whole prologue with a target that behaves the
    /// way the measured one does.
    #[test]
    fn surplus_answers_to_the_establishing_command_do_not_desynchronize_the_session() {
        let image = alloc::vec![0x77; 32];
        let truthful = crate::digest::md5_hex(&image);
        let mut session = session_for(image);
        let mut saw_attach = false;
        for _ in 0..10_000 {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => {
                    let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                    let command = body[1];
                    if command == Command::Sync as u8 {
                        let mut burst = Vec::new();
                        for _ in 0..8 {
                            burst.extend_from_slice(&ok_response(
                                Command::Sync as u8,
                                &[],
                                StatusLen::FOUR,
                            ));
                        }
                        session.feed(&burst);
                        continue;
                    }
                    if command == Command::SpiAttach as u8 {
                        saw_attach = true;
                    }
                    let payload: &[u8] =
                        if command == Command::SpiFlashMd5 as u8 { &truthful } else { &[] };
                    let mut packet = alloc::vec![0x01, command];
                    packet.extend_from_slice(&((payload.len() + 4) as u16).to_le_bytes());
                    packet.extend_from_slice(&0u32.to_le_bytes());
                    packet.extend_from_slice(payload);
                    packet.extend_from_slice(&[0u8; 4]);
                    session.feed(&crate::frame(&packet));
                }
                Step::Done { .. } => {
                    assert!(saw_attach, "the session reached the attach it was stopping before");
                    return;
                }
                Step::Failed(problem) => {
                    panic!("surplus sync replies must not stop the session: {problem:?}")
                }
                Step::Do(_) | Step::Await { .. } => {}
                other => panic!("a write session ended as another job: {other:?}"),
            }
        }
        panic!("session did not finish");
    }

    /// An answer to a command that is not outstanding desynchronizes the conversation, and that is
    /// reported distinctly from a corrupt packet -- the remedies differ. **Tolerating a late `Sync`
    /// must not widen into tolerating anything**, so this stays and uses a different opcode.
    #[test]
    fn an_answer_to_the_wrong_command_is_out_of_step() {
        let mut session = session_for(alloc::vec![0x00; 16]);
        loop {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => {
                    let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                    if body[1] == Command::Sync as u8 {
                        session.feed(&ok_response(Command::Sync as u8, &[], StatusLen::FOUR));
                    } else {
                        session.feed(&ok_response(Command::FlashEnd as u8, &[], StatusLen::FOUR));
                    }
                }
                Step::Failed(Error::OutOfStep { expected, got }) => {
                    assert_eq!(expected, Command::SpiAttach as u8);
                    assert_eq!(got, Command::FlashEnd as u8);
                    return;
                }
                Step::Failed(other) => panic!("wrong failure: {other:?}"),
                _ => {}
            }
        }
    }

    /// The session resets the part into download mode before speaking, and back into flash when done,
    /// so a caller that drives it to completion leaves a running board rather than a parked one.
    #[test]
    fn a_session_brackets_the_write_with_resets() {
        let image = alloc::vec![0x00; 16];
        let truthful = crate::digest::md5_hex(&image);
        let mut session = session_for(image);
        let mut signals_before_sync = 0;
        let mut saw_sync = false;
        let mut signals_after_end = 0;
        let (mut wrote, mut saw_end) = (false, false);
        for _ in 0..10_000 {
            match session.poll() {
                Step::Do(Action::SetDtr(_) | Action::SetRts(_)) => {
                    if !saw_sync {
                        signals_before_sync += 1;
                    } else if saw_end {
                        signals_after_end += 1;
                    }
                }
                Step::Do(Action::Write(bytes)) => {
                    let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                    let command = body[1];
                    if command == Command::Sync as u8 {
                        saw_sync = true;
                    }
                    wrote |= command == Command::FlashData as u8;
                    saw_end |= wrote && command == Command::SpiFlashMd5 as u8;
                    let payload: &[u8] =
                        if command == Command::SpiFlashMd5 as u8 { &truthful } else { &[] };
                    let mut packet = alloc::vec![0x01, command];
                    packet.extend_from_slice(&((payload.len() + 4) as u16).to_le_bytes());
                    packet.extend_from_slice(&0u32.to_le_bytes());
                    packet.extend_from_slice(payload);
                    packet.extend_from_slice(&[0u8; 4]);
                    session.feed(&crate::frame(&packet));
                }
                Step::Do(_) | Step::Await { .. } => {}
                Step::Done { .. } => break,
                Step::Failed(problem) => panic!("unexpected failure: {problem:?}"),
                other => panic!("a write session ended as another job: {other:?}"),
            }
        }
        assert!(signals_before_sync >= 4, "a reset into download mode precedes the first command");
        assert!(signals_after_end >= 3, "a reset back into flash follows the last one");
    }

    /// **A SESSION IS VERIFIED FROM THE MOMENT THE ROM's DIGEST MATCHES, AND STAYS SO THROUGH ITS
    /// CLOSING RESET**, so a host whose port fails during that reset can still say the image was
    /// written and verified; a digest that does not match never makes it so.
    #[test]
    fn a_session_is_verified_once_the_digest_matches_and_through_its_closing_reset() {
        let image = alloc::vec![0x5A; 6000];
        for (digest, verifies) in [(crate::digest::md5_hex(&image), true), (crate::digest::md5_hex(b"other"), false)] {
            let mut session = compressed_session_for(image.clone(), deflate::Method::Fixed);
            let mut during_reset = Vec::new();
            let (mut wrote, mut answered, mut ended) = (false, false, false);
            let outcome = loop {
                assert!(!session.verified() || verifies, "a digest that does not match never verifies");
                assert!(answered || !session.verified(), "nothing is verified before the ROM's digest arrives");
                match session.poll() {
                    Step::Do(Action::Write(bytes)) => {
                        let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                        let command = body[1];
                        wrote |= command == Command::FlashDeflData as u8;
                        ended |= wrote && command == Command::SpiFlashMd5 as u8;
                        let payload: &[u8] = if command == Command::SpiFlashMd5 as u8 { &digest } else { &[] };
                        session.feed(&ok_response(command, payload, StatusLen::FOUR));
                        answered |= wrote && command == Command::SpiFlashMd5 as u8;
                    }
                    Step::Do(_) if ended => during_reset.push(session.verified()),
                    Step::Do(_) | Step::Await { .. } => {}
                    done => break done,
                }
            };
            assert_eq!(matches!(outcome, Step::Done { .. }), verifies);
            assert_eq!(session.verified(), verifies);
            if verifies {
                assert!(!during_reset.is_empty() && during_reset.iter().all(|verified| *verified), "{during_reset:?}");
            }
        }
    }

    /// **EACH ERROR READS AS A SENTENCE THAT NAMES WHAT HAPPENED**: the command by its name in the
    /// specification and its opcode, the ROM's error code and what it means, and both digests.
    #[test]
    fn each_error_reads_as_a_sentence_naming_what_happened() {
        let said = |error: Error| alloc::format!("{error}");
        let rejected = said(Error::Rejected { command: Command::FlashDeflBegin as u8, error: 0x0B });
        for part in ["FLASH_DEFL_BEGIN (0x10)", "0x0b", "could not be inflated"] {
            assert!(rejected.contains(part), "{part}: {rejected}");
        }
        assert!(said(Error::Rejected { command: 0x99, error: 0x42 }).contains("opcode 0x99"));
        assert!(said(Error::Rejected { command: 0x99, error: 0x42 }).contains("not a code this loader documents"));
        let out_of_step = said(Error::OutOfStep { expected: Command::SpiAttach as u8, got: Command::SpiFlashMd5 as u8 });
        assert!(out_of_step.contains("answered SPI_FLASH_MD5 (0x13) while SPI_ATTACH (0x0d)"), "{out_of_step}");
        let hex = crate::digest::md5_hex(b"image");
        let raw = crate::digest::md5(b"flash");
        let mismatch = said(Error::NotVerified { device: raw.to_vec(), expected: hex.clone() });
        let raw_hex: alloc::string::String = raw.iter().map(|byte| alloc::format!("{byte:02x}")).collect();
        assert!(mismatch.contains(&raw_hex), "a raw digest is shown in hexadecimal: {mismatch}");
        assert!(mismatch.contains(core::str::from_utf8(&hex).unwrap()), "a hexadecimal one as itself: {mismatch}");
        let fit = said(Error::DoesNotFit { end: 0x80_0100, capacity: 8 * 1024 * 1024 });
        assert!(fit.contains("0x800100") && fit.contains("8388608 B"), "{fit}");
        assert!(said(Error::NoResponse).contains("download mode"));
        let differ = said(Error::ReadsDiffer { len: 65536 });
        assert!(differ.contains("65536 bytes") && differ.contains("off its power"), "{differ}");
        assert!(said(Error::Malformed(ResponseError::LengthMismatch)).contains("declares"));
    }

    /// **A CHIP WHOSE ROW DOES NOT SAY HOW ITS ROM SPEAKS THE PROTOCOL HAS NO DIALECT**, and the
    /// refusal names the chip and the fact the table lacks, as for the ESP32-S31's row without its
    /// serial group; the ESP32-C6's row gives the dialect it had.
    #[test]
    fn a_chip_whose_row_does_not_say_how_its_rom_speaks_has_no_dialect() {
        let no_serial = lamella_esp_chip::EspChip { rom_serial: None, ..lamella_esp_chip::ESP32_S31 };
        let refused = Dialect::of(&no_serial).unwrap_err();
        assert_eq!(refused, NoDialect { chip: "ESP32-S31" });
        assert_eq!(
            refused.to_string(),
            "the chip table does not say how the ESP32-S31's ROM speaks the serial download protocol"
        );
        let c6 = Dialect {
            status_len: StatusLen(4),
            flash_begin_takes_fifth_word: true,
            rtc_watchdog: Some(0x600B_1C00),
            revision: lamella_esp_chip::ESP32_C6.revision,
            flash_supply: None,
        };
        assert_eq!(Dialect::of(&lamella_esp_chip::ESP32_C6), Ok(c6));
    }

    /// A framed success response to `command` that carries `value` in its value word and `data` after
    /// it, with four status bytes.
    fn answer_with(command: u8, value: u32, data: &[u8]) -> Vec<u8> {
        let mut packet = alloc::vec![0x01, command];
        packet.extend_from_slice(&((data.len() + 4) as u16).to_le_bytes());
        packet.extend_from_slice(&value.to_le_bytes());
        packet.extend_from_slice(data);
        packet.extend_from_slice(&[0u8; 4]);
        crate::frame(&packet)
    }

    /// Drives a session against a target that answers each request only once the session has asked
    /// to wait for it, and returns each wait it asked for, with the opcode of the request it waited
    /// on. Every answer is a success; the digest's carries `digest`.
    fn run_waits(session: &mut Session, digest: &[u8]) -> (Vec<(u8, u32)>, Step) {
        let mut waits = Vec::new();
        let mut pending: Option<(u8, Vec<u8>)> = None;
        for _ in 0..100_000 {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => {
                    let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                    let command = body[1];
                    let payload: &[u8] = if command == Command::SpiFlashMd5 as u8 { digest } else { &[] };
                    pending = Some((command, answer_with(command, 0, payload)));
                }
                Step::Do(_) => {}
                Step::Await { timeout_ms } => {
                    let (command, answer) = pending.take().expect("a wait follows a request");
                    waits.push((command, timeout_ms));
                    session.feed(&answer);
                }
                done => return (waits, done),
            }
        }
        panic!("session did not finish");
    }

    /// **THE DIGEST's ANSWER WAIT GROWS WITH THE IMAGE**: the ROM reads back every byte of the image
    /// to hash it before it answers, so the session waits for that answer [`ANSWER_WAIT_MS`] plus
    /// [`DIGEST_WAIT_MS_PER_MIB`] for each MiB of the image, at least twice the time the slowest ROM
    /// measured takes to hash it. Every other answer of the write but the declaration's, whose wait
    /// grows with the region it declares, keeps its fixed wait.
    #[test]
    fn the_digests_answer_wait_grows_with_the_image() {
        for len in [64 * 1024, 1_718_836, 4 * 1024 * 1024] {
            let image: Vec<u8> = (0..len).map(|index| (index * 7 + 3) as u8).collect();
            let digest = crate::digest::md5_hex(&image);
            let mut session = session_for(image);
            let (waits, done) = run_waits(&mut session, &digest);
            assert!(matches!(done, Step::Done { .. }), "{len} bytes: {done:?}");
            let digest_wait = waits
                .iter()
                .rfind(|(command, _)| *command == Command::SpiFlashMd5 as u8)
                .map(|(_, wait)| *wait)
                .expect("the digest was asked for");
            let measured_ms = len as u64 * 1_930 / (1024 * 1024);
            assert!(
                u64::from(digest_wait) >= 3_000 + 2 * measured_ms,
                "{len} bytes: the digest's answer wait is {digest_wait} ms"
            );
            let grown = [Command::SpiFlashMd5, Command::Sync, Command::FlashBegin, Command::FlashDeflBegin].map(|c| c as u8);
            for (command, wait) in &waits {
                if !grown.contains(command) {
                    assert_eq!(*wait, 3_000, "{len} bytes: the answer wait for {command:#04x}");
                }
            }
        }
    }

    /// **THE DECLARATION's ANSWER WAIT GROWS WITH THE ERASE IT DECLARES**: a ROM may erase the whole
    /// region a write declares before it answers the declaration, so the session waits for that answer
    /// [`ANSWER_WAIT_MS`] plus [`ERASE_WAIT_MS_PER_BLOCK`] for each block of [`ERASE_BLOCK_BYTES`] the
    /// declared region reaches, about the longest a flash takes to erase such a block by its own
    /// description (SFDP), on the plain path and the compressed one.
    #[test]
    fn the_declarations_answer_wait_grows_with_the_erase_it_declares() {
        const BLOCK_BYTES: u64 = 64 * 1024;
        for len in [4096, 64 * 1024, 1_718_836, 4 * 1024 * 1024] {
            let image: Vec<u8> = (0..len).map(|index| (index * 5 + 1) as u8).collect();
            let digest = crate::digest::md5_hex(&image);
            for compressed in [false, true] {
                let mut session = if compressed {
                    compressed_session_for(image.clone(), deflate::Method::Fixed)
                } else {
                    session_for(image.clone())
                };
                let (waits, done) = run_waits(&mut session, &digest);
                assert!(matches!(done, Step::Done { .. }), "{len} bytes: {done:?}");
                let begin = if compressed { Command::FlashDeflBegin } else { Command::FlashBegin } as u8;
                let begin_wait =
                    waits.iter().find(|(command, _)| *command == begin).map(|(_, wait)| *wait).expect("declared");
                let extent = if compressed { (len as u64).div_ceil(4096) * 4096 } else { len as u64 };
                let first = u64::from(OFFSET) / BLOCK_BYTES;
                let blocks = (u64::from(OFFSET) + extent).div_ceil(BLOCK_BYTES) - first;
                assert!(
                    u64::from(begin_wait) >= 3_000 + 2_000 * blocks,
                    "{len} bytes, compressed {compressed}: the declaration's answer wait is {begin_wait} ms for {blocks} blocks"
                );
            }
        }
    }

    /// **A SESSION SAYS WHICH REQUEST's ANSWER IT AWAITS, AND COUNTS THE ANSWERS IT ACCEPTS**, so the
    /// host that carries its bytes can time each answer: after each request it writes, the request
    /// outstanding is that one, and every answer it takes moves the count on by one. Nothing is
    /// outstanding before the stream is established or after the write is done.
    #[test]
    fn a_session_says_which_answer_it_awaits_and_counts_the_answers_it_takes() {
        let image = alloc::vec![0x3c; 9000];
        let digest = crate::digest::md5_hex(&image);
        let mut session = session_for(image);
        assert_eq!(session.outstanding(), None, "nothing is outstanding while the reset runs");
        let mut written = 0;
        for _ in 0..10_000 {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => {
                    let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                    let command = body[1];
                    assert_eq!(session.outstanding().map(|c| c as u8), Some(command), "the request just written");
                    assert_eq!(session.answers_accepted(), written, "one answer taken for each request before");
                    written += 1;
                    let payload: &[u8] = if command == Command::SpiFlashMd5 as u8 { &digest } else { &[] };
                    session.feed(&answer_with(command, 0, payload));
                }
                Step::Do(_) | Step::Await { .. } => {}
                done => {
                    assert!(matches!(done, Step::Done { .. }), "{done:?}");
                    break;
                }
            }
        }
        assert_eq!(session.answers_accepted(), written, "every request's answer was taken");
        assert_eq!(session.outstanding(), None, "nothing is outstanding once the write is done");
    }

    /// **AN ANSWER's VALUE WORD IS READ ONLY FROM A REGISTER READ**: the ESP32-S31's ROM carries the
    /// last register read's value in every later answer, where the protocol's document says the word
    /// is zero. A write and an identification each complete against such a ROM: the identity comes
    /// from the register reads' own answers, and nothing reads the value word of any other answer.
    #[test]
    fn a_rom_that_repeats_its_last_register_value_in_every_answer_still_writes_and_identifies() {
        let registers: [(u32, u32); 3] =
            [(0x2071_5050, 0x04D0_C458), (0x2071_5054, 0xFFFE_1C29), (0x2071_505C, 0x8800_0000)];
        let drive = |session: &mut Session, digest: &[u8]| {
            let mut stale = 0x8800_0000_u32;
            for _ in 0..10_000 {
                match session.poll() {
                    Step::Do(Action::Write(bytes)) => {
                        let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                        let (command, data) = (body[1], args(&body[8..]));
                        if command == Command::ReadReg as u8 {
                            let word = registers.iter().find(|(at, _)| data.first() == Some(at)).map_or(0, |(_, word)| *word);
                            stale = word;
                            session.feed(&answer_with(command, word, &[]));
                        } else {
                            let security = security_of(32);
                            let payload: &[u8] = match Command::from_opcode(command) {
                                Some(Command::SpiFlashMd5) => digest,
                                Some(Command::GetSecurityInfo) => &security,
                                _ => &[],
                            };
                            session.feed(&answer_with(command, stale, payload));
                        }
                    }
                    Step::Do(_) | Step::Await { .. } => {}
                    done => return done,
                }
            }
            panic!("session did not finish");
        };
        let image = alloc::vec![0x5a; 8192];
        let digest = crate::digest::md5_hex(&image);
        let done = drive(&mut session_for(image), &digest);
        assert!(matches!(done, Step::Done { .. }), "the write: {done:?}");
        let dialect = Dialect::of(&lamella_esp_chip::ESP32_S31).unwrap();
        let mut identify = Session::identify(Connector::ChipUsbSerial, &lamella_esp_chip::ESP32_S31, dialect);
        assert_eq!(
            drive(&mut identify, &[]),
            Step::Identified {
                mac: [0x1C, 0x29, 0x04, 0xD0, 0xC4, 0x58],
                revision: (0, 0),
                security: SecurityInfo { flags: 0, flash_crypt_count: 0, chip_id: 32 },
            },
            "the identification"
        );
    }

    /// What a [`WordRom`] leaves past the data in the last word it writes: what the ESP32-S31's ROM
    /// left after a 4,349 B image, three bytes found nowhere in that image.
    const STALE: [u8; 3] = [0x63, 0x93, 0x05];

    /// The flash a [`WordRom`] holds from [`OFFSET`].
    const ROM_FLASH: usize = 0x1_0000;

    /// **A ROM THAT WRITES FLASH IN WHOLE 4-BYTE WORDS, AS THE ESP32-S31's DOES.** It holds
    /// [`ROM_FLASH`] bytes of flash from [`OFFSET`], found holding A5h. A write declaration erases to
    /// FFh the sectors it reaches; the data commands' blocks are kept, and on the compressed path the
    /// stream they make is inflated; what arrived is programmed as NOR flash programs, by clearing
    /// bits, in whole words, so a last partial word is completed with what the ROM's buffer held past
    /// the data ([`STALE`]). The digest request is answered with the MD5 of the range it names, read
    /// from this flash.
    struct WordRom {
        flash: Vec<u8>,
        /// The declaration's offset, once one has come.
        begun: Option<u32>,
        compressed: bool,
        received: Vec<u8>,
        programmed: bool,
    }

    impl WordRom {
        fn new() -> WordRom {
            WordRom { flash: alloc::vec![0xA5; ROM_FLASH], begun: None, compressed: false, received: Vec::new(), programmed: false }
        }

        /// Where `address` lies in this ROM's flash, which must hold it.
        fn at(address: u32) -> usize {
            let at = address.checked_sub(OFFSET).expect("an address below the flash this ROM holds") as usize;
            assert!(at <= ROM_FLASH, "an address past the flash this ROM holds");
            at
        }

        /// The answer to the request `command`, whose packet is `body`.
        fn answer(&mut self, command: u8, body: &[u8]) -> Vec<u8> {
            let words = args(&body[8..]);
            if command == Command::FlashBegin as u8 || command == Command::FlashDeflBegin as u8 {
                let (extent, offset) = (words[0], words[3]);
                let reach = WordRom::at(offset + extent.div_ceil(4096) * 4096);
                self.flash[WordRom::at(offset)..reach].fill(0xFF);
                self.begun = Some(offset);
                self.compressed = command == Command::FlashDeflBegin as u8;
            } else if command == Command::FlashData as u8 || command == Command::FlashDeflData as u8 {
                self.received.extend_from_slice(&body[24..]);
            } else if command == Command::SpiFlashMd5 as u8 && self.begun.is_none() {
                return ok_response(command, &crate::digest::md5_hex(b"the flash's start"), StatusLen::FOUR);
            } else if command == Command::SpiFlashMd5 as u8 {
                self.program();
                let start = WordRom::at(words[0]);
                let digest = crate::digest::md5_hex(&self.flash[start..start + words[1] as usize]);
                return ok_response(command, &digest, StatusLen::FOUR);
            }
            ok_response(command, &[], StatusLen::FOUR)
        }

        /// Programs what arrived, once, in whole words.
        fn program(&mut self) {
            if core::mem::replace(&mut self.programmed, true) {
                return;
            }
            let offset = self.begun.expect("data before a declaration");
            let mut data =
                if self.compressed { crate::deflate::tests::inflate(&self.received) } else { self.received.clone() };
            let whole = data.len().next_multiple_of(4);
            data.extend(STALE.iter().cycle().take(whole - data.len()));
            let start = WordRom::at(offset);
            for (byte, new) in self.flash[start..start + whole].iter_mut().zip(&data) {
                *byte &= new;
            }
        }
    }

    /// Drives `session` to its end against `rom`.
    fn run_against(session: &mut Session, rom: &mut WordRom) -> Step {
        for _ in 0..10_000 {
            match session.poll() {
                Step::Do(Action::Write(bytes)) => {
                    let body = crate::unescape(&bytes[1..bytes.len() - 1]);
                    let answer = rom.answer(body[1], &body);
                    session.feed(&answer);
                }
                Step::Do(_) | Step::Await { .. } => {}
                done => return done,
            }
        }
        panic!("session did not finish");
    }

    /// A 4,349 B image: one byte past a whole number of words, as the S31's first write was.
    fn odd_image() -> Vec<u8> {
        (0..4349_u32).map(|n| (n * 7 + 3) as u8).collect()
    }

    /// **A WRITE LEAVES FFh AFTER THE IMAGE's LAST BYTE, TO THE END OF ITS SECTOR, ON A ROM THAT WRITES
    /// WHOLE WORDS**: a 4,349 B image is written through each path into flash found holding A5h, and
    /// the write verifies. The image's bytes follow the declaration's offset, FFh follows them to the
    /// end of the last sector the image reaches, and the flash past that sector is as found.
    #[test]
    fn a_write_leaves_ffh_after_the_image_on_a_rom_that_writes_whole_words() {
        let image = odd_image();
        for compressed in [false, true] {
            let mut session = if compressed {
                compressed_session_for(image.clone(), deflate::Method::Fixed)
            } else {
                session_for(image.clone())
            };
            let mut rom = WordRom::new();
            let done = run_against(&mut session, &mut rom);
            assert!(matches!(done, Step::Done { .. }), "compressed {compressed}: the write verifies: {done:?}");
            assert_eq!(&rom.flash[..image.len()], image.as_slice(), "compressed {compressed}: the image");
            let past = &rom.flash[image.len()..0x2000];
            assert!(
                past.iter().all(|byte| *byte == 0xFF),
                "compressed {compressed}: FFh after the image to its sector's end, where the first bytes are {:02x?}",
                &past[..4]
            );
            assert!(rom.flash[0x2000..].iter().all(|byte| *byte == 0xA5), "compressed {compressed}: past the sector, as found");
        }
    }

    /// **THE DECLARATION, THE DATA AND THE DIGEST COVER THE IMAGE PADDED WITH FFh TO A WHOLE WORD**, on
    /// the plain path where each is the image's own length: a 4,349 B image is declared, sent and
    /// hashed as 4,352 B whose last three are FFh, and an 8,192 B image, already whole words, as itself.
    #[test]
    fn the_declaration_the_data_and_the_digest_cover_the_image_padded_to_a_whole_word() {
        for (image, padded) in [(odd_image(), 4352_usize), (alloc::vec![0x5A; 8192], 8192)] {
            let mut whole = image.clone();
            whole.resize(padded, 0xFF);
            let (sent, done) = run_recording(&mut session_for(image.clone()), &crate::digest::md5_hex(&whole));
            assert!(matches!(done, Step::Done { .. }), "{} B: the write verifies against the padded image: {done:?}", image.len());
            let begin = sent.iter().find(|(command, _)| *command == Command::FlashBegin as u8).expect("a declaration");
            assert_eq!(args(&begin.1)[0] as usize, padded, "{} B: the declared size", image.len());
            let data: Vec<u8> = sent
                .iter()
                .filter(|(command, _)| *command == Command::FlashData as u8)
                .flat_map(|(_, body)| body[16..].to_vec())
                .collect();
            assert_eq!(data, whole, "{} B: the data", image.len());
            let digest = sent.iter().rfind(|(command, _)| *command == Command::SpiFlashMd5 as u8).expect("a digest request");
            assert_eq!(args(&digest.1)[..2], [OFFSET, padded as u32], "{} B: the range hashed", image.len());
        }
    }
}

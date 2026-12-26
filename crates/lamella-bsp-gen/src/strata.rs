//! The v2 strata dialect and its emitters.

use crate::boards::{board_dirs, BOARDS_DIR};
use crate::{brackets_open, err, format_int, pascal, strip_comment, Calibration, Channel, Fact, Field, Int, RawValue, Step, StepValue, ValueCursor};


/// One register of a block: a block-relative offset, an access width, and its fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockRegister {
    /// The register name (the `[registers.*]` key).
    pub name: String,
    /// The byte offset within the block (instance-base-relative).
    pub offset: Int,
    /// The access width in bits: 8, 16, or 32 (widths are data, not prose).
    pub width: u32,
    /// The declared fields, in table order.
    pub fields: Vec<Field>,
}

/// A block-layout table: what one IP block looks like, independent of where it sits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockTable {
    /// The owning family id.
    pub family: String,
    /// The block id (`sercom`, `port`, `gclk`, `pm`).
    pub block: String,
    /// The block mode when modes reinterpret registers (`usart`); empty otherwise.
    pub mode: String,
    /// Registers, in table order.
    pub registers: Vec<BlockRegister>,
    /// Block-scoped constants (mode magic, function-letter values), in table order.
    pub constants: Vec<(String, Int)>,
    /// Driver-supplied parameters: name -> the table's prose contract.
    pub parameters: Vec<(String, String)>,
    /// Block-LOCAL sequences (every step touches a block register), in table order.
    pub sequences: Vec<(String, Vec<Step>)>,
    /// Facts-as-data (`[facts]`): chip/electrical facts conversions read, for channel-muxed
    /// blocks. BOARD facts do NOT ride here -- a board's reference rail is board truth and
    /// rides its adc binding.
    pub facts: Vec<(String, Fact)>,
    /// Channel-indexed input map (`[[channels]]`), in table order.
    pub channels: Vec<Channel>,
    /// Declarative calibration records (`[calibration.*]`): form + integer coefficients,
    /// never an expression language.
    pub calibrations: Vec<Calibration>,
    /// What a word of this block's array reads as when ERASED, for a flash block.
    ///
    /// REQUIRED of a flash block and refused on any other, because it is a property of the
    /// CONTROLLER rather than of a die: it does not vary by package, density or ordering code,
    /// which is what a parts row is for. Stating it once per BLOCK means a part inherits it by
    /// naming its block, and a family that ever splits gets a NEW block rather than a per-part
    /// override, so the split is visible.
    ///
    /// DELIBERATELY NOT DEFAULTED. Most flash controllers erase to ones and some erase to zero,
    /// so a default would be silently wrong wherever the minority case holds -- and that is the
    /// direction nobody checks.
    pub erased_value: Option<Int>,
    /// How many bytes this block's controller programs in ONE operation, for a flash block.
    ///
    /// The number of bytes a single program command commits, and the alignment it requires: a
    /// controller either performs that operation or does not, so a consumer can place a value it
    /// needs to appear all-at-once inside one unit. It ranges from 2 bytes on an STM32F0 to 512 on
    /// a SAM4S, and 32 on an STM32H7 whose flash word additionally cannot be programmed twice.
    ///
    /// What it is for, since a number with no consumer becomes a ritual. A record whose presence
    /// must survive losing power mid-write is laid out across at least TWO of these, with the
    /// value that makes it valid alone in the last one and programmed last -- so a torn write
    /// leaves that value absent and the record reads as not there, rather than as half of a record
    /// that claims to be whole. The older rule, "pad the record to one write unit and program the
    /// magic last", has no "last" wherever the unit is as large as the record.
    ///
    /// REQUIRED and NOT DEFAULTED, for the same reason as `erased_value`: the values that would
    /// have to be guessed differ by a factor of 256 between one controller and another, and a
    /// guess is wrong silently -- a record laid out for a 4-byte unit on a 32-byte part fits
    /// entirely in one unit and loses the property it was laid out to have.
    ///
    /// WARNING: it is a BLOCK fact only where the array is ON the die. A part whose program store
    /// is an external SPI-NOR chip has no answer here that is a property of the part, and gets no
    /// flash block at all rather than a plausible 256.
    pub write_unit: Option<Int>,
    /// The languages this block's layout is emitted in, when its table narrows them (`emit`);
    /// `None` emits it in every language its family emits.
    ///
    /// It is for a block that only native code reads, such as the clock a board's startup starts
    /// or the counter its clock reads. A board assembly compiles every C# layout of its family,
    /// and a deployed image pays for a constant no program reaches, so such a block is emitted in
    /// Rust alone.
    ///
    /// It only narrows. Naming a language the family does not emit is refused, and so is naming
    /// every language it does, so a block that carries the key is always a narrowed one.
    pub emit: Option<Vec<String>>,
}

impl BlockRegister {
    /// This register's field named `name`, when declared.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&Field> {
        self.fields.iter().find(|f| f.name == name)
    }
}

impl BlockTable {
    /// The register named `name`, when declared.
    #[must_use]
    pub fn register(&self, name: &str) -> Option<&BlockRegister> {
        self.registers.iter().find(|r| r.name == name)
    }

    /// Whether this block's table lets its layout be emitted in `language` (`csharp`, `rust` or
    /// `swift`). Whether the family emits that language at all is the family's to say.
    #[must_use]
    pub fn emits(&self, language: &str) -> bool {
        self.emit.as_ref().is_none_or(|list| list.iter().any(|named| named == language))
    }

    /// A `value` placed in register `register`'s field `field`, shifted and checked to fit.
    ///
    /// Composition goes through the TABLE's own field positions rather than through a shift
    /// written into the generator, so a field that moves in the manual moves the emitted word
    /// with it -- and a value too wide for its field is refused here rather than silently
    /// overwriting its neighbor, which is the failure mode of a hand-composed configuration word.
    pub fn place(&self, register: &str, field: &str, value: i64) -> Result<i64, String> {
        let Some(reg) = self.register(register) else {
            return Err(format!("block {}: no register '{register}'", self.block));
        };
        let Some(spec) = reg.field(field) else {
            return Err(format!("block {}: register {register} has no field '{field}'", self.block));
        };
        let limit = 1i64 << spec.width;
        if value < 0 || value >= limit {
            return Err(format!(
                "block {}: {value} does not fit {register}.{field}, which is {} bit(s) wide",
                self.block, spec.width
            ));
        }
        Ok(value << spec.lsb)
    }

    /// The named block constant's value, when declared.
    #[must_use]
    pub fn constant(&self, name: &str) -> Option<i64> {
        self.constants.iter().find(|(n, _)| n == name).map(|(_, v)| v.value)
    }
}

/// One instance row: a placed block copy with the family's per-instance record values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceRow {
    /// The instance id (`sercom3`, `porta`), family-scoped.
    pub name: String,
    /// The block this instance places.
    pub block: String,
    /// The record values, in the family's declared record order. `-1` = does not apply.
    pub values: Vec<i64>,
    /// The pin-name port group this instance IS, when the family states it (`"C"` on a row that
    /// backs pins named `PC<n>`); empty when it states nothing. See [`InstanceRow::port_char`].
    ///
    /// Stated rather than guessed from the instance name. A control pin resolves to a port
    /// group's base address, and vendors do not agree on what that group is called: `PORTA`,
    /// `PORT0`, `GPIOA`, `PIOA`, `SIO` and `IO_MUX` all name one, and one of those is numbered
    /// where the rest are lettered. A derivation that pattern-matches the name has to grow by one
    /// arm per vendor and is wrong -- silently, at generation time -- for the vendor after that.
    /// One optional field per row costs a family that states nothing nothing.
    pub port: String,
}

impl InstanceRow {
    /// The port group this instance backs, lowercased to match [`split_pin`]; `None` when the
    /// row states none.
    #[must_use]
    pub fn port_char(&self) -> Option<char> {
        let mut chars = self.port.chars();
        let first = chars.next()?.to_ascii_lowercase();
        chars.next().is_none().then_some(first)
    }
}

/// The instance map: every placed block copy of a family.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstancesTable {
    /// The family id.
    pub family: String,
    /// The uniform record schema every row carries; `base` must be first.
    pub record: Vec<String>,
    /// The rows, in table order.
    pub rows: Vec<InstanceRow>,
}

impl InstancesTable {
    /// The row named `name`, when declared.
    #[must_use]
    pub fn row(&self, name: &str) -> Option<&InstanceRow> {
        self.rows.iter().find(|r| r.name == name)
    }

    /// A row's record value by field name (`base`, `gclk_core_id`, ...), when both exist.
    #[must_use]
    pub fn value(&self, row: &str, field: &str) -> Option<i64> {
        let at = self.record.iter().position(|f| f == field)?;
        self.row(row).and_then(|r| r.values.get(at).copied())
    }
}

/// The `instance` value a pin row states when NOTHING reaches the cell.
///
/// Reserved: an instance map may not place an instance under this name, so the value can never be
/// read as a routing target that happens to be spelled unusually.
pub const NO_CONTROLLER: &str = "none";

/// One pin-function row: pin x function -> (instance, signal), or -> nothing.
///
/// A row takes one of two shapes and every field of the shape it takes is required:
/// - ROUTED: `instance` names an instance the family places, `signal` names the cell's signal.
/// - UNROUTED: `instance = "none"` and there is no `signal`, because a cell that reaches no
///   controller has no signal to name.
///
/// The second shape exists because an absence and an omission are indistinguishable in a table
/// that has only one way to say neither. "No controller reaches this cell" is a fact somebody read
/// out of a pin table; a missing `instance` is a field somebody did not fill in. Rendered as the
/// same empty string they cannot be told apart, and they want opposite responses -- the first
/// wants to be believed, the second wants a datasheet opened. The costlier mistake is the silent
/// one: a cell believed to reach nothing is a cell nobody looks for a conflict on.
///
/// The unrouted shape is also the only one that cannot be checked by consequence. A routed row is
/// held to the binding that uses it and, past that, to silicon; a row saying nothing is here has
/// nothing downstream to disagree with it, so `source` is REQUIRED on it -- the citation is the
/// only check it will ever get. Same rule the `[sourcing]` tier holds a part to: a claim that
/// cannot be falsified by use has to carry its evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinRow {
    /// The pin name (`PA22`).
    pub pin: String,
    /// The mux function letter (`C`).
    pub function: String,
    /// The instance the (pin, function) cell routes to, or [`NO_CONTROLLER`].
    pub instance: String,
    /// The signal at that cell (`pad0`); empty on an unrouted row.
    pub signal: String,
    /// Where the row was read. Required on every row, and load-bearing on an unrouted one.
    pub source: String,
}

impl PinRow {
    /// True when the row states that no controller reaches the cell.
    #[must_use]
    pub fn is_unrouted(&self) -> bool {
        self.instance == NO_CONTROLLER
    }
}

/// The pin-function map (partial, append-only).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PinsTable {
    /// The family id.
    pub family: String,
    /// The rows, in table order.
    pub rows: Vec<PinRow>,
}

/// One part row: an orderable chip with its package, memory, (partial) pin set, and -- when the
/// family states one -- the core's instruction-set profile.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartRow {
    /// The part id (`atsamd21g18a`).
    pub part: String,
    /// The package name (documentation).
    pub package: String,
    /// Flash size in bytes.
    pub flash: i64,
    /// RAM size in bytes.
    pub ram: i64,
    /// Present pins, as names or inclusive same-port ranges (`PA12-PA15`).
    pub pins: Vec<String>,
    /// Whether `pins` is the package's WHOLE bonded GPIO set, as the row's sources state, rather
    /// than the pins its bindings use. Only a complete list can number a board's pins for
    /// `Lamella.Hardware.TargetBoard`: everything absent from it is absent from the silicon.
    pub pins_complete: bool,
    /// The part's PROCESSOR SOCKETS, in boot order, each with the architecture(s) it can run.
    /// Empty on a single-core part, where the `isa*` fields describe the one core.
    ///
    /// A socket rather than a core, and the distinction is forced by silicon rather than invented:
    /// some silicon lets each socket be an Arm core OR a RISC-V core, selected by a
    /// register, so "which core is in socket 1" is not a fixed property of the part. Listing the
    /// admissible architectures per socket states what the part offers; which one an image uses is
    /// a target's choice and is not a fact about the chip.
    ///
    /// This does not replace `isa`. That field is a RISC-V PROFILE whose consequences (register
    /// count, multiply path) are derived and checked from its letters. This is a core-architecture
    /// NAME, a coarser thing, and the two answer different questions -- so a part may state both,
    /// and a mistake in one is not caught by the other.
    pub cores: Vec<(String, Vec<String>)>,
    /// Whether the sockets reach ONE address space. `None` on a single-core part; REQUIRED once
    /// `cores` is stated, because it is half of the combinability test and a default would decide
    /// it silently.
    ///
    /// Shared memory is not sufficient for threading across cores, and the part that proves it
    /// is shipping silicon: sockets running DIFFERENT architectures can share memory and still need
    /// two separate program images. Same architecture AND shared memory is the condition; this
    /// field is only the second half.
    pub cores_share_memory: Option<bool>,
    /// Pins the part carries that a program may not use, each with the peripheral that owns it.
    ///
    /// Present and unavailable are different facts, and this field states the second. The
    /// present-list says a part has a pin; the pin map's unrouted shape says no controller reaches
    /// a (pin, function) cell. Neither says a pin is permanently owned by something inside the
    /// package, which is what a system-in-package states about the pins its integrated peripheral
    /// is wired through -- and those pins are present, so removing them from the present-list
    /// would be a second lie rather than a fix.
    ///
    /// The hazard is a board file, not a driver. A control line needs no pin-map row, so the
    /// unrouted shape is never consulted for one; without this field a board could bind an LED to
    /// a reserved pin, pass the present-list, pass the control-pin check, and emit a real port base
    /// and a real mask. The write lands on a pin the program does not own and the board does
    /// nothing -- the same silence as a board with no LED at all.
    ///
    /// Each entry is `pin = "owner"`. The owner is REQUIRED: "unavailable" stated alone cannot be
    /// told apart from a field somebody filled in wrongly, and naming what holds the pin is what
    /// lets a reader decide whether another part of the family carries the same restriction.
    pub reserved: Vec<(String, String)>,
    /// The pads each separately supplied rail powers, by rail (`vddio2 = ["PG2-PG15"]`), where the
    /// part isolates them at reset until software validates the rail. Empty for a part with none.
    ///
    /// A pad on such a rail is present and routed and still does nothing. It passes the pin list,
    /// its function cell and every mux check, and a write to it lands with no error, because the
    /// isolation sits between the pad and the rest of the chip. So the rail is a fact of its own,
    /// and a board whose pins touch one emits the rail's prerequisite.
    pub rails: Vec<(String, Vec<String>)>,
    /// The register field that validates each rail in [`rails`](Self::rails), as
    /// `instance.REGISTER.FIELD` (`pwr.CR2.IOSV`). Every rail names exactly one.
    pub rail_valid: Vec<(String, String)>,
    /// The core's instruction-set profile (`rv32ec`), lowercase; empty when the family has not
    /// stated one. A part that merely names its architecture tells a code generator nothing it
    /// can act on, so the two consequences a backend must respect are stated BESIDE the name and
    /// CHECKED against it -- see `isa_registers` and `isa_muldiv`.
    pub isa: String,
    /// The integer register count the profile gives (`16` for an RV32E core, `32` for RV32I);
    /// 0 when unstated. Not decoration: a register allocator whose pool assumes 32 emits
    /// references to registers the silicon does not have.
    pub isa_registers: i64,
    /// How multiply and divide are reached: `hardware` (the M extension), `multiply-only` (the
    /// Zmmul extension, which is M's multiply half WITHOUT divide), or `soft` (runtime routines
    /// for both); empty when unstated. Derived-and-verified against `isa` rather than trusted.
    ///
    /// The middle value is not a refinement, it is a case that really occurs: a core can have a
    /// `mul` instruction and no `div`, so a two-value field would have to call such a part either
    /// hardware (and emit a division that traps) or soft (and give up a multiply it has).
    pub isa_muldiv: String,
    /// The widest hardware floating-point the core implements: `double` (the D extension),
    /// `single` (F alone), or `soft` (neither -- floating point is library routines); empty when
    /// unstated. Derived-and-verified against `isa` rather than trusted.
    ///
    /// This records what the silicon has, not what a build emits. A part with an FPU may still be
    /// compiled soft-float deliberately -- for size, or to keep one image valid across a family
    /// whose members differ here -- so this field settles what is POSSIBLE and a profile knob
    /// settles what is CHOSEN. Reading it as permission to emit FP instructions would be a
    /// mistake in the other direction from ignoring it.
    pub isa_float: String,
    /// What the DEBUG PORT answers about ITSELF -- the SW-DP IDCODE / DPIDR -- or `None` where the
    /// part has no such port or nobody has read one.
    ///
    /// It names a port design and not a part. `0x0bc11477` is Arm's M0-class SW-DP: an STM32L0, an
    /// STM32C0 and a SAM D11 all answer it. `0x2ba01477` is answered by an nRF52833 and by every
    /// STM32 M3/M4. So this value narrows a search and NEVER concludes one, which is why it is a
    /// separate field from [`device_id`] rather than the two sharing a name.
    ///
    /// A part reached over a non-Arm debug transport has none -- the CH32V003 is a WCH single-wire
    /// part and the ESP32-C6 has a built-in USB-Serial-JTAG -- and states nothing here rather than
    /// a zero, because `0x00000000` is a value and "there is no such register" is not.
    pub dp_idcode: Option<Int>,
    /// The vendor register that answers about the SILICON rather than about the debug port, when
    /// one is recorded: `None` alongside [`device_id`], [`device_id_mask`] and
    /// [`device_id_identifies`], or all four together.
    ///
    /// The address is part of the fact and varies inside one vendor. ST keeps `DBGMCU_IDCODE` at a
    /// peripheral address on an F0 or L0 (`0x40015800`) and at `0xE0042000` on an F4 or F7; Nordic
    /// answers in FICR, Microchip in the DSU's DID. A field holding only a value would push the
    /// address into a tool, where it becomes a per-vendor branch nobody can audit against the
    /// tables.
    pub device_id_reg: Option<Int>,
    /// Which bits of [`device_id_reg`] carry the identity. The rest are typically a die REVISION,
    /// which changes under a part that has not changed -- so a tool comparing whole words reports a
    /// difference where there is none.
    pub device_id_mask: Option<Int>,
    /// What the masked [`device_id_reg`] reads on this part.
    pub device_id: Option<Int>,
    /// Whether that value names THIS PART (`part`) or something broader (`class`). REQUIRED once a
    /// device id is stated, and it is the field that stops the second reading repeating the first
    /// one's mistake.
    ///
    /// A second reading is not automatically an identity. RM0090 gives `DEV_ID` 0x419 to
    /// STM32F42xxx and STM32F43xxx alike, and an STM32L0's `DEV_ID` names a product CATEGORY
    /// spanning two lines -- so on those parts even the vendor register cannot say which part is on
    /// the wire. Stating `class` is how a table says that outright instead of leaving a consumer to
    /// discover it against silicon.
    pub device_id_identifies: String,
}

/// What a `device_id` value is established to name. CLOSED: anything else is refused where it is
/// written.
pub const DEVICE_ID_SCOPES: &[&str] = &["part", "class"];

/// Whether `pin` is named by a pin list whose entries are single pins (`PH3`) or ranges within one
/// port (`PG2-PG15`).
fn list_has_pin(list: &[String], pin: &str) -> bool {
    let Some((port, index)) = split_pin(pin) else { return false };
    list.iter().any(|entry| match entry.split_once('-') {
        None => entry == pin,
        Some((lo, hi)) => {
            matches!((split_pin(lo), split_pin(hi)),
                (Some((lp, li)), Some((hp, hi_i)))
                    if lp == port && hp == port && li <= index && index <= hi_i)
        }
    })
}

impl PartRow {
    /// Refuses a half-stated identity: the four `device_id*` fields are one fact and travel
    /// together.
    ///
    /// Three of the four is worse than none, and each missing one fails differently. Without the
    /// REGISTER a consumer has a number and nowhere to read it. Without the MASK it compares whole
    /// words and reports a die revision as a different part. Without `identifies` it treats a value
    /// that names a whole product category as though it named the part, which is the reading a
    /// probe cannot correct for you.
    fn check_identity(&self, family: &str) -> Result<(), String> {
        let stated = [
            ("device_id_reg", self.device_id_reg.is_some()),
            ("device_id_mask", self.device_id_mask.is_some()),
            ("device_id", self.device_id.is_some()),
            ("device_id_identifies", !self.device_id_identifies.is_empty()),
        ];
        let present: Vec<&str> = stated.iter().filter(|(_, v)| *v).map(|(k, _)| *k).collect();
        let absent: Vec<&str> = stated.iter().filter(|(_, v)| !*v).map(|(k, _)| *k).collect();
        if present.is_empty() || absent.is_empty() {
            return Ok(());
        }
        Err(format!(
            "{family}: part '{}' states {} and not {} -- a device identity is those four fields \
             together or none of them",
            self.part,
            present.join(", "),
            absent.join(", ")
        ))
    }

    /// Whether `pin` (e.g. `PB10`) is inside this part's present-list.
    #[must_use]
    pub fn has_pin(&self, pin: &str) -> bool {
        list_has_pin(&self.pins, pin)
    }

    /// The rail that isolates `pin` until it is validated, or `None` when the pin rides no such
    /// rail.
    #[must_use]
    pub fn rail_of(&self, pin: &str) -> Option<&str> {
        self.rails.iter().find(|(_, pins)| list_has_pin(pins, pin)).map(|(rail, _)| rail.as_str())
    }

    /// What owns `pin` when the part reserves it, or `None` when a program may use it.
    ///
    /// Exact names only, deliberately -- no ranges. A reservation is read off a sentence naming
    /// specific pins, and a range would let one careless entry lock out a whole port.
    #[must_use]
    pub fn reserved_by(&self, pin: &str) -> Option<&str> {
        self.reserved.iter().find(|(p, _)| p == pin).map(|(_, owner)| owner.as_str())
    }
}

/// The parts table of a family.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartsTable {
    /// The family id.
    pub family: String,
    /// The rows, in table order.
    pub rows: Vec<PartRow>,
}

/// A pin reference inside a binding: the pin plus what the binding claims about it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PinRef {
    /// The pin name (`PA22`).
    pub pin: String,
    /// The claimed pad/signal index (`pad = 0` claims signal `pad0`); `-1` = no pad claim.
    pub pad: i64,
    /// A soft (GPIO-driven) line: the pin is NOT muxed to the block (a soft chip select).
    pub soft: bool,
}

/// One role binding: a board's (role -> instance + pins + routing) record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Binding {
    /// The app-facing role id (`vcp`, `winc-spi`).
    pub role: String,
    /// The binding kind (`uart`, `spi`, `i2c`, `gpio-out`).
    pub kind: String,
    /// The bound instance id.
    pub instance: String,
    /// The mux function letter both/all muxed pins ride.
    pub function: String,
    /// The GCLK generator the instance's core clock rides under the default plan (-1 = n/a).
    pub gclk_gen: i64,
    /// The OPAQUE token an interrupt binding hands the runtime (-1 = not stated), legal only on
    /// an `interrupt` binding.
    ///
    /// Minted by the board and never decoded by the runtime. It travels from the BSP's ISR through
    /// `lamella_isr_notify` to the managed side and back to the driver, which maps it to a pin.
    /// Keeping it opaque is what keeps the pad-to-line-to-vector mapping in the strata and the
    /// runtime free of any per-chip table. It is deliberately NOT the line number: two pads can
    /// share a line, so a line does not identify a pad.
    pub token: i64,
    /// The board's ADC reference voltage in microvolts (-1 = not stated). BOARD truth (the
    /// rail the converter measures against), legal only on an `adc` binding -- it is a
    /// property of the board's wiring, not of the chip.
    pub reference_uv: i64,
    /// The PWM slice a `pwm` binding drives, on a family whose PWM block is an array of identical
    /// slices (-1 = not stated). Legal only on a `pwm` binding.
    pub slice: i64,
    /// The named signal pins (`tx`/`rx` for uart; `mosi`/`sck`/`miso`/`cs` for spi).
    pub pins: Vec<(String, PinRef)>,
}

/// A fixed on-board device or module control line: EITHER pin-wired (a named GPIO with
/// polarity) or bus-wired (an `i2c-device`-style row riding a binding role at an address).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlPin {
    /// The line name (`winc-reset_n`, `led0`, `lsm303agr`).
    pub name: String,
    /// The line kind when stated (`gpio-out`, `i2c-device`; empty for module pins).
    pub kind: String,
    /// The pin name (pin-wired rows; empty for bus devices).
    pub pin: String,
    /// The asserted level of a pin-wired row, one of [`ACTIVE_LEVELS`]. Empty only on a bus device,
    /// which has no pin to assert a level on.
    pub active: String,
    /// The binding role a bus device rides (empty for pin-wired rows).
    pub role: String,
    /// The bus device's address (-1 for pin-wired rows).
    pub address: i64,
    /// The pull a pin-wired row's pad needs, one of [`PULL_STATES`]. Empty where the board file
    /// states none, which is NOT the same as stating `none`.
    pub pull: String,
    /// A second pad the row's line is wired to on the board, its twin (empty for none): a header
    /// position that reaches two GPIOs. The board's adc binding gives a twin the same analog pad
    /// setup as its channel's own pad, since a pull left on it loads the reading.
    pub twin: String,
    /// Whether the board's own circuit drives the line, so a program's GPIO controller refuses
    /// it: a radio's control lines, which the radio's driver runs. Pin-wired rows only.
    pub reserved: bool,
    /// Whether the board's circuit allows the line's pad only as an input, so a program's GPIO
    /// controller refuses to make it an output: a button its manual forbids driving, which a low
    /// output would short when pressed. Pin-wired rows only, and never a reserved one.
    pub input_only: bool,
}

impl Default for ControlPin {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: String::new(),
            pin: String::new(),
            active: String::new(),
            role: String::new(),
            address: -1,
            pull: String::new(),
            twin: String::new(),
            reserved: false,
            input_only: false,
        }
    }
}

/// The levels a pin-wired control line may declare. CLOSED: anything else is refused where it is
/// written.
///
/// Four words and not two, because a polarity has four states and only two of them are a level.
/// `none` is a line whose nature has no asserted level -- a clock, a bidirectional data pin -- and
/// `unknown` is a line whose level nobody has established yet. Collapsing those two loses the
/// difference between a fact that does not exist and a fact nobody looked for, which is the same
/// distinction the parts rows had to grow for their pad space.
pub const ACTIVE_LEVELS: &[&str] = &["low", "high", "none", "unknown"];

/// Whether a control line asserts LOW, or `None` when it declares no level at all.
///
/// The whole point is that this is one function. Four emitters -- C#, Rust, Swift, Python -- each
/// carried their own `active == "low"`, so absence and every typo rendered as a confident
/// active-HIGH, byte-identical to a board that claimed it. Four independent spellings of one rule
/// is four chances to fix three of them: the repair is the extraction, not a more careful
/// comparison at the fourth site.
///
/// `None` means the emitters produce nothing for this line's polarity -- no constant in the three
/// typed languages, no key in Python's dict. A consumer that needs the level then fails to COMPILE,
/// or raises a `KeyError`, against a board that never stated one: the loud form of the same
/// information. Emitting a placeholder value instead was tried and is what the defect WAS.
pub fn asserts_low(control: &ControlPin) -> Option<bool> {
    match control.active.as_str() {
        "low" => Some(true),
        "high" => Some(false),
        _ => None,
    }
}

/// The pulls a pin-wired control line may declare. The set is closed, like [`ACTIVE_LEVELS`], and
/// any other value is refused where it is written.
///
/// `none` means a document states that the pad needs no pull; `unknown` means nobody has
/// established it. An absent key reads as `unknown`, never as checked.
pub const PULL_STATES: &[&str] = &["up", "down", "none", "unknown"];

/// A pin-wired line's pull as (up, down), or `None` where no pull has been established.
///
/// `none` emits here, where a polarity's `none` does not, and the asymmetry is deliberate rather
/// than an oversight: "no asserted level" is something a line does not HAVE -- a clock has no
/// polarity and there is nothing to tell a driver -- while "no pull" is something a driver DOES.
/// A pad that a document says needs neither resistor is an instruction, so it is emitted as one
/// (both flags zero) and a consumer can tell it apart from a pad nobody read.
///
/// Two flags rather than one encoded value. Any small integer chosen here would coincide with
/// some family's register field -- 0/1/2 happens to be the STM32 `PUPDR` encoding and is NOT
/// nRF's `PIN_CNF.PULL` -- and a value that looks like a register field invites being written
/// into one, which is right on one family and silently wrong on the next. Two booleans cannot
/// be written to any register directly, so the translation a family needs stays where it belongs.
pub fn pull_flags(control: &ControlPin) -> Option<(bool, bool)> {
    match control.pull.as_str() {
        "up" => Some((true, false)),
        "down" => Some((false, true)),
        "none" => Some((false, false)),
        _ => None,
    }
}

/// A module CSP: a host part plus fixed internal wiring, inherited by carrying boards.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModuleTable {
    /// The module id (`samw25`).
    pub module: String,
    /// The host family id.
    pub family: String,
    /// The host part id.
    pub part: String,
    /// The module's fixed bindings.
    pub bindings: Vec<Binding>,
    /// The module's fixed control lines.
    pub module_pins: Vec<ControlPin>,
}

/// A board's carrier record: how the Lamella Link wire reaches it, PAIRED with the clock plan
/// the build carrying that wire runs under.
///
/// A board may declare several: a build carrying one wire runs at one operating point, so a
/// board whose wires run at different points states each wire's pair here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Carrier {
    /// The carrier kind (`edbg-vcp`, `native-usb`, `probe`).
    pub kind: String,
    /// The bridge's USB VID, when the carrier has one.
    pub usb_vid: i64,
    /// The bridge's USB PID, when known.
    pub usb_pid: i64,
    /// The binding role that carries the wire (empty for native-usb).
    pub role: String,
    /// The wire baud for a VCP carrier (0 = n/a).
    pub baud: i64,
    /// The `[[plans]]` row this wire's build runs under. Empty means "the board's default plan",
    /// which is how a singular `[carrier]` section reads.
    pub plan: String,
    /// True for the wire a bare deploy reaches for. Exactly one carrier carries it -- but only
    /// when the board declares carriers at all (a bare chip declares none).
    pub default: bool,
}

/// A named clock plan: the chosen operating point divisors derive from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// The plan name (`osc8m-8mhz`).
    pub name: String,
    /// Whether this is the board's default plan (exactly one must be).
    pub default: bool,
    /// The source the plan runs from (`osc8m`, `dfll48m-usb-recovery`).
    pub source: String,
    /// Generator rates, as (`gclk<N>_hz`, rate) pairs in table order.
    pub rates: Vec<(String, i64)>,
}

impl Plan {
    /// The rate of GCLK generator `generator` under this plan, when stated.
    #[must_use]
    pub fn gclk_hz(&self, generator: i64) -> Option<i64> {
        self.rate(&format!("gclk{generator}_hz"))
    }

    /// A named rate (`clk_peri_hz`, `xosc_hz`, ...) under this plan, when stated.
    #[must_use]
    pub fn rate(&self, key: &str) -> Option<i64> {
        self.rates.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }
}

/// One memory region a board fits: a base, a size, and -- when the board brings it up itself --
/// the controller instance that must be configured before the region may be touched.
///
/// A region is NOT a number, and external memory makes that concrete three ways
/// at once: two regions rather than one, an address space of its own for each, and an ACCESSIBLE
/// size that differs from the fitted device's own (a 128-Mbit part with only its low 16 data
/// lines wired is 8 Mbytes, and the headline number is the wrong one to quote).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryRegion {
    /// The region id, board-scoped (`flash`, `qspi`, `sdram`).
    pub name: String,
    /// `flash` or `ram`. Load-bearing rather than descriptive: what may hold code, and what an
    /// allocator may place data in, are different questions with the same shape.
    pub kind: String,
    /// Where the region appears in the address space; -1 when the board does not state one (the
    /// chip's own fixed XIP window, which is chip truth and not the board's to repeat).
    pub base: i64,
    /// The ACCESSIBLE size in bytes -- what a program may actually use.
    pub size: i64,
    /// The fitted device's own size, when it differs from the accessible size (-1 = the same).
    /// Stated so the difference is a fact rather than a discrepancy someone re-derives.
    pub device_size: i64,
    /// The instance a program must bring up before touching the region (empty when the chip maps
    /// it with no help). An access before that is a bus fault, not a wrong value, so the
    /// precondition belongs in the facts rather than in a comment.
    pub controller: String,
    /// Whether the board runs without the region.
    pub optional: bool,
    /// The controller block's constant this region's `base` is a SECOND statement of (empty when
    /// there is none). A board states where its region appears because that is what every
    /// consumer reads; the block states where the controller puts it. Naming the constant is what
    /// turns the board's citation into a checked fact -- the two are held equal at generation
    /// time rather than trusted to have been copied correctly.
    pub window: String,
    /// The fitted device as the board's schematic prints it (`[memory.<region>.device] part`),
    /// empty when the board names none. A bring-up that serves more than one part chooses the
    /// part's commands and limits by this name, so it is emitted; a description of the part
    /// belongs in the record's `source`.
    pub part: String,
    /// The FITTED DEVICE's shape, as named integer facts: what the controller must be told about
    /// the part this board soldered on. Which keys are legal depends on the controller, so the
    /// reader takes any scalar and RESOLUTION enforces the set -- the knowledge of what an SDRAM
    /// is lives with the derivation, not with the parser.
    pub device: Vec<(String, Int)>,
    /// The device's read configurations, in table order (a flash region; empty otherwise).
    pub reads: Vec<MemoryRead>,
}

/// One read configuration of a fitted flash: the command, how many lines each phase uses, and
/// the dummy-cycle count MEASURED at a stated interface clock.
///
/// The dummy count is the one number in the strata that nothing can derive. A dummy phase covers
/// the device's internal latency in TIME, so the number of CYCLES that covers it falls as the
/// interface clock falls -- a part whose datasheet states eight at its own rating reads correctly
/// with six at half that. Neither figure is wrong, and neither is a property of the part alone.
///
/// And a wrong count does not fail: it shifts every byte, so the flash returns plausible garbage.
/// That is why the count here is an ANCHOR rather than an answer -- it is emitted carrying the
/// name of the plan it was measured under, beside the range a driver walks when it asks the part
/// directly. A number that can only be checked against a payload the caller already knows is a
/// number a table must not pretend to know.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryRead {
    /// The configuration id, region-scoped (`read`, `fast_read`, `quad_io`).
    pub name: String,
    /// The device command byte.
    pub instruction: i64,
    /// Lines the instruction phase uses. Stated rather than assumed single: a device that takes
    /// its commands on four lines exists, and a configuration named "quad" that still sends its
    /// command on one line is the normal case, not the exception.
    pub instruction_lines: i64,
    /// Lines the address phase uses (1, 2 or 4).
    pub address_lines: i64,
    /// Lines the data phase uses (1, 2 or 4).
    pub data_lines: i64,
    /// The dummy count the part answered to, at `clock_hz`. -1 = not measured.
    pub dummy: i64,
    /// The count the device's own datasheet states at its full rating (-1 = not stated). Kept
    /// beside the measured one because the DIFFERENCE is the fact, not either number.
    pub dummy_datasheet: i64,
    /// The interface clock `dummy` was measured at.
    pub clock_hz: i64,
}

/// One thing that can be READ from an attached board to confirm it is the board an image was
/// built for.
///
/// A chip identity register cannot answer this question. The parts that make a board differ from
/// its siblings are soldered OUTSIDE the die -- a bare board and a fully populated one report the
/// same chip id -- so a check built only on identity passes the case it exists to catch. A
/// discriminator therefore names WHAT CLAIM it reaches, not merely what it reads.
///
/// The rung vocabulary is [`SOURCING_VALIDATION`], reused verbatim rather than restated: a part
/// table's `[sourcing] validation` already grades a read as `identified` (one answered its
/// identity register) or `exercised` (one produced measurements a driver decoded), and that IS the
/// bare-versus-populated distinction. `reads` is the analogue of that table's `evidence`: a rung
/// may not be claimed without saying what read earns it.
///
/// The rung recorded here is a CEILING declared from documents -- the most a successful read of
/// this kind could establish -- and never a result. What an attached board actually answered is an
/// observation, and observations are not board truth.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Discriminator {
    /// The discriminator id, board-scoped (`qspi-jedec`).
    pub name: String,
    /// The claim this read reaches: `part`, or `memory:<region>` naming a declared region.
    /// Resolved against the board, so a discriminator cannot confirm something that is not there.
    pub confirms: String,
    /// What is read, in the board's own terms, so the read can be implemented from this row.
    /// Required, because a rung without a named read is a rank claimed for nothing.
    pub reads: String,
    /// The most this read can establish: `identified` or `exercised`. `none` is refused -- a
    /// discriminator that can establish nothing discriminates nothing.
    pub validation: String,
    /// The answer that confirms the claim. An integer rather than free text because the reading is
    /// produced by a different program than the one that declares it, and a number has one
    /// spelling where a formatted string has as many as there are formatters.
    pub expect: i64,
    /// Where the expected answer comes from.
    pub source: String,
}

/// The connector standards a board may name, in the spelling each standard's own document uses.
///
/// A closed set, so a typo refuses rather than becoming a socket nothing can match. Growing it is
/// one line and a document; inventing a name here would let a board claim a socket that does not
/// exist.
///
/// `qwiic` and `stemma-qt` are two vendors' names for the same four-pin part, and both appear
/// because a board's silkscreen carries one of them and not the other. Whether the two are
/// interchangeable is a claim about the two standards rather than about any board, so it is not
/// stated here.
///
/// `pico-header` is the forty-position header of the Raspberry Pi Pico boards, which other makers'
/// boards copy. Its documents name no standard, so the id is chosen here; the positions in
/// `ext/standards/pico-header.toml` are the Pico's own labels.
pub const CONNECTOR_STANDARDS: [&str; 6] =
    ["qwiic", "stemma-qt", "mikrobus", "arduino-uno-v3", "xplained-pro", "pico-header"];

/// The bus kinds a connector may bring out as a whole group, matching the binding kinds.
pub const CONNECTOR_BUS_SIGNALS: [&str; 3] = ["i2c", "spi", "uart"];

/// One bus a connector brings out whole, named by the binding role that serves it.
///
/// A bus is named ONCE, by its role, rather than pin by pin: the role already states the instance,
/// the pins and the mux function, and a socket that restated them would hold a second copy of a
/// fact that has a home. The `signal` is the standard's own name for the GROUP, and it is held
/// equal to the bound role's kind, so a socket cannot claim to carry I2C over a serial port.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectorBus {
    /// The standard's own group name (`i2c`, `spi`, `uart`).
    pub signal: String,
    /// The binding role that serves it.
    pub role: String,
}

/// One line a connector brings out as a single pin, named by the standard's own name for that
/// socket position.
///
/// A socket position is a name in the standard's vocabulary and the pin behind it is this board's
/// answer, which is the whole content of a connector: `a4` is a position every module built to
/// that standard knows, and which pin it reaches differs on every board that offers one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectorPin {
    /// The standard's own name for the socket position (`a4`, `d13`, `int`, `cs`, `sda`).
    pub signal: String,
    /// The board pin behind it.
    pub pin: String,
}

/// A socket a removable module plugs into: which standard it follows, which buses it brings out
/// whole, and which single lines it brings out by name.
///
/// A connector is board truth and what is plugged into it is not. The socket is on the schematic,
/// it is identical on every unit, and it does not change; the module on the other end is different
/// on different desks and on different days, so it is supplied per invocation rather than stored
/// here.
///
/// Two lists rather than one, because the two kinds of line are shared differently. A board with
/// two sockets of one standard serves both from ONE set of bus roles and gives each its OWN chip
/// select, interrupt and reset. That asymmetry is what a bus role alone cannot describe: which
/// protocol an attached module speaks is a property of the module, and the side-band lines it uses
/// are per socket.
///
/// A line is stated once. A pin a named bus already brings out must not appear again as a pin row,
/// because the two spellings would be two statements of one wire and nothing would hold them equal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Connector {
    /// The connector id, board-scoped (`qt`, `mikrobus-1`).
    pub name: String,
    /// The standard it follows, from [`CONNECTOR_STANDARDS`].
    pub standard: String,
    /// Where the socket's wiring is stated.
    pub source: String,
    /// The buses it brings out whole, in table order.
    pub buses: Vec<ConnectorBus>,
    /// The single lines it brings out by name, in table order.
    pub pins: Vec<ConnectorPin>,
}

/// The debug signals a board may bring out, in the spelling each one's own standard uses.
///
/// `swio` is a vendor's single-wire debug line rather than an Arm one, and it is here because a
/// part in this roster is programmed through it and through nothing else. Recording it as `swd`
/// would name the wrong protocol on the one board where the distinction decides which tool works.
pub const DEBUG_SIGNALS: [&str; 3] = ["swd", "jtag", "swio"];

/// How far a board's debug signals get toward a probe, as three rungs a PERSON can act on rather
/// than three footprints.
///
/// The rungs are separated by two different capabilities, not by two different shapes of copper:
/// `pads` needs a soldering iron, `connectable` needs clips or pogo pins, and `header` needs only
/// a cable. A board at rung three can be reached by a probe with no tools at all, which is a
/// different situation from the two below it and is why the distinction earns a field.
///
/// One boolean is operationally backwards on a whole class of hobby board. Such a board carries
/// its SWD signals to two or three pads on the underside, with no connector on them, and says so
/// in its own documentation. A presence flag reads true for every one of them, while an owner
/// without a fine-pitch soldering setup can debug none of them.
///
/// `unknown` is a rung of its own and a deliberately usable answer. A board whose other debug
/// facts are settled -- a recovery path read off the chip's own datasheet, say -- should not have
/// to withhold those because nobody has found its schematic. It differs from omitting the record
/// entirely, which says the board has not been looked at at all.
pub const DEBUG_EXPOSURES: [&str; 5] = ["none", "pads", "connectable", "header", "unknown"];

/// The protocol a board's on-board debugger speaks, which is not the same question as whether it
/// has one.
///
/// A board can carry a debugger this toolchain cannot talk to, and then it is exactly as
/// unreachable as a bare board. Recording the PRESENCE would put such a board in the reachable
/// column; recording the PROTOCOL is what makes the fact answer the question a host actually asks.
///
/// `chip-usb-jtag` is not a debugger on the board at all, and it is here because the alternative
/// is worse. Some parts carry a USB-attached debug controller on the die, with the USB data lines
/// wired to it by default, so a host reaches the debug interface over the product's own USB socket
/// with no probe, no bridge chip and no debug pads in the path. Such a board has no on-board
/// debugger in the bridge-chip sense, and calling it `none` would file the easiest board to debug
/// alongside the ones a probe cannot reach.
pub const DEBUG_ONBOARD: [&str; 6] =
    ["none", "cmsis-dap", "st-link", "edbg", "proprietary", "chip-usb-jtag"];

/// What can still reach a board after an image has been written to it.
///
/// `mask-rom` and `flash-bootloader` are deliberately different values rather than one "a
/// bootloader exists" boolean, because they carry different certainties: a mask ROM is fixed when
/// the silicon is manufactured and cannot be written by anything, while a bootloader in flash
/// survives only as long as nothing erases the region holding it. A deploy that can brick a board
/// is a different risk on the two.
///
/// `mask-rom` names the property, not a vendor's word: the recovery is resident in the part and
/// cannot be removed by writing flash. A datasheet that says "fixed at the time the silicon is
/// manufactured" states it outright; so does one whose boot-mode table selects a download mode by
/// a strapping pin read before any flash contents execute. Both are the same guarantee to a
/// deploy that is about to overwrite an application.
pub const DEBUG_RECOVERIES: [&str; 5] =
    ["none", "mask-rom", "flash-bootloader", "probe", "unknown"];

/// Whether a connector is soldered to a debug-header position.
///
/// `no` is the honest answer for every rung below `header`: where there is no connector position
/// there is nothing to fit. `unknown` belongs to a documented header position whose population the
/// document does not state, which is the common case in kit guides.
pub const DEBUG_FITTED: [&str; 3] = ["yes", "no", "unknown"];

/// How a debugger reaches this board, and what still reaches it after a deploy.
///
/// Absence of a pad is a positive fact about a board and cannot be derived from the part. The part
/// brings SWD out of the die on every member of most families; whether the BOARD carries those
/// signals anywhere a person can reach is a property of one product's copper, and a chip's own
/// tables can never answer it.
///
/// Stating nothing and stating "none" are different claims, which is why a board holds an
/// `Option` of this record rather than a defaulted one. A board that omits the section has not
/// been read yet; a board that states `exposure = "none"` has been read and found to expose
/// nothing. A verdict that read an omitted record as an explicit `none` would call a board
/// unreachable on the strength of an unanswered question.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DebugAccess {
    /// The signals that reach [`Self::exposure`], in table order.
    pub signals: Vec<String>,
    /// How far those signals get, from [`DEBUG_EXPOSURES`].
    pub exposure: String,
    /// Whether a connector is ON the board, as opposed to a footprint with nothing in it, from
    /// [`DEBUG_FITTED`].
    ///
    /// A vendor's noun is not evidence here. A datasheet will call three empty through-holes a
    /// "debug header" and, pages away, say the product is designed to be used with pin-headers the
    /// owner solders on. Reading the noun would promote an empty footprint to a cable-ready
    /// connector, so this field takes the answer from what is fitted rather than from what the
    /// position is called.
    ///
    /// Not a boolean, because the documents are uneven and a boolean forces a guess. A kit guide
    /// will devote a numbered section and a full pin table to a debug connector while never saying
    /// whether one is soldered to the position -- and the same guide will mark its crystals
    /// "mounted" and "footprint (not mounted)" in its feature list, so the silence is not a
    /// convention that can be read either way. `unknown` records that the question was asked of a
    /// document that does not answer it, which is the state most boards are in.
    pub fitted: String,
    /// The pitch an owner would have to solder to, as its source spelling in millimetres (empty
    /// when the board exposes nothing). Documentation rather than register math: it is what
    /// separates "most owners could" from "most owners could not". The threshold that turns a
    /// pitch into a verdict is a judgment about a person rather than a fact about a board, so it
    /// belongs to whichever consumer applies it.
    pub pitch_mm: String,
    /// The protocol of any on-board debugger, from [`DEBUG_ONBOARD`].
    pub onboard: String,
    /// What still reaches the board after a deploy, from [`DEBUG_RECOVERIES`].
    pub recovery: String,
    /// Where the claim is stated. Required, as every board fact is.
    pub source: String,
}

/// The layouts an image can take on a board whose product ships a bootloader in flash.
///
/// `bare` writes the image at the start of flash, over the bootloader; `keep` writes it behind the
/// bootloader, which then starts it.
pub const BOOTLOADER_LAYOUTS: [&str; 2] = ["bare", "keep"];

/// The bootloader a board's product ships in flash, and what an image kept behind it must leave
/// alone.
///
/// It states the product, not one unit. A unit whose bootloader was overwritten is still this
/// board, so whether a given part holds the bootloader is read from the part when an image is
/// written, never from this record.
///
/// Stating nothing and stating none are different claims, as for [`DebugAccess`]: a board that
/// omits the section has not been read, and `reserved_ram = []` states that the bootloader keeps
/// nothing in SRAM across a reset.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootloaderLayout {
    /// The bootloader's name, as its own source gives it.
    pub name: String,
    /// Where it sits in flash.
    pub base: i64,
    /// How many bytes of flash it occupies from [`Self::base`]. An image kept behind it starts at
    /// `base + size`.
    pub size: i64,
    /// The SRAM words it reads across a reset, which an image kept behind it must never write.
    /// `None` when the file has not stated them.
    pub reserved_ram: Option<Vec<i64>>,
    /// How long it waits after a reset before it starts the image, where its source states a wait.
    pub reset_wait_ms: Option<i64>,
    /// The layout the interpreter's image takes on this board, from [`BOOTLOADER_LAYOUTS`], or
    /// empty where the file does not say.
    pub interpreter: String,
    /// Where the claim is stated. Required, as every board fact is.
    pub source: String,
}

/// Where a board keeps its stored settings (`[stored_settings]`): a span of one of its flash
/// regions, kept as slots of one erase unit each, so one slot can be erased while another holds what
/// it replaces. No deploy and no firmware update of Lamella's writes the span.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoredSettings {
    /// The flash region it lies in, by its `[[memory]]` name.
    pub memory: String,
    /// Where it starts, in bytes from the start of that region: a whole number of erase units.
    pub offset: i64,
    /// How many bytes it spans: [`Self::slots`] erase units.
    pub size: i64,
    /// The span the region's flash erases at once, which is one slot.
    pub erase_unit: i64,
    /// How many slots it holds.
    pub slots: i64,
    /// Where the claim is stated. Required, as every board fact is.
    pub source: String,
}

/// Refuses a `[stored_settings]` record that cannot be checked or does not describe a place a
/// writer can use: every number stated, at least two slots of one erase unit each, starting on an
/// erase unit, inside a flash region the board states.
fn check_stored_settings(table: &BoardTable, record: &StoredSettings) -> Result<(), String> {
    let board = &table.board;
    if record.source.is_empty() {
        return Err(format!(
            "board {board}: a [stored_settings] record must be SOURCE-CITED -- where a board keeps its stored settings is a claim about its flash, and an uncited one cannot be checked"
        ));
    }
    if record.memory.is_empty() {
        return Err(format!("board {board}: a [stored_settings] record states no memory -- the flash region it lies in"));
    }
    for (name, value) in [("offset", record.offset), ("size", record.size), ("erase_unit", record.erase_unit), ("slots", record.slots)] {
        let missing = if name == "offset" { value < 0 } else { value <= 0 };
        if missing {
            return Err(format!("board {board}: a [stored_settings] record states no {name}"));
        }
    }
    if record.slots < 2 {
        return Err(format!(
            "board {board}: [stored_settings] states {} slot(s) -- at least two, so one can be erased while another holds what it replaces",
            record.slots
        ));
    }
    if record.size != record.slots * record.erase_unit {
        return Err(format!(
            "board {board}: [stored_settings] spans {:#x} bytes, not its {} slots of {:#x}",
            record.size, record.slots, record.erase_unit
        ));
    }
    if record.offset % record.erase_unit != 0 {
        return Err(format!(
            "board {board}: [stored_settings] starts at {:#x}, not a whole number of erase units of {:#x}",
            record.offset, record.erase_unit
        ));
    }
    let Some(region) = table.memory.iter().find(|region| region.name == record.memory && region.kind == "flash") else {
        return Err(format!("board {board}: [stored_settings] names no flash region named '{}'", record.memory));
    };
    if record.offset + record.size > region.size {
        return Err(format!(
            "board {board}: [stored_settings] at {:#x} for {:#x} bytes runs past the end of flash region '{}' ({:#x} bytes)",
            record.offset, record.size, region.name, region.size
        ));
    }
    Ok(())
}

/// Where a board keeps a flash region a board package writes beside a program (`[flash_region]`),
/// such as its radio's firmware: a span of one of its flash regions, a whole number of erase units
/// long and starting on one. A `flash-region` record is written only at the place this states.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlashRegion {
    /// The flash region it lies in, by its `[[memory]]` name.
    pub memory: String,
    /// Where it starts, in bytes from the start of that region: a whole number of erase units.
    pub offset: i64,
    /// How many bytes it spans: a whole number of erase units.
    pub size: i64,
    /// The span the region's flash erases at once.
    pub erase_unit: i64,
    /// Where the claim is stated. Required, as every board fact is.
    pub source: String,
}

/// Refuses a `[flash_region]` record that cannot be checked or does not describe a place a writer
/// can use: every number stated, whole erase units from an erase unit, inside a flash region the
/// board states, and clear of the board's stored settings.
fn check_flash_region(table: &BoardTable, record: &FlashRegion) -> Result<(), String> {
    let board = &table.board;
    if record.source.is_empty() {
        return Err(format!(
            "board {board}: a [flash_region] record must be SOURCE-CITED -- where a board keeps a flash region is a claim about its flash, and an uncited one cannot be checked"
        ));
    }
    if record.memory.is_empty() {
        return Err(format!("board {board}: a [flash_region] record states no memory -- the flash region it lies in"));
    }
    for (name, value) in [("offset", record.offset), ("size", record.size), ("erase_unit", record.erase_unit)] {
        let missing = if name == "offset" { value < 0 } else { value <= 0 };
        if missing {
            return Err(format!("board {board}: a [flash_region] record states no {name}"));
        }
    }
    if record.offset % record.erase_unit != 0 || record.size % record.erase_unit != 0 {
        return Err(format!(
            "board {board}: [flash_region] at {:#x} for {:#x} bytes is not whole erase units of {:#x} from one",
            record.offset, record.size, record.erase_unit
        ));
    }
    let Some(region) = table.memory.iter().find(|region| region.name == record.memory && region.kind == "flash") else {
        return Err(format!("board {board}: [flash_region] names no flash region named '{}'", record.memory));
    };
    if record.offset + record.size > region.size {
        return Err(format!(
            "board {board}: [flash_region] at {:#x} for {:#x} bytes runs past the end of flash region '{}' ({:#x} bytes)",
            record.offset, record.size, region.name, region.size
        ));
    }
    if let Some(settings) = &table.stored_settings
        && settings.memory == record.memory
        && record.offset < settings.offset + settings.size
        && settings.offset < record.offset + record.size
    {
        return Err(format!(
            "board {board}: [flash_region] at {:#x} for {:#x} bytes overlaps [stored_settings] at {:#x} for {:#x} bytes",
            record.offset, record.size, settings.offset, settings.size
        ));
    }
    Ok(())
}

/// The builds a board's C# interpreter firmware can take.
///
/// `speed` is the workspace's `flash-speed` profile: the interpreter's own crates are optimized for
/// speed inside an image that is otherwise optimized for size. `size` is `flash`, which optimizes
/// everything for size.
pub const INTERPRETER_BUILDS: [&str; 2] = ["speed", "size"];

/// How this board's C# interpreter firmware is built.
///
/// A choice, and a per-board one. The speed build executes markedly fewer instructions for the same
/// program and costs a larger image. Whether that image fits the board's firmware region, and
/// whether a larger image gives back some of the gain on a part that executes from cached flash,
/// are facts about the board -- so each board that runs the interpreter states its own build
/// rather than inheriting a default.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InterpreterBuild {
    /// How the board's C# interpreter firmware is optimized: one of [`INTERPRETER_BUILDS`].
    pub optimization: String,
    /// How many bytes of the board's flash the firmware keeps a deployed program in, when the board's file
    /// states it. The firmware's linker script sets the window, and this has to be its length.
    pub program_store: Option<i64>,
}

/// One position of a connector STANDARD: the join vocabulary two files meet in.
///
/// A standard describes neither a chip nor a board, which is why it is neither. It exists
/// because an extension board and a host board each state HALF of a wiring and neither may state
/// the other's half: the extension names the position it uses, the host names the pad behind that
/// position, and the position name is all they share. Defining the names once, with their pin
/// numbers, is what keeps a typo on either side from becoming a join that matches nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StandardPin {
    /// The connector pin number the position sits on.
    pub number: i64,
    /// The canonical position name, and the ONLY spelling a file may join on.
    pub signal: String,
    /// Another spelling the same position appears under in a vendor document. Recorded so a reader
    /// meeting it can find the row; NEVER a join key, because one position joining under two names
    /// lets two files agree while naming different things.
    pub aka: String,
    /// Whether a host can wire this position to a pad at all. Power, ground and an identification
    /// line are positions of the connector and reach no pad.
    pub routable: bool,
    /// What the standard says the position is for.
    pub description: String,
}

/// A connector standard: `ext/standards/<standard>.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderStandardTable {
    /// The standard id, matching a board connector's `standard =`.
    pub standard: String,
    /// Every position, in pin-number order.
    pub pins: Vec<StandardPin>,
}

impl HeaderStandardTable {
    /// The position of that name, if the standard defines one.
    pub fn pin(&self, signal: &str) -> Option<&StandardPin> {
        self.pins.iter().find(|p| p.signal == signal)
    }
}

/// One bus an extension board presents, named by the standard positions it occupies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionBus {
    /// The extension's own name for the bus.
    pub role: String,
    /// `spi`, `i2c` or `uart`.
    pub kind: String,
    /// The standard positions this bus rides, by the extension's role for each.
    pub lines: Vec<(String, String)>,
    /// Where the wiring is stated.
    pub source: String,
}

/// One thing on an extension board that a host reaches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionDevice {
    /// The extension's own name for it.
    pub name: String,
    /// `gpio-in`, `gpio-out`, `pwm-out`, `analog-in`, `spi-device`, `i2c-device`.
    pub kind: String,
    /// The standard position it sits on, for a line-wired device. Empty for a bus-wired one.
    pub signal: String,
    /// The bus role it answers on, for a bus-wired device. Empty for a line-wired one.
    pub bus: String,
    /// `low`, `high`, `none` or `unknown`. A CLOSED vocabulary, and absence REFUSES: an omitted
    /// level would emit as active-high and a board declining to claim one would be
    /// indistinguishable from a board claiming the common answer.
    pub active: String,
    /// The part on the extension, where the row names one.
    pub part: String,
    /// The device's bus address, where a document states one. `-1` when it does not.
    pub address: i64,
    /// Where the row is stated.
    pub source: String,
}

/// One printed revision of an extension board whose wiring differs from another's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionRevision {
    /// The revision as the maker prints it (`v101`).
    pub name: String,
    /// Where the revision's wiring is stated.
    pub source: String,
}

/// One line of a socket an extension carries: a position of the socket's standard, and the
/// position of the extension's OWN standard it is wired to.
///
/// A socket on an adapter reaches no pad of its own. Its lines land on the adapter's host
/// connector, so the far end of each is a position of that connector's standard, and the host
/// board's row for that position names the pad.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionSocketLine {
    /// The socket's position (`cs`), in the socket's standard.
    pub signal: String,
    /// The extension's own position the line reaches (`gp17`), in the extension's standard.
    pub host: String,
    /// The revision this wiring holds for; empty when every revision is wired the same way.
    pub revision: String,
}

/// A socket an extension carries, of another standard than the one it plugs into -- which makes
/// the extension an ADAPTER: a module plugs into it the way the adapter plugs into a board.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionSocket {
    /// The socket id, extension-scoped (`socket-1`).
    pub name: String,
    /// The standard the socket follows, from [`CONNECTOR_STANDARDS`].
    pub standard: String,
    /// Where the socket's wiring is stated.
    pub source: String,
    /// Its lines, in table order.
    pub lines: Vec<ExtensionSocketLine>,
}

/// Where a socket position lands under one revision of its adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SocketWiring<'a> {
    /// The adapter position the line reaches.
    Wired(&'a str),
    /// The socket does not carry the position.
    Absent,
    /// The line is wired differently by revision and no revision was named: each revision with
    /// the adapter position it reaches there.
    ByRevision(Vec<(&'a str, &'a str)>),
}

impl ExtensionSocket {
    /// Where `position` lands on the adapter under `revision` (`None`: the unit's revision is not
    /// known).
    #[must_use]
    pub fn wiring(&self, position: &str, revision: Option<&str>) -> SocketWiring<'_> {
        let rows: Vec<&ExtensionSocketLine> = self.lines.iter().filter(|line| line.signal == position).collect();
        if let Some(row) = rows.iter().find(|row| row.revision.is_empty()) {
            return SocketWiring::Wired(&row.host);
        }
        if rows.is_empty() {
            return SocketWiring::Absent;
        }
        match revision {
            Some(revision) => rows
                .iter()
                .find(|row| row.revision == revision)
                .map_or(SocketWiring::Absent, |row| SocketWiring::Wired(&row.host)),
            None => SocketWiring::ByRevision(rows.iter().map(|row| (row.revision.as_str(), row.host.as_str())).collect()),
        }
    }
}

/// An extension board: `ext/<extension>/extension.toml`.
///
/// Every line is a standard position and never a host pad, which is what lets one of these bind to
/// every host that offers a socket of the same standard.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionTable {
    /// The extension id, matching its directory name.
    pub extension: String,
    /// Who made it.
    pub vendor: String,
    /// The connector standard it plugs into.
    pub standard: String,
    /// The `nnnn` field of the serial its identification chip carries, or `-1`.
    pub kit_identifier: i64,
    /// The printed revisions whose wiring differs, in table order. Empty when the file states one
    /// wiring for every unit.
    pub revisions: Vec<ExtensionRevision>,
    /// The buses it presents.
    pub buses: Vec<ExtensionBus>,
    /// The devices a host reaches.
    pub devices: Vec<ExtensionDevice>,
    /// The sockets it carries, when it is an adapter.
    pub sockets: Vec<ExtensionSocket>,
}

impl ExtensionTable {
    /// Every standard position this extension needs a host to wire, without duplicates, in the
    /// order the file states them. This is the requirement set a socket is measured against.
    ///
    /// An adapter's sockets count: each line a socket carries lands on one of its host positions,
    /// under every revision.
    pub fn required_positions(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for bus in &self.buses {
            for (_, signal) in &bus.lines {
                if !out.contains(signal) {
                    out.push(signal.clone());
                }
            }
        }
        for device in &self.devices {
            if !device.signal.is_empty() && !out.contains(&device.signal) {
                out.push(device.signal.clone());
            }
        }
        for socket in &self.sockets {
            for line in &socket.lines {
                if !out.contains(&line.host) {
                    out.push(line.host.clone());
                }
            }
        }
        out
    }

    /// The socket of that name, when the extension carries one.
    #[must_use]
    pub fn socket(&self, name: &str) -> Option<&ExtensionSocket> {
        self.sockets.iter().find(|socket| socket.name == name)
    }
}

/// A board BSP: the bindings, carrier, plans, and identity of one product.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardTable {
    /// The board id (`microchip-sam-d21-xplained-pro`).
    pub board: String,
    /// Who MADE the board (`raspberry-pi`), kebab-cased like every other id here. Board truth:
    /// the same chip ships on boards from a dozen vendors, and a product name is unambiguous only
    /// within one of them -- several vendors ship a board whose name is an ordinary English word.
    pub vendor: String,
    /// The family id, when the board names a bare chip (exclusive with `module`).
    pub family: String,
    /// The module id, when the board carries a module (exclusive with `family`).
    pub module: String,
    /// The exact part id (required with `family`; implied by `module`).
    pub part: String,
    /// The `lamella_wire::product_model` wire code.
    pub product_model: i64,
    /// Who made the board, as the board and its maker's documents name the maker (`Raspberry Pi`):
    /// what `Lamella.Hardware.TargetBoard.Maker` answers. Empty when the table states none.
    pub maker: String,
    /// The board's product name, as its maker names it (`Pico 2 W`): what
    /// `Lamella.Hardware.TargetBoard.Product` answers. Empty when the table states none.
    pub product: String,
    /// What the board prints beside its pins: `chip`, the chip's own pin names (`GP25`, `PA5`), or
    /// empty for none of them. `Lamella.Hardware.TargetBoard`'s pin labels.
    pub pin_labels: String,
    /// The memory regions the board fits, in table order. Empty = no record: the part's own
    /// parts row is the whole memory truth.
    pub memory: Vec<MemoryRegion>,
    /// The DEFAULT carrier -- the wire a bare deploy reaches for. Kept as a single record because
    /// every emitter reads it, and the default pair is what they derive from; the full set lives
    /// in `carriers`. Empty `kind` means the board declares no wire at all (a bare chip).
    pub carrier: Carrier,
    /// Every declared carrier, each paired to a plan. A board that writes the singular
    /// `[carrier]` section gets exactly one row here, defaulted and paired to the default plan --
    /// which is what makes the two spellings mean the same thing during the migration.
    pub carriers: Vec<Carrier>,
    /// The board's own bindings (module bindings are inherited at resolution).
    pub bindings: Vec<Binding>,
    /// The named clock plans; exactly one `default = true`.
    pub plans: Vec<Plan>,
    /// On-board control lines (LEDs, buttons), source-cited.
    pub devices: Vec<ControlPin>,
    /// What can be read from an attached board to confirm it is the one an image assumed, in
    /// table order. Empty means the board declares none, and a reconciliation against it can
    /// confirm nothing -- which is a statement the verdict makes rather than one it hides.
    pub discriminators: Vec<Discriminator>,
    /// The sockets a removable module plugs into, in table order. Empty means the board offers
    /// none that this file states.
    pub connectors: Vec<Connector>,
    /// How a debugger reaches this board. `None` means the file has not stated it, which is NOT
    /// the same as stating that nothing reaches it -- see [`DebugAccess`].
    pub debug: Option<DebugAccess>,
    /// The bootloader the board's product ships in flash. `None` means the file states none.
    pub bootloader: Option<BootloaderLayout>,
    /// How the board's C# interpreter firmware is built. `None` means the file states no choice.
    pub interpreter: Option<InterpreterBuild>,
    /// Where the board keeps its stored settings, such as the network it joins. `None` means the
    /// file states no place, and nothing writes stored settings to the board.
    pub stored_settings: Option<StoredSettings>,
    /// Where the board keeps a flash region a board package writes beside a program. `None` means
    /// the file states no place, and no region is written to the board.
    pub flash_region: Option<FlashRegion>,
}

impl BoardTable {
    /// The board's default plan (validated present by `parse`).
    #[must_use]
    pub fn default_plan(&self) -> Option<&Plan> {
        self.plans.iter().find(|p| p.default)
    }

    /// The size of the region a program's code is XIP'd from -- the board's own flash region that
    /// the chip maps with no bring-up. 0 when the board fits none, in which case the part's parts
    /// row is the memory truth. An external flash the board must configure ITSELF is deliberately
    /// not this: a linker script does not lay a program into a region that is not there at reset.
    #[must_use]
    pub fn xip_flash(&self) -> i64 {
        self.memory
            .iter()
            .find(|region| region.kind == "flash" && region.controller.is_empty())
            .map_or(0, |region| region.size)
    }
}

impl MemoryRegion {
    /// The fitted device's size -- its own when it differs from what the board can reach,
    /// otherwise the accessible size.
    #[must_use]
    pub fn fitted_size(&self) -> i64 {
        if self.device_size >= 0 { self.device_size } else { self.size }
    }

    /// A named device fact's value, when the region states one.
    #[must_use]
    pub fn fact(&self, key: &str) -> Option<i64> {
        self.device.iter().find(|(k, _)| k == key).map(|(_, v)| v.value)
    }
}

impl BoardTable {

    /// Every DISTINCT plan some carrier runs under, in table order -- the clock-tree twin of
    /// [`Self::carrier_points`]. A board's clock block is a property of an operating point a
    /// wire actually runs at, so a plan no carrier names emits nothing, and a board whose
    /// two wires name two plans states both. Unlike `carrier_points` this does NOT require a
    /// baud: a native-usb carrier has no wire rate at all, and its whole contribution to the
    /// emission is the operating point it names.
    #[must_use]
    pub fn carrier_plans(&self) -> Vec<&Plan> {
        let mut out: Vec<&Plan> = Vec::new();
        for carrier in &self.carriers {
            let plan = if carrier.plan.is_empty() {
                self.default_plan()
            } else {
                self.plans.iter().find(|p| p.name == carrier.plan)
            };
            if let Some(plan) = plan {
                if !out.iter().any(|seen| seen.name == plan.name) {
                    out.push(plan);
                }
            }
        }
        out
    }

    /// Every carrier whose wire rides `role`, each paired with the plan it runs under -- the
    /// plan it names, or the board's default when it names none (the singular-section reading).
    /// A divisor is a property of a (carrier, plan) PAIR, not of a board, so a board with two
    /// wires derives two -- and the `<rate>_<PLAN>` const suffix every arm already spells keeps
    /// them apart without a naming change. Order is table order, so a board's emissions follow
    /// the order its rows are written in.
    #[must_use]
    pub fn carrier_points(&self, role: &str) -> Vec<(&Carrier, &Plan)> {
        self.carriers
            .iter()
            .filter(|carrier| carrier.role == role && carrier.baud > 0)
            .filter_map(|carrier| {
                let plan = if carrier.plan.is_empty() {
                    self.default_plan()
                } else {
                    self.plans.iter().find(|p| p.name == carrier.plan)
                };
                plan.map(|plan| (carrier, plan))
            })
            .collect()
    }
}


/// One bus a part can be reached over. The register MAP is shared between a part's buses; the
/// ADDRESS TRANSFORM is not, so each bus carries its own as a NAMED DISPATCH rather than an
/// expression (a part that declared only a bus kind would produce an SPI path wrong by 0x80,
/// and wrong only on writes).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceBus {
    /// The bus id (the `[buses.*]` key).
    pub name: String,
    /// The bus kind (`i2c`, `spi`).
    pub kind: String,
    /// The named transform applied to a register address on a READ.
    pub register_read_transform: String,
    /// The named transform applied to a register address on a WRITE.
    pub register_write_transform: String,
    /// The named read protocol the bus follows.
    pub read_protocol: String,
    /// The supported bus modes, in table order (SPI mode numbers; empty when not applicable).
    pub modes: Vec<Int>,
}

/// One address strap: which pin contributes which address bit, and the address each tie yields.
/// The part states the model; a CARRIER fixes the strap. A default here would be a guess that
/// compiles, so the strap is deliberately never defaulted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AddressStrap {
    /// The part's pin name (`SDO`).
    pub pin: String,
    /// The address bit this pin contributes.
    pub bit: i64,
    /// The address when the pin is tied low.
    pub low: Int,
    /// The address when the pin is tied high.
    pub high: Int,
}

/// A part's address model: a base plus the straps that move it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceAddress {
    /// The bus the address belongs to.
    pub bus: String,
    /// The base address with every strap tied low.
    pub base: Int,
    /// The straps, in table order.
    pub straps: Vec<AddressStrap>,
}

/// A part's identity register and the SET of values that register may answer. A one-value check
/// rejects a genuine engineering sample, and a rejected part reads as "no sensor there" -- so
/// the accepted values are a set, and every part must state one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceIdentity {
    /// The register that answers the identity.
    pub reg: Int,
    /// The access width in bits.
    pub width: u32,
    /// Every accepted value, in table order.
    pub values: Vec<Int>,
    /// Why this part has NO identity register, when it has none. Empty for a part that does.
    ///
    /// Not every part can be identified, and a model that assumed otherwise could not describe
    /// parts that exist. A humidity sensor whose whole interface is a measurement request and a
    /// data fetch carries no readable id at all -- there is no register to read, so the question
    /// has no answer rather than an answer nobody has looked up.
    ///
    /// Stated rather than omitted, exactly as a reserved pin names its owner. An absence expressed
    /// as a missing section is indistinguishable from an unfinished table, and the two call for
    /// opposite responses. A part with no identity says so, and says why, so that a reader can
    /// tell a fact from a gap.
    ///
    /// A part with no identity can never reach the `identified` validation rung -- there is
    /// nothing to answer -- so anything wanting confidence in it must exercise it instead.
    pub absent: String,
}

/// One device register. `reg` is an OPERAND written on the wire, never an offset added to an
/// instance base -- the distinction is load-bearing, because a chip block's `offset` composes as
/// `base + *_OFF` and a device register composed that way would emit and be silently wrong.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceRegister {
    /// The register name (the `[registers.*]` key).
    pub name: String,
    /// The register address written on the wire.
    pub reg: Int,
    /// The width in bits. NOT restricted to a machine access width the way a chip block's is:
    /// a device's multi-byte quantity is read as one burst from a starting register, so a
    /// 20-bit left-justified reading is a single 24-bit register here.
    pub width: u32,
    /// The declared access (`read-only`, `write-only`, `read-write`).
    pub access: String,
    /// The declared fields, in table order.
    pub fields: Vec<Field>,
}

/// A named encoding table (`[enums.*]`): member name -> code. A member REPLACES an inherited
/// enum whole rather than merging into it -- two family members can give one register's codes
/// different meanings, and a half-inherited encoding is wrong for one of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceEnum {
    /// The encoding name (the `[enums.*]` key).
    pub name: String,
    /// The members, in table order.
    pub members: Vec<(String, Int)>,
}

/// One trimming-parameter read: which register, what width, what signedness, and how the value
/// is packed when it does not occupy whole registers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CalibrationRead {
    /// The parameter name (`dig_T1`).
    pub name: String,
    /// The starting register.
    pub reg: Int,
    /// The value width in bits (12 for a nibble-packed parameter).
    pub width: u32,
    /// Whether the value is signed. Not uniform within a record, and getting it backwards
    /// yields a driver that compiles, runs, and reports a plausible wrong answer.
    pub signed: bool,
    /// The named packing form, when the value does not occupy whole registers.
    pub packing: String,
}

/// A part's calibration record. Trimming parameters are READ from the part rather than being
/// constants, so what is described is the READ; `form` stays a NAMED DISPATCH into hand-written
/// per-language arithmetic (generating a struct reader is in scope, generating the compensation
/// math is not).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceCalibration {
    /// The record name (the `[calibration.*]` key).
    pub name: String,
    /// The conversion form -- selects which hand-written formula consumes the parameters.
    pub form: String,
    /// The multi-byte byte order (`little`).
    pub byte_order: String,
    /// The named scale of the compensated output.
    pub output_scale: String,
    /// Records whose result this one consumes, in table order.
    pub depends_on: Vec<String>,
    /// The described reads, in table order.
    pub reads: Vec<CalibrationRead>,
}

/// One declarative step of a part sequence. The vocabulary is the table's, and the description
/// is transport agnostic: one step list describes an I2C transaction, an SPI one, and a call
/// through a host import alike.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceStep {
    /// The step verb (`write-field`, `poll-field-until`, `burst-read`).
    pub step: String,
    /// The register the step touches (field steps).
    pub register: String,
    /// The field within that register (field steps).
    pub field: String,
    /// The literal the step writes or waits for.
    pub value: Option<Int>,
    /// Whether a poll is bounded, so an absent or wedged part surfaces as an error not a hang.
    pub bounded: bool,
    /// The register a burst starts at (burst steps).
    pub from: String,
    /// The table reference stating the burst length (burst steps) -- RESOLVED at emission.
    pub length_from: String,
}

/// The values `[sourcing] facts` may take, weakest last.
pub const SOURCING_FACTS: [&str; 2] = ["primary", "secondary"];

/// The values `[sourcing] validation` may take, weakest first.
pub const SOURCING_VALIDATION: [&str; 3] = ["none", "identified", "exercised"];

/// Where a part's facts came from, and what a physical part has been made to do.
///
/// Two axes rather than one ladder, because they answer different questions and a part can be
/// strong on one and absent on the other. Two members of one family can differ on where their
/// facts came from while agreeing that neither has been made to answer, and no single rank could
/// order that pair without calling one of the two shortfalls the smaller.
///
/// Stated per MEMBER and never on the family base. A base's sentences have different provenance
/// depending on which member reads them -- the BMx280 base is the BME280's own datasheet and the
/// BMP280's compatibility section -- so any tier written there would be false for one member
/// whichever value it took.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceSourcing {
    /// `primary`: the part's own datasheet. `secondary`: a primary vendor statement about this
    /// part carried by another document, which `derived_from` names.
    pub facts: String,
    /// The sibling part whose document carries the facts. Required by `secondary`, and resolved
    /// against the family so it cannot name a part that is not there.
    pub derived_from: String,
    /// `none`: no physical part of this type has been made to answer. `identified`: one answered
    /// its identity register, against a negative control. `exercised`: one produced measurements
    /// a driver decoded.
    pub validation: String,
    /// What was OBSERVED to earn a validation above `none`: what the part did, not the equipment
    /// that made it do so. Required above `none`, so a rank cannot be claimed without saying for
    /// what.
    pub evidence: String,
}

/// One part table: `kind = "device"` (an emitted part) or `"device-base"` (an authoring
/// convenience a member names with `base`, never emitted on its own).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceTable {
    /// The part family id.
    pub family: String,
    /// The part id (empty on a base).
    pub part: String,
    /// The base this member inherits from. AUTHORING ONLY: nothing downstream reads an
    /// inherited value, because a value that is only ever inherited is pinned in no emitted
    /// artifact and so cannot be checked for drift between languages.
    pub base: String,
    /// Whether this table is a base rather than a part.
    pub is_base: bool,
    /// The buses the part answers on, in table order.
    pub buses: Vec<DeviceBus>,
    /// The address model, when stated.
    pub address: Option<DeviceAddress>,
    /// The identity register and its accepted values, when stated.
    pub identity: Option<DeviceIdentity>,
    /// How well this part is sourced and how far it has been validated. Required of every
    /// emitted part; refused on a base.
    pub sourcing: Option<DeviceSourcing>,
    /// The registers, in table order.
    pub registers: Vec<DeviceRegister>,
    /// The named encodings, in table order.
    pub enums: Vec<DeviceEnum>,
    /// The measurement burst length in bytes (-1 = unstated).
    pub burst_length: i64,
    /// The calibration records, in table order.
    pub calibrations: Vec<DeviceCalibration>,
    /// The named sequences, in table order.
    pub sequences: Vec<(String, Vec<DeviceStep>)>,
}

impl DeviceTable {
    /// The bus named `name`, when declared.
    #[must_use]
    pub fn bus(&self, name: &str) -> Option<&DeviceBus> {
        self.buses.iter().find(|b| b.name == name)
    }

    /// The register named `name`, when declared.
    #[must_use]
    pub fn register(&self, name: &str) -> Option<&DeviceRegister> {
        self.registers.iter().find(|r| r.name == name)
    }

    /// The named encoding, when declared.
    #[must_use]
    pub fn enumeration(&self, name: &str) -> Option<&DeviceEnum> {
        self.enums.iter().find(|e| e.name == name)
    }
}

/// One parsed v2 strata file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Strata {
    /// A block layout.
    Block(BlockTable),
    /// The instance map.
    Instances(InstancesTable),
    /// The pin map.
    Pins(PinsTable),
    /// The parts table.
    Parts(PartsTable),
    /// A module CSP.
    Module(ModuleTable),
    /// A board BSP.
    Board(BoardTable),
    /// A connector standard -- the join vocabulary.
    HeaderStandard(HeaderStandardTable),
    /// An extension board.
    Extension(ExtensionTable),
    /// A part table from the `parts/` tree.
    Device(DeviceTable),
}


/// Splits `PA22` into (port letter lowercased, index), the bank-less spellings
/// `GP<n>` (RP-family) / `GPIO<n>` (ESP-family) into ('g', n), and the nRF spelling
/// `P<port>.<pin>` (`P0.08`) into (port digit, index) -- port groups resolve as
/// `port<char>` instance rows (`porta`, `port0`) in every derivation. None for anything else.
#[must_use]
pub fn split_pin(pin: &str) -> Option<(char, u32)> {
    if let Some(digits) = pin.strip_prefix("GPIO") {
        return digits.parse::<u32>().ok().map(|index| ('g', index));
    }
    if let Some(digits) = pin.strip_prefix("GP") {
        return digits.parse::<u32>().ok().map(|index| ('g', index));
    }
    let rest = pin.strip_prefix('P')?;
    if let Some((port_digits, index)) = rest.split_once('.') {
        let mut chars = port_digits.chars();
        let port = chars.next()?;
        if chars.next().is_some() || !port.is_ascii_digit() {
            return None;
        }
        return index.parse::<u32>().ok().map(|index| (port, index));
    }
    let mut chars = rest.chars();
    let port = chars.next()?.to_ascii_lowercase();
    if !port.is_ascii_alphabetic() {
        return None;
    }
    let index: String = chars.collect();
    let index = index.parse::<u32>().ok()?;
    Some((port, index))
}

fn upper_snake(text: &str) -> String {
    text.chars()
        .map(|c| if c == '-' || c == '.' { '_' } else { c.to_ascii_uppercase() })
        .collect()
}

fn snake(text: &str) -> String {
    text.chars()
        .map(|c| if c == '-' || c == '.' { '_' } else { c.to_ascii_lowercase() })
        .collect()
}


enum Item {
    /// `[name]`
    Section(String),
    /// `[[name]]`
    ArraySection(String),
    /// `key = value`
    KeyValue(String, RawValue),
}

/// Scans a v2 file into (line, item) pairs with the v0 value grammar and comment rules.
fn scan(text: &str) -> Result<Vec<(usize, Item)>, String> {
    let mut items = Vec::new();
    let mut lines = text.lines().enumerate().peekable();
    while let Some((index, physical)) = lines.next() {
        let line_number = index + 1;
        let mut logical = strip_comment(physical).trim_end().to_string();
        while brackets_open(&logical) {
            let Some((_, next)) = lines.next() else {
                return Err(err(line_number, "unterminated multiline value"));
            };
            logical.push(' ');
            logical.push_str(strip_comment(next).trim());
        }
        let line = logical.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix("[[").and_then(|l| l.strip_suffix("]]")) {
            items.push((line_number, Item::ArraySection(header.to_string())));
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            items.push((line_number, Item::Section(header.to_string())));
            continue;
        }
        let Some((key, rest)) = line.split_once('=') else {
            return Err(err(line_number, &format!("expected 'key = value', got '{line}'")));
        };
        let mut cursor = ValueCursor { text: rest.trim().as_bytes(), at: 0, line: line_number };
        items.push((line_number, Item::KeyValue(key.trim().to_string(), cursor.parse()?)));
    }
    Ok(items)
}

fn as_str(line: usize, key: &str, value: &RawValue) -> Result<String, String> {
    match value {
        RawValue::Str(s) => Ok(s.clone()),
        _ => Err(err(line, &format!("'{key}' must be a string"))),
    }
}

fn as_int(line: usize, key: &str, value: &RawValue) -> Result<Int, String> {
    match value {
        RawValue::Int(i) => Ok(*i),
        _ => Err(err(line, &format!("'{key}' must be an integer"))),
    }
}

fn as_pin_ref(line: usize, key: &str, value: &RawValue) -> Result<PinRef, String> {
    let RawValue::Inline(entries) = value else {
        return Err(err(line, &format!("'{key}' must be an inline table {{ pin = ..., pad = ... }}")));
    };
    let mut pin = PinRef { pin: String::new(), pad: -1, soft: false };
    for (k, v) in entries {
        match (k.as_str(), v) {
            ("pin", RawValue::Str(s)) => pin.pin = s.clone(),
            ("pad", RawValue::Int(i)) => pin.pad = i.value,
            ("soft", RawValue::Str(s)) => pin.soft = s == "true",
            ("soft", RawValue::Int(i)) => pin.soft = i.value != 0,
            (other, _) => return Err(err(line, &format!("unexpected pin key '{other}' in '{key}'"))),
        }
    }
    if pin.pin.is_empty() {
        return Err(err(line, &format!("'{key}' names no pin")));
    }
    Ok(pin)
}



/// Parses one v2 strata file, dispatching on `[table] kind`. LOUD with line numbers; every
/// file kind has a closed key set.
pub fn parse(text: &str) -> Result<Strata, String> {
    let text = rewrite_bools(text);
    let items = scan(&text)?;

    let mut at = 0usize;
    match items.first() {
        Some((_, Item::Section(name))) if name == "table" => at += 1,
        Some((line, _)) => return Err(err(*line, "a v2 strata file starts with [table]")),
        None => return Err("empty strata file".to_string()),
    }
    let mut header: Vec<(usize, String, RawValue)> = Vec::new();
    while at < items.len() {
        match &items[at] {
            (line, Item::KeyValue(k, v)) => header.push((*line, k.clone(), v.clone())),
            _ => break,
        }
        at += 1;
    }
    let kind = header
        .iter()
        .find(|(_, k, _)| k == "kind")
        .ok_or_else(|| "[table] must declare kind".to_string())
        .and_then(|(line, k, v)| as_str(*line, k, v))?;

    let rest = &items[at..];
    match kind.as_str() {
        "block" => build_block(&header, rest).map(Strata::Block),
        "instances" => build_instances(&header, rest).map(Strata::Instances),
        "pins" => build_pins(&header, rest).map(Strata::Pins),
        "parts" => build_parts(&header, rest).map(Strata::Parts),
        "module" => build_module(&header, rest).map(Strata::Module),
        "board" => build_board(&header, rest).map(Strata::Board),
        "header-standard" => build_header_standard(&header, rest).map(Strata::HeaderStandard),
        "extension" => build_extension(&header, rest).map(Strata::Extension),
        "device" => build_device(&header, rest, false).map(Strata::Device),
        "device-base" => build_device(&header, rest, true).map(Strata::Device),
        other => Err(format!("unknown strata kind '{other}'")),
    }
}

fn rewrite_bools(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let content_len = strip_comment(line).len();
        let (content, comment) = line.split_at(content_len);
        let rewritten = content.replace("= true", "= 1").replace("= false", "= 0");
        out.push_str(&rewritten);
        out.push_str(comment);
        out.push('\n');
    }
    out
}

fn header_str(header: &[(usize, String, RawValue)], key: &str) -> Result<String, String> {
    header
        .iter()
        .find(|(_, k, _)| k == key)
        .ok_or_else(|| format!("[table] must declare {key}"))
        .and_then(|(line, k, v)| as_str(*line, k, v))
}

fn header_str_opt(header: &[(usize, String, RawValue)], key: &str) -> Result<String, String> {
    match header.iter().find(|(_, k, _)| k == key) {
        Some((line, k, v)) => as_str(*line, k, v),
        None => Ok(String::new()),
    }
}

fn header_reject_unknown(
    header: &[(usize, String, RawValue)],
    allowed: &[&str],
) -> Result<(), String> {
    for (line, key, _) in header {
        if !allowed.contains(&key.as_str()) {
            return Err(err(*line, &format!("unexpected [table] key '{key}' for this kind -- the key set is closed")));
        }
    }
    Ok(())
}

fn build_block(
    header: &[(usize, String, RawValue)],
    items: &[(usize, Item)],
) -> Result<BlockTable, String> {
    header_reject_unknown(
        header,
        &["kind", "family", "block", "mode", "erased_value", "write_unit", "emit", "sources", "notes"],
    )?;
    let mut table = BlockTable {
        family: header_str(header, "family")?,
        block: header_str(header, "block")?,
        mode: header_str_opt(header, "mode")?,
        ..BlockTable::default()
    };

    if let Some((line, key, value)) = header.iter().find(|(_, k, _)| k == "emit") {
        let emit = as_str_array(*line, key, value)?;
        if emit.is_empty() {
            return Err(err(
                *line,
                "`emit` is empty, which would describe a layout no language states -- name the \
                 languages this block's readers use, or leave the key out for every language",
            ));
        }
        for (index, language) in emit.iter().enumerate() {
            if !["csharp", "rust", "swift"].contains(&language.as_str()) {
                return Err(err(
                    *line,
                    &format!("`emit` names '{language}' -- a block layout is emitted in csharp, rust and swift only"),
                ));
            }
            if emit[..index].contains(language) {
                return Err(err(*line, &format!("`emit` names '{language}' twice")));
            }
        }
        table.emit = Some(emit);
    }

    table.erased_value = match header.iter().find(|(_, k, _)| k == "erased_value") {
        Some((line, k, v)) => Some(as_int(*line, k, v)?),
        None => None,
    };
    if table.block == "flash" && table.erased_value.is_none() {
        return Err(format!(
            "block {}/{}: a flash block must declare `erased_value` -- what a word of the array reads \n             as when erased. It is NOT defaulted, because 0xffffffff is right for every part in \n             this tree except the STM32L0, so a default would be silently wrong exactly where the \n             value matters. Ask the part's own manual before writing one",
            table.family, table.block
        ));
    }
    if table.block != "flash" && table.erased_value.is_some() {
        return Err(format!(
            "block {}/{}: `erased_value` belongs to a flash block and this is not one -- a block with \n             no array to erase would be declaring a field nothing reads",
            table.family, table.block
        ));
    }
    if let Some(value) = table.erased_value {
        table.constants.push((String::from("ERASED_VALUE"), value));
    }

    table.write_unit = match header.iter().find(|(_, k, _)| k == "write_unit") {
        Some((line, k, v)) => Some(as_int(*line, k, v)?),
        None => None,
    };
    if table.block == "flash" && table.write_unit.is_none() {
        return Err(format!(
            "block {}/{}: a flash block must declare `write_unit` -- how many bytes the controller \n             programs in ONE operation. It is NOT defaulted: real controllers answer 2, 4, 8, 16, \n             32, 64 and 512, and a record laid out for the wrong one loses the torn-write property \n             it was laid out to have, without failing. Read it from the part's own manual, and \n             NEVER from a sibling family",
            table.family, table.block
        ));
    }
    if table.block != "flash" && table.write_unit.is_some() {
        return Err(format!(
            "block {}/{}: `write_unit` belongs to a flash block and this is not one -- a block with \n             no array to program would be declaring a field nothing reads",
            table.family, table.block
        ));
    }
    if let Some(value) = table.write_unit {
        if value.value <= 0 || (value.value & (value.value - 1)) != 0 {
            return Err(format!(
                "block {}/{}: `write_unit` is {} and must be a positive power of two -- every consumer \n             of it aligns a record to a unit boundary so that one command writes the unit that \n             makes the record valid, and a unit with no boundary cannot carry that",
                table.family, table.block, value.value
            ));
        }
        table.constants.push((String::from("WRITE_UNIT"), value));
    }

    enum At {
        None,
        Register(usize),
        Constants,
        Parameters,
        Sequence(usize),
        Facts,
        /// A documentation sub-table (`[facts.notes]`) -- parsed and ignored (the v0 rule).
        Ignored,
        Channel,
        Calibration(usize),
    }
    let mut at = At::None;
    for (line, item) in items {
        match item {
            Item::Section(name) => {
                at = match name.as_str() {
                    "constants" => At::Constants,
                    "parameters" => At::Parameters,
                    "facts" => At::Facts,
                    "facts.notes" => At::Ignored,
                    _ => {
                        if let Some(reg) = name.strip_prefix("registers.") {
                            table.registers.push(BlockRegister {
                                name: reg.to_string(),
                                offset: Int { value: 0, hex: false },
                                width: 0,
                                fields: Vec::new(),
                            });
                            At::Register(table.registers.len() - 1)
                        } else if let Some(record) = name.strip_prefix("calibration.") {
                            table.calibrations.push(Calibration {
                                name: record.to_string(),
                                form: String::new(),
                                coefficients: Vec::new(),
                            });
                            At::Calibration(table.calibrations.len() - 1)
                        } else {
                            return Err(err(*line, &format!("unexpected section '[{name}]' in a block file -- the key set is closed")));
                        }
                    }
                };
            }
            Item::ArraySection(name) => {
                if name == "channels" {
                    table.channels.push(Channel { index: 0, source: String::new(), package: String::new() });
                    at = At::Channel;
                    continue;
                }
                let Some(seq) = name.strip_prefix("sequences.") else {
                    return Err(err(*line, &format!("unexpected [[{name}]] in a block file -- the key set is closed")));
                };
                if table.sequences.last().is_none_or(|(n, _)| n != seq) {
                    table.sequences.push((seq.to_string(), Vec::new()));
                }
                table.sequences.last_mut().expect("just ensured").1.push(Step {
                    op: String::new(),
                    reg: String::new(),
                    value: None,
                    mask: None,
                    want: None,
                    want_below: None,
                    note: None,
                });
                at = At::Sequence(table.sequences.len() - 1);
            }
            Item::KeyValue(key, value) => match &at {
                At::None => return Err(err(*line, "key outside any section")),
                At::Constants => table.constants.push((key.clone(), as_int(*line, key, value)?)),
                At::Parameters => table.parameters.push((key.clone(), as_str(*line, key, value)?)),
                At::Ignored => {}
                At::Facts => match value {
                    RawValue::Int(int) => table.facts.push((key.clone(), Fact::Int(*int))),
                    RawValue::Float(text) => table.facts.push((key.clone(), Fact::Float(text.clone()))),
                    _ => return Err(err(*line, "fact must be a number")),
                },
                At::Channel => {
                    let channel = table.channels.last_mut().expect("open channel");
                    match (key.as_str(), value) {
                        ("index", RawValue::Int(int)) => channel.index = int.value,
                        ("source", RawValue::Str(s)) => channel.source = s.clone(),
                        ("package", RawValue::Str(s)) => channel.package = s.clone(),
                        ("enable", RawValue::Str(_)) => {}
                        (other, _) => {
                            return Err(err(*line, &format!("unexpected channel key '{other}'")));
                        }
                    }
                }
                At::Calibration(index) => {
                    let record = &mut table.calibrations[*index];
                    match (key.as_str(), value) {
                        ("form", RawValue::Str(s)) => record.form = s.clone(),
                        ("notes", RawValue::Str(_)) => {}
                        (coefficient, RawValue::Int(int)) => {
                            record.coefficients.push((coefficient.to_string(), *int));
                        }
                        (other, _) => {
                            return Err(err(*line, &format!("calibration '{other}' must be an integer coefficient")));
                        }
                    }
                }
                At::Register(index) => {
                    let register = &mut table.registers[*index];
                    match (key.as_str(), value) {
                        ("offset", v) => register.offset = as_int(*line, key, v)?,
                        ("width", v) => {
                            let width = as_int(*line, key, v)?.value;
                            if ![8, 16, 32].contains(&width) {
                                return Err(err(*line, "width must be 8, 16, or 32"));
                            }
                            register.width = width as u32;
                        }
                        ("notes", _) => {}
                        ("fields", RawValue::Inline(entries)) => {
                            for (field_name, spec) in entries {
                                let RawValue::Array(parts) = spec else {
                                    return Err(err(*line, "field spec must be [lsb, width]"));
                                };
                                let ints: Vec<i64> = parts
                                    .iter()
                                    .filter_map(|p| match p {
                                        RawValue::Int(i) => Some(i.value),
                                        _ => None,
                                    })
                                    .collect();
                                if ints.len() != 2 {
                                    return Err(err(*line, "field spec must be [lsb, width]"));
                                }
                                register.fields.push(Field {
                                    name: field_name.clone(),
                                    lsb: ints[0] as u32,
                                    width: ints[1] as u32,
                                });
                            }
                        }
                        (other, _) => {
                            return Err(err(*line, &format!("unexpected register key '{other}'")));
                        }
                    }
                }
                At::Sequence(index) => {
                    let step = table.sequences[*index].1.last_mut().expect("step exists");
                    match (key.as_str(), value) {
                        ("op", RawValue::Str(s)) => step.op = s.clone(),
                        ("reg", RawValue::Str(s)) => step.reg = s.clone(),
                        ("value", RawValue::Int(i)) => step.value = Some(StepValue::Literal(*i)),
                        ("value", RawValue::Str(s)) => match s.strip_prefix('$') {
                            Some(p) => step.value = Some(StepValue::Parameter(p.to_string())),
                            None => return Err(err(*line, "string step value must be a $parameter")),
                        },
                        ("mask", RawValue::Int(i)) => step.mask = Some(*i),
                        ("want", RawValue::Int(i)) => step.want = Some(*i),
                        ("want_below", RawValue::Int(i)) => step.want_below = Some(*i),
                        ("note", RawValue::Str(s)) => step.note = Some(s.clone()),
                        (other, _) => return Err(err(*line, &format!("unexpected step key '{other}'"))),
                    }
                }
            },
        }
    }
    for register in &table.registers {
        if register.width == 0 {
            return Err(format!(
                "block {}/{}: register {} declares no width -- widths are data, not prose",
                table.block, table.mode, register.name
            ));
        }
    }
    Ok(table)
}

/// An enum member key may be written quoted (`"0" = 500`) when the code is numeric, since a bare
/// digit is not a key. The quotes are spelling, not name, and the scanner hands them through.
fn unquote(key: &str) -> &str {
    key.strip_prefix('"').and_then(|k| k.strip_suffix('"')).unwrap_or(key)
}

/// Refuses a non-integer number ANYWHERE in a device table, at any array/inline-table depth.
/// A part catalog's premise is the no-float tier: one `0.5` in one row would force a float
/// into every emitted language, so a fact that is not an integer must be restated as one (the
/// standby codes are microseconds for exactly this reason) or expressed as a named dispatch.
fn reject_floats(line: usize, key: &str, value: &RawValue) -> Result<(), String> {
    match value {
        RawValue::Float(text) => Err(err(
            line,
            &format!("'{key}' is the non-integer {text} -- a part table carries integers and named dispatch only, never a float"),
        )),
        RawValue::Array(items) => items.iter().try_for_each(|item| reject_floats(line, key, item)),
        RawValue::Inline(entries) => {
            entries.iter().try_for_each(|(k, v)| reject_floats(line, &format!("{key}.{k}"), v))
        }
        _ => Ok(()),
    }
}

fn as_int_array(line: usize, key: &str, value: &RawValue) -> Result<Vec<Int>, String> {
    let RawValue::Array(items) = value else {
        return Err(err(line, &format!("'{key}' must be an array of integers")));
    };
    items
        .iter()
        .map(|item| match item {
            RawValue::Int(int) => Ok(*int),
            _ => Err(err(line, &format!("'{key}' must be an array of integers"))),
        })
        .collect()
}

fn as_str_array(line: usize, key: &str, value: &RawValue) -> Result<Vec<String>, String> {
    let RawValue::Array(items) = value else {
        return Err(err(line, &format!("'{key}' must be an array of strings")));
    };
    items
        .iter()
        .map(|item| match item {
            RawValue::Str(text) => Ok(text.clone()),
            _ => Err(err(line, &format!("'{key}' must be an array of strings"))),
        })
        .collect()
}

fn build_fields(line: usize, value: &RawValue) -> Result<Vec<Field>, String> {
    let RawValue::Inline(entries) = value else {
        return Err(err(line, "'fields' must be an inline table of { name = [lsb, width] }"));
    };
    let mut fields = Vec::new();
    for (name, spec) in entries {
        let ints = as_int_array(line, "field spec", spec)?;
        if ints.len() != 2 {
            return Err(err(line, "field spec must be [lsb, width]"));
        }
        fields.push(Field { name: name.clone(), lsb: ints[0].value as u32, width: ints[1].value as u32 });
    }
    Ok(fields)
}

/// Parses a `parts/` device table: `kind = "device"` (a part) or `"device-base"` (the authoring
/// convenience its members name with `base`). Every section has a closed key set, and two
/// refusals are load-bearing rather than defensive:
///
/// - a `[registers.*]` may not spell `offset`. A chip block's `offset` composes as
///   `base + *_OFF`; a device register is an OPERAND written on the wire. The same name would
///   invite one wrong line that compiles.
/// - no fact may be a non-integer number, at any depth (see [`reject_floats`]).
///
/// Prose keys (`notes` everywhere, `[measurement] resolution_bits`) are accepted and carried no
/// further: a facts table emits values, and a sentence is not one.
fn build_device(
    header: &[(usize, String, RawValue)],
    items: &[(usize, Item)],
    is_base: bool,
) -> Result<DeviceTable, String> {
    header_reject_unknown(header, &["kind", "family", "part", "base", "sources", "notes"])?;
    let mut table = DeviceTable {
        family: header_str(header, "family")?,
        part: header_str_opt(header, "part")?,
        base: header_str_opt(header, "base")?,
        is_base,
        burst_length: -1,
        ..DeviceTable::default()
    };
    if is_base && !table.base.is_empty() {
        return Err(format!(
            "part base '{}' names a base of its own -- inheritance is one level, so that a member \
             states its deltas against exactly one table",
            table.family
        ));
    }
    if !is_base && table.part.is_empty() {
        return Err("a device table must declare its part id".to_string());
    }

    enum At {
        None,
        Bus(usize),
        Address,
        Strap(usize),
        Identity,
        Sourcing,
        Register(usize),
        Enum(usize),
        Measurement,
        Calibration(usize),
        CalibrationRead(usize),
        Sequence(usize),
    }
    let mut at = At::None;
    for (line, item) in items {
        match item {
            Item::Section(name) => {
                at = match name.as_str() {
                    "address" => {
                        table.address = Some(DeviceAddress::default());
                        At::Address
                    }
                    "identity" => {
                        table.identity.get_or_insert_with(DeviceIdentity::default);
                        At::Identity
                    }
                    "sourcing" => {
                        table.sourcing.get_or_insert_with(DeviceSourcing::default);
                        At::Sourcing
                    }
                    "measurement" => At::Measurement,
                    _ => {
                        if let Some(bus) = name.strip_prefix("buses.") {
                            table.buses.push(DeviceBus { name: bus.to_string(), ..DeviceBus::default() });
                            At::Bus(table.buses.len() - 1)
                        } else if let Some(reg) = name.strip_prefix("registers.") {
                            table.registers.push(DeviceRegister {
                                name: reg.to_string(),
                                ..DeviceRegister::default()
                            });
                            At::Register(table.registers.len() - 1)
                        } else if let Some(id) = name.strip_prefix("enums.") {
                            table.enums.push(DeviceEnum { name: id.to_string(), ..DeviceEnum::default() });
                            At::Enum(table.enums.len() - 1)
                        } else if let Some(record) = name.strip_prefix("calibration.") {
                            table.calibrations.push(DeviceCalibration {
                                name: record.to_string(),
                                ..DeviceCalibration::default()
                            });
                            At::Calibration(table.calibrations.len() - 1)
                        } else {
                            return Err(err(*line, &format!("unexpected section '[{name}]' in a part file -- the key set is closed")));
                        }
                    }
                };
            }
            Item::ArraySection(name) => {
                if name == "address.straps" {
                    let Some(address) = table.address.as_mut() else {
                        return Err(err(*line, "a strap must follow the [address] it moves"));
                    };
                    address.straps.push(AddressStrap::default());
                    at = At::Strap(address.straps.len() - 1);
                    continue;
                }
                if let Some(record) = name.strip_prefix("calibration.").and_then(|r| r.strip_suffix(".read")) {
                    let Some(index) = table.calibrations.iter().position(|c| c.name == record) else {
                        return Err(err(*line, &format!("a read must follow its [calibration.{record}] record")));
                    };
                    table.calibrations[index].reads.push(CalibrationRead::default());
                    at = At::CalibrationRead(index);
                    continue;
                }
                let Some(sequence) = name.strip_prefix("sequences.") else {
                    return Err(err(*line, &format!("unexpected [[{name}]] in a part file -- the key set is closed")));
                };
                if table.sequences.last().is_none_or(|(n, _)| n != sequence) {
                    table.sequences.push((sequence.to_string(), Vec::new()));
                }
                table.sequences.last_mut().expect("just ensured").1.push(DeviceStep::default());
                at = At::Sequence(table.sequences.len() - 1);
            }
            Item::KeyValue(key, value) => {
                reject_floats(*line, key, value)?;
                match &at {
                    At::None => return Err(err(*line, "key outside any section")),
                    At::Bus(index) => {
                        let bus = &mut table.buses[*index];
                        match (key.as_str(), value) {
                            ("kind", v) => bus.kind = as_str(*line, key, v)?,
                            ("register_read_transform", v) => bus.register_read_transform = as_str(*line, key, v)?,
                            ("register_write_transform", v) => bus.register_write_transform = as_str(*line, key, v)?,
                            ("read_protocol", v) => bus.read_protocol = as_str(*line, key, v)?,
                            ("modes", v) => bus.modes = as_int_array(*line, key, v)?,
                            ("notes", _) => {}
                            (other, _) => return Err(err(*line, &format!("unexpected bus key '{other}'"))),
                        }
                    }
                    At::Address => {
                        let address = table.address.as_mut().expect("open address");
                        match (key.as_str(), value) {
                            ("bus", v) => address.bus = as_str(*line, key, v)?,
                            ("base", v) => address.base = as_int(*line, key, v)?,
                            ("notes", _) => {}
                            (other, _) => return Err(err(*line, &format!("unexpected address key '{other}'"))),
                        }
                    }
                    At::Strap(index) => {
                        let strap = &mut table.address.as_mut().expect("open address").straps[*index];
                        match (key.as_str(), value) {
                            ("pin", v) => strap.pin = as_str(*line, key, v)?,
                            ("bit", v) => strap.bit = as_int(*line, key, v)?.value,
                            ("low", v) => strap.low = as_int(*line, key, v)?,
                            ("high", v) => strap.high = as_int(*line, key, v)?,
                            ("notes", _) => {}
                            (other, _) => return Err(err(*line, &format!("unexpected strap key '{other}'"))),
                        }
                    }
                    At::Identity => {
                        let identity = table.identity.as_mut().expect("open identity");
                        match (key.as_str(), value) {
                            ("reg", v) => identity.reg = as_int(*line, key, v)?,
                            ("width", v) => identity.width = as_int(*line, key, v)?.value as u32,
                            ("values", v) => identity.values = as_int_array(*line, key, v)?,
                            ("absent", v) => identity.absent = as_str(*line, key, v)?,
                            ("notes", _) => {}
                            (other, _) => return Err(err(*line, &format!("unexpected identity key '{other}'"))),
                        }
                    }
                    At::Sourcing => {
                        let sourcing = table.sourcing.as_mut().expect("open sourcing");
                        match (key.as_str(), value) {
                            ("facts", v) => sourcing.facts = as_str(*line, key, v)?,
                            ("derived_from", v) => sourcing.derived_from = as_str(*line, key, v)?,
                            ("validation", v) => sourcing.validation = as_str(*line, key, v)?,
                            ("evidence", v) => sourcing.evidence = as_str(*line, key, v)?,
                            ("notes", _) => {}
                            (other, _) => return Err(err(*line, &format!("unexpected sourcing key '{other}'"))),
                        }
                    }
                    At::Register(index) => {
                        let register = &mut table.registers[*index];
                        match (key.as_str(), value) {
                            ("offset", _) => {
                                return Err(err(*line, &format!(
                                    "register '{}' spells 'offset' -- a device register is an OPERAND written on the wire, so the key is 'reg'; 'offset' means base-relative and would compose as base + offset",
                                    register.name
                                )));
                            }
                            ("reg", v) => register.reg = as_int(*line, key, v)?,
                            ("width", v) => register.width = as_int(*line, key, v)?.value as u32,
                            ("access", v) => register.access = as_str(*line, key, v)?,
                            ("fields", v) => register.fields = build_fields(*line, v)?,
                            ("notes", _) => {}
                            (other, _) => return Err(err(*line, &format!("unexpected register key '{other}'"))),
                        }
                    }
                    At::Enum(index) => {
                        let encoding = &mut table.enums[*index];
                        match (key.as_str(), value) {
                            ("notes", _) => {}
                            (member, RawValue::Int(int)) => {
                                encoding.members.push((unquote(member).to_string(), *int));
                            }
                            (other, _) => {
                                return Err(err(*line, &format!("enum member '{other}' must be an integer code")));
                            }
                        }
                    }
                    At::Measurement => match (key.as_str(), value) {
                        ("burst_length", v) => table.burst_length = as_int(*line, key, v)?.value,
                        ("resolution_bits", _) | ("notes", _) => {}
                        (other, _) => return Err(err(*line, &format!("unexpected measurement key '{other}'"))),
                    },
                    At::Calibration(index) => {
                        let record = &mut table.calibrations[*index];
                        match (key.as_str(), value) {
                            ("form", v) => record.form = as_str(*line, key, v)?,
                            ("byte_order", v) => record.byte_order = as_str(*line, key, v)?,
                            ("output_scale", v) => record.output_scale = as_str(*line, key, v)?,
                            ("depends_on", v) => record.depends_on = as_str_array(*line, key, v)?,
                            ("notes", _) => {}
                            (other, _) => return Err(err(*line, &format!("unexpected calibration key '{other}'"))),
                        }
                    }
                    At::CalibrationRead(index) => {
                        let read = table.calibrations[*index].reads.last_mut().expect("open read");
                        match (key.as_str(), value) {
                            ("name", v) => read.name = as_str(*line, key, v)?,
                            ("reg", v) => read.reg = as_int(*line, key, v)?,
                            ("width", v) => read.width = as_int(*line, key, v)?.value as u32,
                            ("signed", v) => read.signed = as_int(*line, key, v)?.value != 0,
                            ("packing", v) => read.packing = as_str(*line, key, v)?,
                            ("notes", _) => {}
                            (other, _) => return Err(err(*line, &format!("unexpected calibration-read key '{other}'"))),
                        }
                    }
                    At::Sequence(index) => {
                        let step = table.sequences[*index].1.last_mut().expect("open step");
                        match (key.as_str(), value) {
                            ("step", v) => step.step = as_str(*line, key, v)?,
                            ("register", v) => step.register = as_str(*line, key, v)?,
                            ("field", v) => step.field = as_str(*line, key, v)?,
                            ("value", v) => step.value = Some(as_int(*line, key, v)?),
                            ("bounded", v) => step.bounded = as_int(*line, key, v)?.value != 0,
                            ("from", v) => step.from = as_str(*line, key, v)?,
                            ("length_from", v) => step.length_from = as_str(*line, key, v)?,
                            ("notes", _) => {}
                            (other, _) => return Err(err(*line, &format!("unexpected step key '{other}'"))),
                        }
                    }
                }
            }
        }
    }

    for register in &table.registers {
        if register.width == 0 {
            return Err(format!(
                "part {}: register {} declares no width -- widths are data, not prose",
                if table.part.is_empty() { &table.family } else { &table.part },
                register.name
            ));
        }
    }
    if is_base && table.sourcing.is_some() {
        return Err(format!(
            "part base '{}' states [sourcing]. A base's facts are sourced differently for each member that inherits them, so the tier belongs to the member",
            table.family
        ));
    }
    Ok(table)
}

fn build_instances(
    header: &[(usize, String, RawValue)],
    items: &[(usize, Item)],
) -> Result<InstancesTable, String> {
    header_reject_unknown(header, &["kind", "family", "record", "sources", "notes"])?;
    let mut table = InstancesTable { family: header_str(header, "family")?, ..Default::default() };
    for (line, key, value) in header {
        if key == "record" {
            let RawValue::Array(parts) = value else {
                return Err(err(*line, "record must be an array of field names"));
            };
            for part in parts {
                match part {
                    RawValue::Str(s) => table.record.push(s.clone()),
                    _ => return Err(err(*line, "record entries must be strings")),
                }
            }
        }
    }
    if table.record.first().map(String::as_str) != Some("base") {
        return Err("instances record must start with 'base'".to_string());
    }

    type PendingRow = (usize, String, String, String, Vec<(String, i64)>);
    let mut current: Option<PendingRow> = None;
    let finish = |current: &mut Option<PendingRow>,
                      table: &mut InstancesTable|
     -> Result<(), String> {
        if let Some((line, name, block, port, values)) = current.take() {
            if name.is_empty() || block.is_empty() {
                return Err(err(line, "an instance row needs name and block"));
            }
            if name == NO_CONTROLLER {
                return Err(err(
                    line,
                    &format!(
                        "'{NO_CONTROLLER}' is reserved: it is what a pin row states when no \
                         controller reaches the cell, so no instance may be placed under it"
                    ),
                ));
            }
            let mut ordered = Vec::new();
            for field in &table.record {
                let Some((_, v)) = values.iter().find(|(k, _)| k == field) else {
                    return Err(err(line, &format!("instance '{name}' misses record field '{field}'")));
                };
                ordered.push(*v);
            }
            if values.len() != table.record.len() {
                let extra: Vec<&String> = values
                    .iter()
                    .map(|(k, _)| k)
                    .filter(|k| !table.record.contains(k))
                    .collect();
                return Err(err(line, &format!("instance '{name}' carries off-record fields {extra:?}")));
            }
            table.rows.push(InstanceRow { name, block, values: ordered, port });
        }
        Ok(())
    };

    for (line, item) in items {
        match item {
            Item::ArraySection(name) if name == "instances" => {
                finish(&mut current, &mut table)?;
                current = Some((*line, String::new(), String::new(), String::new(), Vec::new()));
            }
            Item::Section(name) | Item::ArraySection(name) => {
                return Err(err(*line, &format!("unexpected section '{name}' in instances -- the key set is closed")));
            }
            Item::KeyValue(key, value) => {
                let Some((_, name, block, port, values)) = current.as_mut() else {
                    return Err(err(*line, "key outside [[instances]]"));
                };
                match (key.as_str(), value) {
                    ("name", RawValue::Str(s)) => *name = s.clone(),
                    ("block", RawValue::Str(s)) => *block = s.clone(),
                    ("port", RawValue::Str(s)) => *port = s.clone(),
                    (field, RawValue::Int(i)) => values.push((field.to_string(), i.value)),
                    (other, _) => return Err(err(*line, &format!("unexpected instance key '{other}'"))),
                }
            }
        }
    }
    finish(&mut current, &mut table)?;
    let mut claimed: Vec<(char, &str)> = Vec::new();
    for row in &table.rows {
        if row.port.is_empty() {
            continue;
        }
        let Some(port) = row.port_char() else {
            return Err(format!(
                "instances: '{}' declares port '{}' -- a port group is ONE character, the one a \
                 pin name carries ('C' for PC10, '0' for P0.13)",
                row.name, row.port
            ));
        };
        if let Some((_, first)) = claimed.iter().find(|(c, _)| *c == port) {
            return Err(format!(
                "instances: '{}' and '{}' both declare port '{port}' -- a pin's port group resolves \
                 to one instance, so two claims make which one it is a matter of table order",
                first, row.name
            ));
        }
        claimed.push((port, &row.name));
    }
    Ok(table)
}

fn build_pins(
    header: &[(usize, String, RawValue)],
    items: &[(usize, Item)],
) -> Result<PinsTable, String> {
    header_reject_unknown(header, &["kind", "family", "sources", "notes"])?;
    let mut table = PinsTable { family: header_str(header, "family")?, ..Default::default() };
    let mut open = false;
    for (line, item) in items {
        match item {
            Item::ArraySection(name) if name == "pins" => {
                table.rows.push(PinRow {
                    pin: String::new(),
                    function: String::new(),
                    instance: String::new(),
                    signal: String::new(),
                    source: String::new(),
                });
                open = true;
            }
            Item::Section(name) | Item::ArraySection(name) => {
                return Err(err(*line, &format!("unexpected section '{name}' in pins -- the key set is closed")));
            }
            Item::KeyValue(key, value) => {
                if !open {
                    return Err(err(*line, "key outside [[pins]]"));
                }
                let row = table.rows.last_mut().expect("open row");
                match (key.as_str(), value) {
                    ("pin", RawValue::Str(s)) => row.pin = s.clone(),
                    ("function", RawValue::Str(s)) => row.function = s.clone(),
                    ("instance", RawValue::Str(s)) => row.instance = s.clone(),
                    ("signal", RawValue::Str(s)) => row.signal = s.clone(),
                    ("source", RawValue::Str(s)) => row.source = s.clone(),
                    (other, _) => return Err(err(*line, &format!("unexpected pin key '{other}'"))),
                }
            }
        }
    }
    for row in &table.rows {
        if split_pin(&row.pin).is_none() {
            return Err(format!("pins: '{}' is not a P<port><index> pin name", row.pin));
        }
        validate_pin_row(row)?;
    }
    Ok(table)
}

/// Hold a pin row to one of the two shapes, so that an absence and an omission stop looking alike.
///
/// Every field a shape uses is required, which is not tidiness: an empty string is legal in
/// neither field precisely so that it cannot stand in for a fact. An unrouted cell says what it is
/// out loud, carrying the citation that is the only check it can ever be given.
fn validate_pin_row(row: &PinRow) -> Result<(), String> {
    let pin = &row.pin;
    if row.function.is_empty() {
        return Err(format!(
            "pins: '{pin}' states no function -- a row is a (pin, function) CELL, and a row with no \
             function names no cell (an omitted function silently matches no binding forever)"
        ));
    }
    if row.instance.is_empty() {
        return Err(format!(
            "pins: '{pin}' function {} states no instance. If a controller reaches this cell, name \
             it; if NOTHING does, say so as a value -- instance = \"{NO_CONTROLLER}\" with the \
             `source` you read it from. An omitted field is not the same fact as an absent \
             controller, and only one of the two is checkable.",
            row.function
        ));
    }
    if row.source.is_empty() {
        return Err(format!(
            "pins: '{pin}' function {} states no source -- the pin map is evidence-only, and a row \
             with no citation cannot be told from one grown out of a binding",
            row.function
        ));
    }
    if row.is_unrouted() {
        if !row.signal.is_empty() {
            return Err(format!(
                "pins: '{pin}' function {} reaches no controller but names signal '{}' -- a cell \
                 with no controller has no signal, so the two together state a routing the row \
                 also denies",
                row.function, row.signal
            ));
        }
    } else if row.signal.is_empty() {
        return Err(format!(
            "pins: '{pin}' function {} routes to {} but names no signal -- which of the \
             instance's signals the cell carries is the half of the row a binding is checked \
             against",
            row.function, row.instance
        ));
    }
    Ok(())
}

/// Check a part's stated instruction-set profile AGAINST ITSELF.
///
/// The profile is stated as a name plus the two consequences a code generator must respect, and
/// the name is what decides both -- so this derives them from the name and refuses a row whose
/// three fields disagree. A name alone would not be checkable, and consequences alone would not
/// say which silicon they came from; stating both is what makes the row wrong out loud instead of
/// wrong in a register allocator.
///
/// The whole profile is optional -- families that have never stated one keep working -- but it is
/// all-or-nothing: a row that names an ISA must carry its consequences, because a half-stated
/// profile is the shape a reader would most confidently misread.
/// The core architectures this check knows. CLOSED on purpose, exactly as the RISC-V profile check
/// is: an unrecognized name is refused rather than carried, because a name nobody checked is a
/// name that can be wrong forever. Growing this list is the deliberate act of admitting a core.
const KNOWN_CORE_ARCHITECTURES: &[&str] = &[
    "cortex-m0",
    "cortex-m0plus",
    "cortex-m3",
    "cortex-m4",
    "cortex-m4f",
    "cortex-m7",
    "cortex-m7f",
    "cortex-m33",
    "hazard3",
];

/// A part's processor sockets: how many, what each can run, and whether they share memory.
///
/// What this is for, stated because the fields look redundant beside `isa` and are not. A target
/// is a selection an IMAGE makes over a part's cores, and one part admits several -- so the facts
/// layer has to say what there is to select FROM. Two sockets of the same architecture sharing
/// memory can be driven as one threaded system; two of different architectures need two images
/// whatever the memory looks like.
fn validate_part_cores(row: &PartRow) -> Result<(), String> {
    let part = &row.part;
    if row.cores.is_empty() {
        if row.cores_share_memory.is_some() {
            return Err(format!(
                "parts: {part} states cores_share_memory without stating `cores` -- there is nothing for the sockets to share"
            ));
        }
        return Ok(());
    }
    if row.cores.len() < 2 {
        return Err(format!(
            "parts: {part} states one core socket. `cores` describes a part with MORE THAN ONE, and the isa fields already describe a single core -- stating one here says the same thing in a second place"
        ));
    }
    if row.cores_share_memory.is_none() {
        return Err(format!(
            "parts: {part} states {} core sockets without stating cores_share_memory. That is half the test for whether they can be driven as ONE threaded system, and a default would decide it silently",
            row.cores.len()
        ));
    }
    let mut seen: Vec<&str> = Vec::new();
    for (socket, archs) in &row.cores {
        if socket.is_empty() {
            return Err(format!("parts: {part} has a core socket with no name"));
        }
        if seen.contains(&socket.as_str()) {
            return Err(format!("parts: {part} names core socket '{socket}' twice"));
        }
        seen.push(socket);
        if archs.is_empty() {
            return Err(format!(
                "parts: {part} core socket '{socket}' lists no architecture -- a socket that runs nothing is not a socket"
            ));
        }
        for arch in archs {
            if arch != &arch.to_ascii_lowercase() {
                return Err(format!(
                    "parts: {part} core architecture '{arch}' must be lowercase"
                ));
            }
            if !KNOWN_CORE_ARCHITECTURES.contains(&arch.as_str()) {
                return Err(format!(
                    "parts: {part} core socket '{socket}' names architecture '{arch}', which this check does not know -- an unknown name is refused rather than carried, because nothing downstream would ever disagree with it"
                ));
            }
        }
        let mut unique = archs.clone();
        unique.sort();
        unique.dedup();
        if unique.len() != archs.len() {
            return Err(format!(
                "parts: {part} core socket '{socket}' lists an architecture twice"
            ));
        }
    }
    Ok(())
}

impl PartRow {
    /// Whether the part's sockets can be driven as ONE threaded system, and why not when they
    /// cannot. `None` on a single-core part, which is not asked the question.
    ///
    /// The test is two conditions, not one: the sockets must reach one
    /// address space AND run the same architecture. Shared memory alone is not enough -- a part in
    /// some silicon lets one socket run Arm while the other runs RISC-V over the same memory, with
    /// atomics interoperating across the two, and its own datasheet says that arrangement "requires
    /// two separate program images".
    #[must_use]
    pub fn cores_combinable(&self) -> Option<Result<(), String>> {
        if self.cores.is_empty() {
            return None;
        }
        if self.cores_share_memory != Some(true) {
            return Some(Err("the sockets do not reach one address space".to_string()));
        }
        let common = self.cores[0]
            .1
            .iter()
            .find(|arch| self.cores.iter().all(|(_, archs)| archs.contains(arch)));
        match common {
            Some(_) => Some(Ok(())),
            None => Some(Err(
                "no single architecture is admissible in every socket, so one image cannot run on all of them"
                    .to_string(),
            )),
        }
    }
}

fn validate_part_isa(row: &PartRow) -> Result<(), String> {
    let part = &row.part;
    let stated = !row.isa.is_empty()
        || row.isa_registers != 0
        || !row.isa_muldiv.is_empty()
        || !row.isa_float.is_empty();
    if !stated {
        return Ok(());
    }
    if row.isa.is_empty() {
        return Err(format!(
            "parts: {part} states an ISA consequence (isa_registers/isa_muldiv/isa_float) without \
             naming the profile in `isa` -- the name is what the others are checked against"
        ));
    }
    if row.isa != row.isa.to_ascii_lowercase() {
        return Err(format!("parts: {part} isa '{}' must be lowercase", row.isa));
    }
    let (single, multi) = match row.isa.split_once('_') {
        Some((head, tail)) => (head, tail.split('_').collect::<Vec<_>>()),
        None => (row.isa.as_str(), Vec::new()),
    };
    let Some(rest) = single.strip_prefix("rv32").or_else(|| single.strip_prefix("rv64")) else {
        return Err(format!(
            "parts: {part} isa '{}' is not a RISC-V profile name (rv32.../rv64...) -- this check \
             derives the register count and the multiply path from the base letter and the \
             extension letters, so an unrecognized shape is refused rather than half-checked",
            row.isa
        ));
    };
    for name in &multi {
        if !matches!(*name, "zmmul" | "zicsr" | "zifencei") {
            return Err(format!(
                "parts: {part} isa '{}' names multi-letter extension '{name}', which this check \
                 does not know -- an unknown extension is refused rather than ignored, because \
                 ignoring it would silently accept a profile nobody has checked",
                row.isa
            ));
        }
    }
    let mut letters = rest.chars();
    let base = letters.next().ok_or_else(|| {
        format!("parts: {part} isa '{}' names no base integer set (expected e or i)", row.isa)
    })?;
    let expected_registers = match base {
        'e' => 16,
        'i' => 32,
        other => {
            return Err(format!(
                "parts: {part} isa '{}' has base '{other}', which is neither 'e' (16 registers) \
                 nor 'i' (32)",
                row.isa
            ))
        }
    };
    if row.isa_registers != expected_registers {
        return Err(format!(
            "parts: {part} isa '{}' is a '{base}' base, so it has {expected_registers} integer \
             registers, but isa_registers = {} -- the letter and the count must agree",
            row.isa, row.isa_registers
        ));
    }
    let has_m = letters.clone().any(|c| c == 'm');
    let has_zmmul = multi.contains(&"zmmul");
    let expected_muldiv = if has_m {
        "hardware"
    } else if has_zmmul {
        "multiply-only"
    } else {
        "soft"
    };
    if row.isa_muldiv != expected_muldiv {
        let reason = if has_m {
            "carries an 'm' extension (multiply and divide)"
        } else if has_zmmul {
            "carries 'zmmul' (multiply WITHOUT divide) and no 'm'"
        } else {
            "carries neither 'm' nor 'zmmul'"
        };
        return Err(format!(
            "parts: {part} isa '{}' {reason}, so isa_muldiv must be '{expected_muldiv}', not '{}'",
            row.isa, row.isa_muldiv
        ));
    }

    let has_f = letters.clone().any(|c| c == 'f');
    let has_d = letters.clone().any(|c| c == 'd');
    if letters.clone().any(|c| c == 'q') {
        return Err(format!(
            "parts: {part} isa '{}' names quad-precision float, which this check has no value for \
             -- refused rather than silently recorded as double",
            row.isa
        ));
    }
    if has_d && !has_f {
        return Err(format!(
            "parts: {part} isa '{}' names 'd' without 'f', but the double-precision extension is \
             defined as an extension of the single-precision one -- the name is malformed",
            row.isa
        ));
    }
    let expected_float = if has_d {
        "double"
    } else if has_f {
        "single"
    } else {
        "soft"
    };
    if row.isa_float != expected_float {
        let reason = if has_d {
            "carries 'd' (double, which subsumes single)"
        } else if has_f {
            "carries 'f' (single precision)"
        } else {
            "carries no floating-point extension"
        };
        return Err(format!(
            "parts: {part} isa '{}' {reason}, so isa_float must be '{expected_float}', not '{}'",
            row.isa, row.isa_float
        ));
    }
    Ok(())
}

fn build_parts(
    header: &[(usize, String, RawValue)],
    items: &[(usize, Item)],
) -> Result<PartsTable, String> {
    header_reject_unknown(header, &["kind", "family", "sources", "notes"])?;
    let mut table = PartsTable { family: header_str(header, "family")?, ..Default::default() };
    let mut open = false;
    for (line, item) in items {
        match item {
            Item::ArraySection(name) if name == "parts" => {
                table.rows.push(PartRow {
                    part: String::new(),
                    package: String::new(),
                    flash: 0,
                    ram: 0,
                    pins: Vec::new(),
                    pins_complete: false,
                    cores: Vec::new(),
                    cores_share_memory: None,
                    reserved: Vec::new(),
                    rails: Vec::new(),
                    rail_valid: Vec::new(),
                    isa: String::new(),
                    isa_registers: 0,
                    isa_muldiv: String::new(),
                    isa_float: String::new(),
                    dp_idcode: None,
                    device_id_reg: None,
                    device_id_mask: None,
                    device_id: None,
                    device_id_identifies: String::new(),
                });
                open = true;
            }
            Item::Section(name) | Item::ArraySection(name) => {
                return Err(err(*line, &format!("unexpected section '{name}' in parts -- the key set is closed")));
            }
            Item::KeyValue(key, value) => {
                if !open {
                    return Err(err(*line, "key outside [[parts]]"));
                }
                let row = table.rows.last_mut().expect("open row");
                match (key.as_str(), value) {
                    ("part", RawValue::Str(s)) => row.part = s.clone(),
                    ("package", RawValue::Str(s)) => row.package = s.clone(),
                    ("flash", RawValue::Int(i)) => row.flash = i.value,
                    ("ram", RawValue::Int(i)) => row.ram = i.value,
                    ("isa", RawValue::Str(s)) => row.isa = s.clone(),
                    ("isa_registers", RawValue::Int(i)) => row.isa_registers = i.value,
                    ("isa_muldiv", RawValue::Str(s)) => row.isa_muldiv = s.clone(),
                    ("isa_float", RawValue::Str(s)) => row.isa_float = s.clone(),
                    ("isa_source", RawValue::Str(_)) => {}
                    ("source", RawValue::Str(_)) => {}
                    ("identity_source", RawValue::Str(_)) => {}
                    ("dp_idcode", RawValue::Int(i)) => row.dp_idcode = Some(i.clone()),
                    ("device_id_reg", RawValue::Int(i)) => row.device_id_reg = Some(i.clone()),
                    ("device_id_mask", RawValue::Int(i)) => row.device_id_mask = Some(i.clone()),
                    ("device_id", RawValue::Int(i)) => row.device_id = Some(i.clone()),
                    ("device_id_identifies", RawValue::Str(s)) => {
                        if !DEVICE_ID_SCOPES.contains(&s.as_str()) {
                            return Err(err(
                                *line,
                                &format!(
                                    "device_id_identifies = '{s}' is not one of {} -- say whether \
                                     the value names THIS PART or a broader class",
                                    DEVICE_ID_SCOPES.join(", ")
                                ),
                            ));
                        }
                        row.device_id_identifies = s.clone();
                    }
                    ("pins", RawValue::Array(parts)) => {
                        for part in parts {
                            match part {
                                RawValue::Str(s) => row.pins.push(s.clone()),
                                _ => return Err(err(*line, "pins entries must be strings")),
                            }
                        }
                    }
                    ("pins_complete", RawValue::Int(i)) => row.pins_complete = i.value != 0,
                    ("cores", RawValue::Inline(entries)) => {
                        for (socket, value) in entries {
                            let RawValue::Array(items) = value else {
                                return Err(err(
                                    *line,
                                    &format!("core socket '{socket}' must list its architectures as an array, even when there is only one"),
                                ));
                            };
                            let mut archs = Vec::new();
                            for item in items {
                                match item {
                                    RawValue::Str(s) => archs.push(s.clone()),
                                    _ => {
                                        return Err(err(
                                            *line,
                                            &format!("core socket '{socket}': an architecture must be a string"),
                                        ));
                                    }
                                }
                            }
                            row.cores.push((socket.clone(), archs));
                        }
                    }
                    ("rails", RawValue::Inline(entries)) => {
                        for (rail, value) in entries {
                            let RawValue::Array(items) = value else {
                                return Err(err(*line, &format!("rail '{rail}' must list its pads as an array")));
                            };
                            let mut pins = Vec::new();
                            for item in items {
                                match item {
                                    RawValue::Str(s) => pins.push(s.clone()),
                                    _ => return Err(err(*line, &format!("rail '{rail}': a pad must be a string"))),
                                }
                            }
                            if pins.is_empty() {
                                return Err(err(*line, &format!("rail '{rail}' lists no pads")));
                            }
                            row.rails.push((rail.clone(), pins));
                        }
                    }
                    ("rail_valid", RawValue::Inline(entries)) => {
                        for (rail, value) in entries {
                            match value {
                                RawValue::Str(s) if s.split('.').count() == 3 && !s.split('.').any(str::is_empty) => {
                                    row.rail_valid.push((rail.clone(), s.clone()));
                                }
                                _ => {
                                    return Err(err(
                                        *line,
                                        &format!("rail_valid '{rail}' must name its field as \"instance.REGISTER.FIELD\""),
                                    ));
                                }
                            }
                        }
                    }
                    ("cores_share_memory", RawValue::Int(i)) => {
                        row.cores_share_memory = Some(i.value != 0);
                    }
                    ("reserved", RawValue::Inline(entries)) => {
                        for (pin, owner) in entries {
                            match owner {
                                RawValue::Str(s) if !s.is_empty() => {
                                    row.reserved.push((pin.clone(), s.clone()));
                                }
                                RawValue::Str(_) => {
                                    return Err(err(
                                        *line,
                                        &format!("reserved pin '{pin}' states an empty owner -- name the peripheral that holds it, or drop the entry"),
                                    ));
                                }
                                _ => {
                                    return Err(err(
                                        *line,
                                        &format!("reserved pin '{pin}' must name its owner as a string"),
                                    ));
                                }
                            }
                        }
                    }
                    (other, _) => return Err(err(*line, &format!("unexpected part key '{other}'"))),
                }
            }
        }
    }
    for row in &table.rows {
        validate_part_isa(row)?;
        validate_part_cores(row)?;
        row.check_identity(&table.family)?;
        for (rail, pins) in &row.rails {
            if row.rail_valid.iter().filter(|(r, _)| r == rail).count() != 1 {
                return Err(format!(
                    "parts: {} names rail '{rail}' but not exactly one rail_valid field for it -- a rail the part isolates is validated by one field",
                    row.part
                ));
            }
            for entry in pins {
                let ends: Vec<&str> = entry.split('-').collect();
                if ends.iter().any(|pin| !row.has_pin(pin)) {
                    return Err(format!(
                        "parts: {} puts {entry} on rail '{rail}', but its ends are not both in the part's pin list",
                        row.part
                    ));
                }
            }
        }
        for (rail, _) in &row.rail_valid {
            if !row.rails.iter().any(|(r, _)| r == rail) {
                return Err(format!(
                    "parts: {} states rail_valid for '{rail}', which lists no pads under rails",
                    row.part
                ));
            }
        }
        for (pin, owner) in &row.reserved {
            if !row.has_pin(pin) {
                return Err(format!(
                    "parts: {} reserves {pin} for {owner}, but {pin} is not in its pin list -- a reservation is a statement about a pin the part HAS, and one outside the list could never be checked against anything",
                    row.part
                ));
            }
        }
    }
    Ok(table)
}

fn build_binding(line: usize) -> Binding {
    let _ = line;
    Binding { gclk_gen: -1, reference_uv: -1, token: -1, slice: -1, ..Default::default() }
}

fn binding_key(
    line: usize,
    binding: &mut Binding,
    key: &str,
    value: &RawValue,
) -> Result<(), String> {
    match (key, value) {
        ("role", RawValue::Str(s)) => binding.role = s.clone(),
        ("kind", RawValue::Str(s)) => binding.kind = s.clone(),
        ("instance", RawValue::Str(s)) => binding.instance = s.clone(),
        ("function", RawValue::Str(s)) => binding.function = s.clone(),
        ("gclk_gen", RawValue::Int(i)) => binding.gclk_gen = i.value,
        ("token", RawValue::Int(i)) => binding.token = i.value,
        ("reference_uv", RawValue::Int(i)) => binding.reference_uv = i.value,
        ("slice", RawValue::Int(i)) => binding.slice = i.value,
        ("source", RawValue::Str(_)) => {}
        (signal, v @ RawValue::Inline(_)) => {
            binding.pins.push((signal.to_string(), as_pin_ref(line, signal, v)?));
        }
        (other, _) => return Err(err(line, &format!("unexpected binding key '{other}'"))),
    }
    Ok(())
}

fn control_pin_key(
    line: usize,
    pin: &mut ControlPin,
    key: &str,
    value: &RawValue,
) -> Result<(), String> {
    match (key, value) {
        ("name", RawValue::Str(s)) => pin.name = s.clone(),
        ("pin", RawValue::Str(s)) => pin.pin = s.clone(),
        ("active", RawValue::Str(s)) => {
            if !ACTIVE_LEVELS.contains(&s.as_str()) {
                return Err(err(
                    line,
                    &format!(
                        "control line '{}': active = '{s}' is not one of {} -- emitting an \
                         unrecognized level as active-high would be a claim nobody made",
                        pin.name,
                        ACTIVE_LEVELS.join(", ")
                    ),
                ));
            }
            pin.active = s.clone();
        }
        ("pull", RawValue::Str(s)) => {
            if !PULL_STATES.contains(&s.as_str()) {
                return Err(err(
                    line,
                    &format!(
                        "control line '{}': pull = '{s}' is not one of {} -- and leaving the key                          out is not the same as writing 'none', which is why the word exists",
                        pin.name,
                        PULL_STATES.join(", ")
                    ),
                ));
            }
            pin.pull = s.clone();
        }
        ("kind", RawValue::Str(s)) => pin.kind = s.clone(),
        ("role", RawValue::Str(s)) => pin.role = s.clone(),
        ("address", RawValue::Int(i)) => pin.address = i.value,
        ("twin", v @ RawValue::Inline(_)) => pin.twin = as_pin_ref(line, "twin", v)?.pin,
        ("reserved", RawValue::Int(i)) => pin.reserved = i.value != 0,
        ("input_only", RawValue::Int(i)) => pin.input_only = i.value != 0,
        ("source", RawValue::Str(_)) => {}
        (other, _) => return Err(err(line, &format!("unexpected control-pin key '{other}'"))),
    }
    Ok(())
}

fn build_module(
    header: &[(usize, String, RawValue)],
    items: &[(usize, Item)],
) -> Result<ModuleTable, String> {
    header_reject_unknown(header, &["kind", "module", "family", "part", "sources", "notes"])?;
    let mut table = ModuleTable {
        module: header_str(header, "module")?,
        family: header_str(header, "family")?,
        part: header_str(header, "part")?,
        ..Default::default()
    };
    enum At {
        None,
        Binding,
        ModulePin,
    }
    let mut at = At::None;
    for (line, item) in items {
        match item {
            Item::ArraySection(name) if name == "bindings" => {
                table.bindings.push(build_binding(*line));
                at = At::Binding;
            }
            Item::ArraySection(name) if name == "module_pins" => {
                table.module_pins.push(ControlPin::default());
                at = At::ModulePin;
            }
            Item::Section(name) | Item::ArraySection(name) => {
                return Err(err(*line, &format!("unexpected section '{name}' in a module file -- the key set is closed")));
            }
            Item::KeyValue(key, value) => match at {
                At::None => return Err(err(*line, "key outside any section")),
                At::Binding => {
                    binding_key(*line, table.bindings.last_mut().expect("open"), key, value)?;
                }
                At::ModulePin => {
                    control_pin_key(*line, table.module_pins.last_mut().expect("open"), key, value)?;
                }
            },
        }
    }
    Ok(table)
}

/// The active levels a control line may state. A CLOSED vocabulary, and absence is a PARSE ERROR:
/// an omitted level emits as active-high in every language, so a board declining to claim one and a
/// board claiming the common answer would produce identical output.
const EXTENSION_ACTIVE: [&str; 4] = ["low", "high", "none", "unknown"];

/// The device kinds an extension row may declare. `pwm-out` is a line the host drives with a PWM
/// output, which a plain `gpio-out` cannot say: on a pad a board already binds to PWM, the first
/// shares that binding and the second takes the pad from it.
const EXTENSION_DEVICE_KINDS: [&str; 6] =
    ["gpio-in", "gpio-out", "pwm-out", "analog-in", "spi-device", "i2c-device"];

/// The line names each bus kind states, in the order a reader expects them.
fn extension_bus_lines(kind: &str) -> &'static [&'static str] {
    match kind {
        "spi" => &["ss", "mosi", "miso", "sck"],
        "i2c" => &["sda", "scl"],
        "uart" => &["rx", "tx"],
        _ => &[],
    }
}

fn build_header_standard(
    header: &[(usize, String, RawValue)],
    items: &[(usize, Item)],
) -> Result<HeaderStandardTable, String> {
    header_reject_unknown(header, &["kind", "standard", "sources", "notes"])?;
    let mut table =
        HeaderStandardTable { standard: header_str(header, "standard")?, ..Default::default() };
    let mut open = false;
    for (line, item) in items {
        match item {
            Item::ArraySection(name) if name == "pins" => {
                table.pins.push(StandardPin { number: -1, ..Default::default() });
                open = true;
            }
            Item::Section(name) | Item::ArraySection(name) => {
                return Err(err(
                    *line,
                    &format!("unexpected section '{name}' in a header standard -- it states [[pins]] and nothing else"),
                ));
            }
            Item::KeyValue(key, value) => {
                if !open {
                    return Err(err(*line, "key outside any section"));
                }
                let row = table.pins.last_mut().expect("open");
                match key.as_str() {
                    "number" => row.number = as_int(*line, key, value)?.value,
                    "signal" => row.signal = as_str(*line, key, value)?,
                    "aka" => row.aka = as_str(*line, key, value)?,
                    "routable" => row.routable = as_int(*line, key, value)?.value != 0,
                    "description" => row.description = as_str(*line, key, value)?,
                    other => {
                        return Err(err(
                            *line,
                            &format!("unexpected standard pin key '{other}' -- a position states number, signal, routable, description and optionally aka"),
                        ));
                    }
                }
            }
        }
    }
    validate_header_standard(&table)?;
    Ok(table)
}

fn validate_header_standard(table: &HeaderStandardTable) -> Result<(), String> {
    if table.standard.is_empty() {
        return Err("a header standard states no standard id".to_string());
    }
    if table.pins.is_empty() {
        return Err(format!(
            "standard '{}' defines no position -- a vocabulary nothing can be said in is a name, not a fact",
            table.standard
        ));
    }
    for row in &table.pins {
        if row.number < 1 {
            return Err(format!(
                "standard '{}': position '{}' states no pin number -- a position without one cannot be checked against a document",
                table.standard, row.signal
            ));
        }
        if row.signal.is_empty() || row.description.is_empty() {
            return Err(format!(
                "standard '{}': the position at pin {} states no {}",
                table.standard,
                row.number,
                if row.signal.is_empty() { "signal" } else { "description" }
            ));
        }
        if table.pins.iter().filter(|other| other.signal == row.signal).count() > 1 {
            return Err(format!(
                "standard '{}' defines the position '{}' twice -- a join key is a name, and two rows sharing one make a join ambiguous rather than redundant",
                table.standard, row.signal
            ));
        }
        if table.pins.iter().filter(|other| other.number == row.number).count() > 1 {
            return Err(format!(
                "standard '{}' puts two positions on pin {}",
                table.standard, row.number
            ));
        }
        if !row.aka.is_empty() && table.pin(&row.aka).is_some() {
            return Err(format!(
                "standard '{}': '{}' is recorded as another spelling of '{}' AND defined as a position of its own -- one position, one join key",
                table.standard, row.aka, row.signal
            ));
        }
    }
    Ok(())
}

fn build_extension(
    header: &[(usize, String, RawValue)],
    items: &[(usize, Item)],
) -> Result<ExtensionTable, String> {
    header_reject_unknown(
        header,
        &["kind", "extension", "vendor", "standard", "kit_identifier", "sources", "notes"],
    )?;
    let mut table = ExtensionTable {
        extension: header_str(header, "extension")?,
        vendor: header_str(header, "vendor")?,
        standard: header_str(header, "standard")?,
        kit_identifier: -1,
        ..Default::default()
    };
    for (line, key, value) in header {
        if key == "kit_identifier" {
            table.kit_identifier = as_int(*line, key, value)?.value;
        }
    }

    enum At {
        None,
        Bus,
        Device,
        Revision,
        Socket,
        /// A line of the socket at this index (`[[connectors.<name>.pins]]`).
        SocketLine(usize),
        /// A feature that is a wire between two positions of the connector, or a part with no line
        /// at all. Neither can be a device row, and both are read and discarded here: they carry
        /// no address and nothing resolves through them.
        Prose,
    }
    let mut at = At::None;
    for (line, item) in items {
        match item {
            Item::ArraySection(name) if name == "buses" => {
                table.buses.push(ExtensionBus::default());
                at = At::Bus;
            }
            Item::ArraySection(name) if name == "devices" => {
                table.devices.push(ExtensionDevice { address: -1, ..Default::default() });
                at = At::Device;
            }
            Item::ArraySection(name) if name == "revisions" => {
                table.revisions.push(ExtensionRevision::default());
                at = At::Revision;
            }
            Item::ArraySection(name) if name == "connectors" => {
                table.sockets.push(ExtensionSocket::default());
                at = At::Socket;
            }
            Item::ArraySection(name) if name.starts_with("connectors.") && name.ends_with(".pins") => {
                let socket = &name["connectors.".len()..name.len() - ".pins".len()];
                let Some(index) = table.sockets.iter().position(|s| s.name == socket) else {
                    return Err(err(
                        *line,
                        &format!("'[[{name}]]' names socket '{socket}', which no [[connectors]] row above it declares"),
                    ));
                };
                table.sockets[index].lines.push(ExtensionSocketLine::default());
                at = At::SocketLine(index);
            }
            Item::ArraySection(name) if name == "loopbacks" || name == "unbound" => {
                at = At::Prose;
            }
            Item::Section(name) | Item::ArraySection(name) => {
                return Err(err(
                    *line,
                    &format!("unexpected section '{name}' in an extension file -- the key set is closed"),
                ));
            }
            Item::KeyValue(key, value) => match at {
                At::None => return Err(err(*line, "key outside any section")),
                At::Prose => {}
                At::Revision => {
                    let row = table.revisions.last_mut().expect("open revision");
                    match key.as_str() {
                        "name" => row.name = as_str(*line, key, value)?,
                        "source" => row.source = as_str(*line, key, value)?,
                        other => {
                            return Err(err(
                                *line,
                                &format!("unexpected revision key '{other}' -- a revision states name and source"),
                            ));
                        }
                    }
                }
                At::Socket => {
                    let row = table.sockets.last_mut().expect("open socket");
                    match key.as_str() {
                        "name" => row.name = as_str(*line, key, value)?,
                        "standard" => row.standard = as_str(*line, key, value)?,
                        "source" => row.source = as_str(*line, key, value)?,
                        other => {
                            return Err(err(
                                *line,
                                &format!("unexpected socket key '{other}' (a socket states name, standard and source; its lines are [[connectors.<name>.pins]] rows)"),
                            ));
                        }
                    }
                }
                At::SocketLine(index) => {
                    let row = table.sockets[index].lines.last_mut().expect("open socket line");
                    match key.as_str() {
                        "signal" => row.signal = as_str(*line, key, value)?,
                        "host" => row.host = as_str(*line, key, value)?,
                        "revision" => row.revision = as_str(*line, key, value)?,
                        other => {
                            return Err(err(
                                *line,
                                &format!("unexpected socket line key '{other}' -- a line states signal and host, and revision where the wiring differs by one"),
                            ));
                        }
                    }
                }
                At::Bus => {
                    let row = table.buses.last_mut().expect("open");
                    match key.as_str() {
                        "role" => row.role = as_str(*line, key, value)?,
                        "kind" => row.kind = as_str(*line, key, value)?,
                        "source" => row.source = as_str(*line, key, value)?,
                        other => {
                            let names = extension_bus_lines(&row.kind);
                            if names.contains(&other) {
                                row.lines.push((other.to_string(), as_str(*line, key, value)?));
                            } else if row.kind.is_empty() {
                                return Err(err(
                                    *line,
                                    &format!("bus key '{other}' comes before the bus states its kind -- state `kind` first so the line names can be checked"),
                                ));
                            } else {
                                return Err(err(
                                    *line,
                                    &format!(
                                        "unexpected bus key '{other}' -- a {} bus states {}",
                                        row.kind,
                                        names.join(", ")
                                    ),
                                ));
                            }
                        }
                    }
                }
                At::Device => {
                    let row = table.devices.last_mut().expect("open");
                    match key.as_str() {
                        "name" => row.name = as_str(*line, key, value)?,
                        "kind" => row.kind = as_str(*line, key, value)?,
                        "signal" => row.signal = as_str(*line, key, value)?,
                        "bus" => row.bus = as_str(*line, key, value)?,
                        "active" => row.active = as_str(*line, key, value)?,
                        "part" => row.part = as_str(*line, key, value)?,
                        "source" => row.source = as_str(*line, key, value)?,
                        "address" => match value {
                            RawValue::Str(_) => {
                                let stated = as_str(*line, key, value)?;
                                if stated != "unknown" {
                                    return Err(err(
                                        *line,
                                        &format!("address '{stated}' is neither a number nor `unknown`"),
                                    ));
                                }
                            }
                            _ => row.address = as_int(*line, key, value)?.value,
                        },
                        other => {
                            return Err(err(
                                *line,
                                &format!("unexpected device key '{other}' in an extension -- a device states name, kind, and either signal or bus, plus active, part, address and source"),
                            ));
                        }
                    }
                }
            },
        }
    }
    validate_extension(&table)?;
    Ok(table)
}

/// An adapter's revisions and sockets, checked against each other.
///
/// A line is wired one way for every unit, or once for each revision. A socket position with a row
/// for some revisions and not others would resolve to nothing on a unit of a missing one, and one
/// with a row for every unit beside a row for one revision would be two statements of one wire --
/// so both are refused, and a position whose wiring depends on the revision names every revision.
fn validate_extension_sockets(table: &ExtensionTable) -> Result<(), String> {
    let name = &table.extension;
    for revision in &table.revisions {
        if revision.name.is_empty() || revision.source.is_empty() {
            return Err(format!(
                "extension '{name}': a revision states {}",
                if revision.name.is_empty() { "no name" } else { "no source" }
            ));
        }
        if table.revisions.iter().filter(|other| other.name == revision.name).count() > 1 {
            return Err(format!("extension '{name}' declares revision '{}' twice", revision.name));
        }
    }
    for socket in &table.sockets {
        if socket.name.is_empty() {
            return Err(format!("extension '{name}': a socket states no name"));
        }
        if table.sockets.iter().filter(|other| other.name == socket.name).count() > 1 {
            return Err(format!(
                "extension '{name}': two sockets are named '{}' -- an adapter with two sockets of one standard numbers them",
                socket.name
            ));
        }
        if !CONNECTOR_STANDARDS.contains(&socket.standard.as_str()) {
            return Err(format!(
                "extension '{name}': socket '{}' follows standard '{}', which is not one of {}",
                socket.name,
                socket.standard,
                CONNECTOR_STANDARDS.join("/")
            ));
        }
        if socket.source.is_empty() {
            return Err(format!("extension '{name}': socket '{}' is not SOURCE-CITED", socket.name));
        }
        if socket.lines.is_empty() {
            return Err(format!(
                "extension '{name}': socket '{}' wires no line -- a socket nothing reaches through is a name, not a fact",
                socket.name
            ));
        }
        for line in &socket.lines {
            if line.signal.is_empty() || line.host.is_empty() {
                return Err(format!(
                    "extension '{name}': a line of socket '{}' states {}",
                    socket.name,
                    if line.signal.is_empty() { "no signal" } else { "no host position" }
                ));
            }
            if !line.revision.is_empty() && !table.revisions.iter().any(|r| r.name == line.revision) {
                return Err(format!(
                    "extension '{name}': socket '{}' wires {} for revision '{}', which no [[revisions]] row declares",
                    socket.name, line.signal, line.revision
                ));
            }
            let rows: Vec<&ExtensionSocketLine> =
                socket.lines.iter().filter(|other| other.signal == line.signal).collect();
            if line.revision.is_empty() {
                if rows.len() > 1 {
                    return Err(format!(
                        "extension '{name}': socket '{}' wires {} for every unit and again -- one wire, one statement; a line that differs by revision states one row per revision and none for every unit",
                        socket.name, line.signal
                    ));
                }
                continue;
            }
            for revision in &table.revisions {
                let stated = rows.iter().filter(|row| row.revision == revision.name).count();
                if stated != 1 {
                    return Err(format!(
                        "extension '{name}': socket '{}' wires {} by revision, and states it {stated} times for revision '{}' -- a line wired by revision names every revision once, or a unit of that one resolves to {}",
                        socket.name,
                        line.signal,
                        revision.name,
                        if stated == 0 { "nothing" } else { "two wires" }
                    ));
                }
            }
        }
        let wirings: Vec<Option<&str>> = if table.revisions.is_empty() {
            vec![None]
        } else {
            table.revisions.iter().map(|r| Some(r.name.as_str())).collect()
        };
        for revision in wirings {
            let mut seen: Vec<(&str, &str)> = Vec::new();
            for line in &socket.lines {
                if !line.revision.is_empty() && Some(line.revision.as_str()) != revision {
                    continue;
                }
                if let Some((other, _)) = seen.iter().find(|(_, host)| *host == line.host) {
                    return Err(format!(
                        "extension '{name}': socket '{}' wires both {other} and {} to host position {}{} -- one hole, one line",
                        socket.name,
                        line.signal,
                        line.host,
                        revision.map(|r| format!(" on revision '{r}'")).unwrap_or_default()
                    ));
                }
                seen.push((line.signal.as_str(), line.host.as_str()));
            }
        }
    }
    Ok(())
}

fn validate_extension(table: &ExtensionTable) -> Result<(), String> {
    if table.extension.is_empty() || table.vendor.is_empty() || table.standard.is_empty() {
        return Err("an extension states extension, vendor and standard".to_string());
    }
    if table.buses.is_empty() && table.devices.is_empty() && table.sockets.is_empty() {
        return Err(format!(
            "extension '{}' presents neither a bus, a device nor a socket -- an extension nothing reaches through is a name, not a fact",
            table.extension
        ));
    }
    validate_extension_sockets(table)?;
    for bus in &table.buses {
        if bus.role.is_empty() || bus.source.is_empty() {
            return Err(format!(
                "extension '{}': a bus states {}",
                table.extension,
                if bus.role.is_empty() { "no role" } else { "no source" }
            ));
        }
        let expected = extension_bus_lines(&bus.kind);
        if expected.is_empty() {
            return Err(format!(
                "extension '{}': bus '{}' is of kind '{}', which is not one of {}",
                table.extension,
                bus.role,
                bus.kind,
                CONNECTOR_BUS_SIGNALS.join("/")
            ));
        }
        for name in expected {
            if !bus.lines.iter().any(|(line, _)| line == name) {
                return Err(format!(
                    "extension '{}': {} bus '{}' states no {} -- a bus that names some of its lines and not others is a partial wiring, and the missing one reads as absent from the connector",
                    table.extension, bus.kind, bus.role, name
                ));
            }
        }
        if table.buses.iter().filter(|other| other.role == bus.role).count() > 1 {
            return Err(format!(
                "extension '{}': two buses are named '{}'",
                table.extension, bus.role
            ));
        }
    }
    for device in &table.devices {
        if device.name.is_empty() || device.source.is_empty() {
            return Err(format!(
                "extension '{}': a device states {}",
                table.extension,
                if device.name.is_empty() { "no name" } else { "no source" }
            ));
        }
        if !EXTENSION_DEVICE_KINDS.contains(&device.kind.as_str()) {
            return Err(format!(
                "extension '{}': device '{}' is of kind '{}', which is not one of {}",
                table.extension,
                device.name,
                device.kind,
                EXTENSION_DEVICE_KINDS.join("/")
            ));
        }
        if device.signal.is_empty() == device.bus.is_empty() {
            return Err(format!(
                "extension '{}': device '{}' states {} -- a device is EITHER on a connector position or on a bus, never both and never neither",
                table.extension,
                device.name,
                if device.signal.is_empty() { "neither a signal nor a bus" } else { "both a signal and a bus" }
            ));
        }
        if !device.bus.is_empty() && !table.buses.iter().any(|b| b.role == device.bus) {
            return Err(format!(
                "extension '{}': device '{}' answers on bus '{}', which no [[buses]] row declares",
                table.extension, device.name, device.bus
            ));
        }
        if !device.signal.is_empty() && !EXTENSION_ACTIVE.contains(&device.active.as_str()) {
            return Err(format!(
                "extension '{}': device '{}' states active '{}' -- one of {} is required, and ABSENCE REFUSES: an omitted level emits as active-high, so a board declining to claim one would be indistinguishable from a board claiming the common answer",
                table.extension,
                device.name,
                device.active,
                EXTENSION_ACTIVE.join("/")
            ));
        }
        if table.devices.iter().filter(|other| other.name == device.name).count() > 1 {
            return Err(format!(
                "extension '{}': two devices are named '{}'",
                table.extension, device.name
            ));
        }
    }
    let mut seen: Vec<String> = Vec::new();
    for bus in &table.buses {
        for (_, position) in &bus.lines {
            if seen.contains(position) {
                return Err(format!(
                    "extension '{}' uses connector position '{}' twice -- one position is one hole, and two claims on it cannot both be wired",
                    table.extension, position
                ));
            }
            seen.push(position.clone());
        }
    }
    for device in &table.devices {
        if device.signal.is_empty() {
            continue;
        }
        if seen.contains(&device.signal) {
            return Err(format!(
                "extension '{}' uses connector position '{}' twice -- one position is one hole, and two claims on it cannot both be wired",
                table.extension, device.signal
            ));
        }
        seen.push(device.signal.clone());
    }
    Ok(())
}

fn build_board(
    header: &[(usize, String, RawValue)],
    items: &[(usize, Item)],
) -> Result<BoardTable, String> {
    header_reject_unknown(
        header,
        &[
            "kind", "board", "vendor", "maker", "product", "family", "module", "part", "product_model",
            "pin_labels", "sources", "notes",
        ],
    )?;
    let mut table = BoardTable {
        board: header_str(header, "board")?,
        vendor: header_str(header, "vendor")?,
        maker: header_str_opt(header, "maker")?,
        product: header_str_opt(header, "product")?,
        family: header_str_opt(header, "family")?,
        module: header_str_opt(header, "module")?,
        part: header_str_opt(header, "part")?,
        pin_labels: header_str_opt(header, "pin_labels")?,
        ..Default::default()
    };
    if !table.pin_labels.is_empty() && table.pin_labels != "chip" {
        return Err(format!(
            "board '{}' states pin_labels = '{}' -- 'chip' (the board prints the chip's own pin names), or leave it out",
            table.board, table.pin_labels
        ));
    }
    for (line, key, value) in header {
        if key == "product_model" {
            table.product_model = as_int(*line, key, value)?.value;
        }
    }
    if table.family.is_empty() == table.module.is_empty() {
        return Err("a board names exactly one of family/module".to_string());
    }
    if pascal(&table.vendor).is_empty() || !pascal(&table.vendor).chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(format!(
            "board '{}' states vendor '{}', which does not make a namespace segment -- kebab-case ASCII, as `raspberry-pi` does",
            table.board, table.vendor
        ));
    }
    if !table.family.is_empty() && table.part.is_empty() {
        return Err("a family board must name its exact part".to_string());
    }

    enum At {
        None,
        Carrier,
        Memory,
        /// A named region's fitted-device record (`[memory.<region>.device]`).
        MemoryDevice(usize),
        /// One read configuration of a named region (`[[memory.<region>.reads]]`).
        MemoryRead(usize),
        Binding,
        Plan,
        Device,
        Discriminator,
        Connector,
        /// A named connector's bus list (`[[connectors.<name>.buses]]`).
        ConnectorBus(usize),
        /// A named connector's pin list (`[[connectors.<name>.pins]]`).
        ConnectorPin(usize),
        /// The board's debug-access record (`[debug]`).
        Debug,
        /// The bootloader its product ships (`[bootloader]`).
        Bootloader,
        /// How its C# interpreter firmware is built (`[csharp_interpreter]`).
        Interpreter,
        /// Where it keeps its stored settings (`[stored_settings]`).
        StoredSettings,
        /// Where it keeps a flash region a board package writes (`[flash_region]`).
        FlashRegion,
    }
    let mut at = At::None;
    let mut memory_source_cited = false;
    for (line, item) in items {
        match item {
            Item::Section(name) if name == "carrier" => {
                table.carriers.push(Carrier { default: true, ..Carrier::default() });
                at = At::Carrier;
            }
            Item::ArraySection(name) if name == "carriers" => {
                table.carriers.push(Carrier::default());
                at = At::Carrier;
            }
            Item::Section(name) | Item::ArraySection(name) if name == "memory" => {
                table
                    .memory
                    .push(MemoryRegion { base: -1, device_size: -1, ..MemoryRegion::default() });
                at = At::Memory;
            }
            Item::Section(name) if name == "debug" => {
                if table.debug.is_some() {
                    return Err(err(
                        *line,
                        "a board states [debug] once -- how a debugger reaches this board is one \
                         fact, and a second section would be a second answer to it",
                    ));
                }
                table.debug = Some(DebugAccess::default());
                at = At::Debug;
            }
            Item::Section(name) if name == "bootloader" => {
                if table.bootloader.is_some() {
                    return Err(err(
                        *line,
                        "a board states [bootloader] once -- the bootloader its product ships is one \
                         fact, and a second section would be a second answer to it",
                    ));
                }
                table.bootloader = Some(BootloaderLayout { base: -1, size: -1, ..BootloaderLayout::default() });
                at = At::Bootloader;
            }
            Item::Section(name) if name == "csharp_interpreter" => {
                if table.interpreter.is_some() {
                    return Err(err(
                        *line,
                        "a board states [csharp_interpreter] once -- how its C# interpreter firmware is built \
                         is one choice, and a second section would be a second answer to it",
                    ));
                }
                table.interpreter = Some(InterpreterBuild::default());
                at = At::Interpreter;
            }
            Item::Section(name) if name == "stored_settings" => {
                if table.stored_settings.is_some() {
                    return Err(err(
                        *line,
                        "a board states [stored_settings] once -- where it keeps its stored settings is one \
                         place, and a second section would be a second answer to it",
                    ));
                }
                table.stored_settings =
                    Some(StoredSettings { offset: -1, size: -1, erase_unit: -1, slots: -1, ..StoredSettings::default() });
                at = At::StoredSettings;
            }
            Item::Section(name) if name == "flash_region" => {
                if table.flash_region.is_some() {
                    return Err(err(
                        *line,
                        "a board states [flash_region] once -- where it keeps the region is one place, and a \
                         second section would be a second answer to it",
                    ));
                }
                table.flash_region = Some(FlashRegion { offset: -1, size: -1, erase_unit: -1, ..FlashRegion::default() });
                at = At::FlashRegion;
            }
            Item::ArraySection(name) if name == "bindings" => {
                table.bindings.push(build_binding(*line));
                at = At::Binding;
            }
            Item::ArraySection(name) if name == "plans" => {
                table.plans.push(Plan::default());
                at = At::Plan;
            }
            Item::ArraySection(name) if name == "devices" => {
                table.devices.push(ControlPin::default());
                at = At::Device;
            }
            Item::ArraySection(name) if name == "discriminators" => {
                table.discriminators.push(Discriminator { expect: -1, ..Discriminator::default() });
                at = At::Discriminator;
            }
            Item::ArraySection(name) if name == "connectors" => {
                table.connectors.push(Connector::default());
                at = At::Connector;
            }
            Item::ArraySection(name)
                if name.starts_with("connectors.") && name.matches('.').count() == 2 =>
            {
                let mut parts = name.splitn(3, '.');
                let (_, connector, leaf) =
                    (parts.next(), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                let Some(index) = table.connectors.iter().position(|c| c.name == connector) else {
                    return Err(err(*line, &format!(
                        "'[[{name}]]' names connector '{connector}', which no [[connectors]] row above it declares"
                    )));
                };
                at = match leaf {
                    "buses" => {
                        table.connectors[index].buses.push(ConnectorBus::default());
                        At::ConnectorBus(index)
                    }
                    "pins" => {
                        table.connectors[index].pins.push(ConnectorPin::default());
                        At::ConnectorPin(index)
                    }
                    _ => {
                        return Err(err(*line, &format!(
                            "'{name}' is not a connector record -- a connector takes [[connectors.<name>.buses]] and [[connectors.<name>.pins]]"
                        )));
                    }
                };
            }
            Item::Section(name) | Item::ArraySection(name)
                if name.starts_with("memory.") && name.matches('.').count() == 2 =>
            {
                let mut parts = name.splitn(3, '.');
                let (_, region, leaf) = (parts.next(), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                let Some(index) = table.memory.iter().position(|r| r.name == region) else {
                    return Err(err(*line, &format!(
                        "'[{name}]' names region '{region}', which no [[memory]] row above it declares"
                    )));
                };
                at = match (leaf, item) {
                    ("device", Item::Section(_)) => At::MemoryDevice(index),
                    ("reads", Item::ArraySection(_)) => {
                        table.memory[index].reads.push(MemoryRead {
                            instruction: -1,
                            instruction_lines: -1,
                            address_lines: -1,
                            data_lines: -1,
                            dummy: -1,
                            dummy_datasheet: -1,
                            clock_hz: -1,
                            ..MemoryRead::default()
                        });
                        At::MemoryRead(index)
                    }
                    _ => {
                        return Err(err(*line, &format!(
                            "'{name}' is not a memory record -- a region takes [memory.<region>.device] and [[memory.<region>.reads]]"
                        )));
                    }
                };
            }
            Item::Section(name) | Item::ArraySection(name) => {
                return Err(err(*line, &format!("unexpected section '{name}' in a board file -- the key set is closed")));
            }
            Item::KeyValue(key, value) => match at {
                At::None => return Err(err(*line, "key outside any section")),
                At::Carrier => {
                    let Some(carrier) = table.carriers.last_mut() else {
                        return Err(err(*line, "carrier key outside a carrier section"));
                    };
                    match (key.as_str(), value) {
                        ("kind", RawValue::Str(s)) => carrier.kind = s.clone(),
                        ("usb_vid", RawValue::Int(i)) => carrier.usb_vid = i.value,
                        ("usb_pid", RawValue::Int(i)) => carrier.usb_pid = i.value,
                        ("role", RawValue::Str(s)) => carrier.role = s.clone(),
                        ("baud", RawValue::Int(i)) => carrier.baud = i.value,
                        ("plan", RawValue::Str(s)) => carrier.plan = s.clone(),
                        ("default", RawValue::Int(i)) => carrier.default = i.value != 0,
                        (other, _) => return Err(err(*line, &format!("unexpected carrier key '{other}'"))),
                    }
                }
                At::Memory => match (key.as_str(), value) {
                    ("flash", RawValue::Int(i)) => {
                        let region = table.memory.last_mut().expect("open region");
                        region.name = "flash".to_string();
                        region.kind = "flash".to_string();
                        region.size = i.value;
                    }
                    ("name", RawValue::Str(s)) => table.memory.last_mut().expect("open region").name = s.clone(),
                    ("kind", RawValue::Str(s)) => table.memory.last_mut().expect("open region").kind = s.clone(),
                    ("base", RawValue::Int(i)) => table.memory.last_mut().expect("open region").base = i.value,
                    ("size", RawValue::Int(i)) => table.memory.last_mut().expect("open region").size = i.value,
                    ("device_size", RawValue::Int(i)) => {
                        table.memory.last_mut().expect("open region").device_size = i.value;
                    }
                    ("controller", RawValue::Str(s)) => {
                        table.memory.last_mut().expect("open region").controller = s.clone();
                    }
                    ("optional", RawValue::Int(i)) => {
                        table.memory.last_mut().expect("open region").optional = i.value != 0;
                    }
                    ("window", RawValue::Str(s)) => {
                        table.memory.last_mut().expect("open region").window = s.clone();
                    }
                    ("source", RawValue::Str(_)) => memory_source_cited = true,
                    (other, _) => {
                        return Err(err(
                            *line,
                            &format!("unexpected memory key '{other}' -- a region takes name/kind/base/size/device_size/controller/optional/window/source"),
                        ));
                    }
                },
                At::Debug => {
                    let record = table.debug.as_mut().expect("open debug record");
                    match (key.as_str(), value) {
                        ("signals", RawValue::Array(items)) => {
                            for item in items {
                                let RawValue::Str(s) = item else {
                                    return Err(err(*line, "a debug signal is a string"));
                                };
                                record.signals.push(s.clone());
                            }
                        }
                        ("exposure", RawValue::Str(s)) => record.exposure = s.clone(),
                        ("fitted", RawValue::Str(s)) => record.fitted = s.clone(),
                        ("pitch_mm", RawValue::Float(s)) => record.pitch_mm = s.clone(),
                        ("pitch_mm", RawValue::Int(i)) => record.pitch_mm = i.value.to_string(),
                        ("onboard", RawValue::Str(s)) => record.onboard = s.clone(),
                        ("recovery", RawValue::Str(s)) => record.recovery = s.clone(),
                        ("source", RawValue::Str(s)) => record.source = s.clone(),
                        (other, _) => {
                            return Err(err(
                                *line,
                                &format!(
                                    "unexpected debug key '{other}' -- a debug record takes signals/exposure/fitted/pitch_mm/onboard/recovery/source"
                                ),
                            ));
                        }
                    }
                }
                At::Bootloader => {
                    let record = table.bootloader.as_mut().expect("open bootloader record");
                    match (key.as_str(), value) {
                        ("name", RawValue::Str(s)) => record.name = s.clone(),
                        ("base", RawValue::Int(i)) => record.base = i.value,
                        ("size", RawValue::Int(i)) => record.size = i.value,
                        ("reserved_ram", RawValue::Array(items)) => {
                            let mut words = Vec::new();
                            for item in items {
                                let RawValue::Int(i) = item else {
                                    return Err(err(*line, "a reserved_ram entry is an address"));
                                };
                                words.push(i.value);
                            }
                            record.reserved_ram = Some(words);
                        }
                        ("reset_wait_ms", RawValue::Int(i)) => record.reset_wait_ms = Some(i.value),
                        ("interpreter", RawValue::Str(s)) => record.interpreter = s.clone(),
                        ("source", RawValue::Str(s)) => record.source = s.clone(),
                        (other, _) => {
                            return Err(err(
                                *line,
                                &format!(
                                    "unexpected bootloader key '{other}' -- a bootloader record takes name/base/size/reserved_ram/reset_wait_ms/interpreter/source"
                                ),
                            ));
                        }
                    }
                }
                At::Interpreter => {
                    let record = table.interpreter.as_mut().expect("open interpreter record");
                    match (key.as_str(), value) {
                        ("optimization", RawValue::Str(s)) => record.optimization = s.clone(),
                        ("program_store", RawValue::Int(i)) => record.program_store = Some(i.value),
                        (other, _) => {
                            return Err(err(
                                *line,
                                &format!(
                                    "unexpected csharp_interpreter key '{other}' -- a csharp_interpreter record takes optimization/program_store"
                                ),
                            ));
                        }
                    }
                }
                At::StoredSettings => {
                    let record = table.stored_settings.as_mut().expect("open stored_settings record");
                    match (key.as_str(), value) {
                        ("memory", RawValue::Str(s)) => record.memory = s.clone(),
                        ("offset", RawValue::Int(i)) => record.offset = i.value,
                        ("size", RawValue::Int(i)) => record.size = i.value,
                        ("erase_unit", RawValue::Int(i)) => record.erase_unit = i.value,
                        ("slots", RawValue::Int(i)) => record.slots = i.value,
                        ("source", RawValue::Str(s)) => record.source = s.clone(),
                        (other, _) => {
                            return Err(err(
                                *line,
                                &format!(
                                    "unexpected stored_settings key '{other}' -- a stored_settings record takes memory/offset/size/erase_unit/slots/source"
                                ),
                            ));
                        }
                    }
                }
                At::FlashRegion => {
                    let record = table.flash_region.as_mut().expect("open flash_region record");
                    match (key.as_str(), value) {
                        ("memory", RawValue::Str(s)) => record.memory = s.clone(),
                        ("offset", RawValue::Int(i)) => record.offset = i.value,
                        ("size", RawValue::Int(i)) => record.size = i.value,
                        ("erase_unit", RawValue::Int(i)) => record.erase_unit = i.value,
                        ("source", RawValue::Str(s)) => record.source = s.clone(),
                        (other, _) => {
                            return Err(err(
                                *line,
                                &format!(
                                    "unexpected flash_region key '{other}' -- a flash_region record takes memory/offset/size/erase_unit/source"
                                ),
                            ));
                        }
                    }
                }
                At::MemoryDevice(index) => match (key.as_str(), value) {
                    ("part", RawValue::Str(s)) => table.memory[index].part = s.clone(),
                    ("source" | "notes", RawValue::Str(_)) => {}
                    (fact, RawValue::Int(i)) => {
                        let region = &mut table.memory[index];
                        if region.device.iter().any(|(k, _)| k == fact) {
                            return Err(err(*line, &format!(
                                "region '{}' states device fact '{fact}' twice", region.name
                            )));
                        }
                        region.device.push((fact.to_string(), *i));
                    }
                    (fact, _) => {
                        return Err(err(*line, &format!(
                            "device fact '{fact}' must be an integer -- a shape the controller is told is a number, and a word for it is prose"
                        )));
                    }
                },
                At::MemoryRead(index) => {
                    let read = table.memory[index].reads.last_mut().expect("open read");
                    match (key.as_str(), value) {
                        ("name", RawValue::Str(s)) => read.name = s.clone(),
                        ("instruction", RawValue::Int(i)) => read.instruction = i.value,
                        ("instruction_lines", RawValue::Int(i)) => read.instruction_lines = i.value,
                        ("address_lines", RawValue::Int(i)) => read.address_lines = i.value,
                        ("data_lines", RawValue::Int(i)) => read.data_lines = i.value,
                        ("dummy", RawValue::Int(i)) => read.dummy = i.value,
                        ("dummy_datasheet", RawValue::Int(i)) => read.dummy_datasheet = i.value,
                        ("clock_hz", RawValue::Int(i)) => read.clock_hz = i.value,
                        ("source", RawValue::Str(_)) => {}
                        (other, _) => {
                            return Err(err(*line, &format!(
                                "unexpected read key '{other}' -- a read configuration takes name/instruction/instruction_lines/address_lines/data_lines/dummy/dummy_datasheet/clock_hz/source"
                            )));
                        }
                    }
                }
                At::Binding => {
                    binding_key(*line, table.bindings.last_mut().expect("open"), key, value)?;
                }
                At::Plan => {
                    let plan = table.plans.last_mut().expect("open");
                    let pll_chosen = |k: &str| {
                        k.starts_with("pll_")
                            && (k.ends_with("_fbdiv")
                                || k.ends_with("_postdiv1")
                                || k.ends_with("_postdiv2")
                                || matches!(k, "pll_m" | "pll_n" | "pll_p" | "pll_q"))
                    };
                    match (key.as_str(), value) {
                        ("name", RawValue::Str(s)) => plan.name = s.clone(),
                        ("default", RawValue::Int(i)) => plan.default = i.value != 0,
                        ("source", RawValue::Str(s)) => plan.source = s.clone(),
                        (rate, RawValue::Int(i)) if rate.ends_with("_hz") || pll_chosen(rate) => {
                            plan.rates.push((rate.to_string(), i.value));
                        }
                        (other, _) => {
                            return Err(err(
                                *line,
                                &format!("unexpected plan key '{other}' (plans state *_hz rates + pll_*_fbdiv/postdiv1/postdiv2 chosen values only; divisor-like keys refuse: generation derives divisors)"),
                            ));
                        }
                    }
                }
                At::Device => {
                    control_pin_key(*line, table.devices.last_mut().expect("open"), key, value)?;
                }
                At::Discriminator => {
                    let row = table.discriminators.last_mut().expect("open");
                    match (key.as_str(), value) {
                        ("name", RawValue::Str(s)) => row.name = s.clone(),
                        ("confirms", RawValue::Str(s)) => row.confirms = s.clone(),
                        ("reads", RawValue::Str(s)) => row.reads = s.clone(),
                        ("validation", RawValue::Str(s)) => row.validation = s.clone(),
                        ("expect", RawValue::Int(i)) => row.expect = i.value,
                        ("source", RawValue::Str(s)) => row.source = s.clone(),
                        (other, _) => {
                            return Err(err(*line, &format!(
                                "unexpected discriminator key '{other}' (a discriminator states name, confirms, reads, validation, expect and source)"
                            )));
                        }
                    }
                }
                At::Connector => {
                    let row = table.connectors.last_mut().expect("open");
                    match (key.as_str(), value) {
                        ("name", RawValue::Str(s)) => row.name = s.clone(),
                        ("standard", RawValue::Str(s)) => row.standard = s.clone(),
                        ("source", RawValue::Str(s)) => row.source = s.clone(),
                        (other, _) => {
                            return Err(err(*line, &format!(
                                "unexpected connector key '{other}' (a connector states name, standard and source; its lines are [[connectors.<name>.buses]] and [[connectors.<name>.pins]] rows)"
                            )));
                        }
                    }
                }
                At::ConnectorBus(index) => {
                    let row = table.connectors[index].buses.last_mut().expect("open bus");
                    match (key.as_str(), value) {
                        ("signal", RawValue::Str(s)) => row.signal = s.clone(),
                        ("role", RawValue::Str(s)) => row.role = s.clone(),
                        (other, _) => {
                            return Err(err(*line, &format!(
                                "unexpected connector bus key '{other}' -- a bus a socket brings out whole states signal and role"
                            )));
                        }
                    }
                }
                At::ConnectorPin(index) => {
                    let row = table.connectors[index].pins.last_mut().expect("open pin");
                    match (key.as_str(), value) {
                        ("signal", RawValue::Str(s)) => row.signal = s.clone(),
                        ("pin", RawValue::Str(s)) => row.pin = s.clone(),
                        (other, _) => {
                            return Err(err(*line, &format!(
                                "unexpected connector pin key '{other}' -- a single line a socket brings out states signal and pin"
                            )));
                        }
                    }
                }
            },
        }
    }
    let defaults = table.plans.iter().filter(|p| p.default).count();
    if !table.plans.is_empty() && defaults != 1 {
        return Err(format!("board {}: exactly one default plan required, found {defaults}", table.board));
    }
    if table.plans.is_empty() && !table.bindings.is_empty() {
        return Err(format!(
            "board {}: bindings need a default clock plan (a board that binds no peripheral may state neither)",
            table.board
        ));
    }
    if !table.memory.is_empty() && !memory_source_cited {
        return Err(format!("board {}: a memory region must be SOURCE-CITED", table.board));
    }
    if let Some(record) = &table.debug {
        if record.source.is_empty() {
            return Err(format!(
                "board {}: a [debug] record must be SOURCE-CITED -- whether a person can reach this board's debug signals is a claim about one product's copper, and an uncited one cannot be checked against anything",
                table.board
            ));
        }
        if !DEBUG_EXPOSURES.contains(&record.exposure.as_str()) {
            return Err(format!(
                "board {}: debug exposure '{}' is not one of {}",
                table.board,
                record.exposure,
                DEBUG_EXPOSURES.join("/")
            ));
        }
        if !DEBUG_ONBOARD.contains(&record.onboard.as_str()) {
            return Err(format!(
                "board {}: debug onboard '{}' is not one of {} -- record the PROTOCOL a host would speak, not whether a debugger is present",
                table.board,
                record.onboard,
                DEBUG_ONBOARD.join("/")
            ));
        }
        if !DEBUG_RECOVERIES.contains(&record.recovery.as_str()) {
            return Err(format!(
                "board {}: debug recovery '{}' is not one of {}",
                table.board,
                record.recovery,
                DEBUG_RECOVERIES.join("/")
            ));
        }
        for signal in &record.signals {
            if !DEBUG_SIGNALS.contains(&signal.as_str()) {
                return Err(format!(
                    "board {}: debug signal '{}' is not one of {}",
                    table.board,
                    signal,
                    DEBUG_SIGNALS.join("/")
                ));
            }
            if record.signals.iter().filter(|other| *other == signal).count() > 1 {
                return Err(format!(
                    "board {}: debug signal '{}' is stated twice",
                    table.board, signal
                ));
            }
        }
        if record.exposure == "none" && !record.signals.is_empty() {
            return Err(format!(
                "board {}: exposure is 'none' and {} signal(s) are listed -- a signal that reaches nothing is not exposed, so state no signals",
                table.board,
                record.signals.len()
            ));
        }
        if !["none", "unknown"].contains(&record.exposure.as_str()) && record.signals.is_empty() {
            return Err(format!(
                "board {}: exposure is '{}' and no signal is listed -- the exposure is where something arrives, so name what arrives there",
                table.board, record.exposure
            ));
        }
        if !DEBUG_FITTED.contains(&record.fitted.as_str()) {
            return Err(format!(
                "board {}: debug fitted '{}' is not one of {}",
                table.board,
                record.fitted,
                DEBUG_FITTED.join("/")
            ));
        }
        match record.exposure.as_str() {
            "header" => {}
            "unknown" if record.fitted != "unknown" => {
                return Err(format!(
                    "board {}: fitted is '{}' and the exposure is unknown -- whether a connector sits on a position nobody has located is not a question this record can answer",
                    table.board, record.fitted
                ));
            }
            "unknown" => {}
            _ if record.fitted != "no" => {
                return Err(format!(
                    "board {}: fitted is '{}' with exposure '{}' -- only a header is a position a connector can occupy, so below that rung the answer is 'no'",
                    table.board, record.fitted, record.exposure
                ));
            }
            _ => {}
        }
        if !record.pitch_mm.is_empty() && record.exposure == "none" {
            return Err(format!(
                "board {}: a pitch is stated and the board exposes nothing -- a pitch describes copper a person could solder to",
                table.board
            ));
        }
    }
    if let Some(record) = &table.bootloader {
        if record.source.is_empty() {
            return Err(format!(
                "board {}: a [bootloader] record must be SOURCE-CITED -- where the bootloader sits and what it keeps are read from its own source, and an uncited claim cannot be checked against it",
                table.board
            ));
        }
        if record.name.is_empty() {
            return Err(format!("board {}: a [bootloader] record states no name", table.board));
        }
        if record.base < 0 {
            return Err(format!("board {}: a [bootloader] record states no base", table.board));
        }
        if record.size <= 0 {
            return Err(format!(
                "board {}: a [bootloader] record states no size -- an image kept behind the bootloader starts at base + size",
                table.board
            ));
        }
        if !record.interpreter.is_empty() && !BOOTLOADER_LAYOUTS.contains(&record.interpreter.as_str()) {
            return Err(format!(
                "board {}: bootloader interpreter layout '{}' is not one of {}",
                table.board,
                record.interpreter,
                BOOTLOADER_LAYOUTS.join("/")
            ));
        }
        for word in record.reserved_ram.iter().flatten() {
            if word % 4 != 0 {
                return Err(format!(
                    "board {}: bootloader reserved_ram word 0x{word:X} is not word-aligned",
                    table.board
                ));
            }
        }
        if record.reset_wait_ms.is_some_and(|wait| wait < 0) {
            return Err(format!("board {}: a bootloader cannot wait a negative time", table.board));
        }
    }
    if let Some(record) = &table.interpreter {
        if record.optimization.is_empty() {
            return Err(format!(
                "board {}: a [csharp_interpreter] record states no optimization -- one of {}",
                table.board,
                INTERPRETER_BUILDS.join("/")
            ));
        }
        if !INTERPRETER_BUILDS.contains(&record.optimization.as_str()) {
            return Err(format!(
                "board {}: csharp_interpreter optimization '{}' is not one of {}",
                table.board,
                record.optimization,
                INTERPRETER_BUILDS.join("/")
            ));
        }
        if let Some(store) = record.program_store {
            if store <= 0 {
                return Err(format!(
                    "board {}: [csharp_interpreter] states a program store of {store} bytes, which holds no program",
                    table.board
                ));
            }
            let flash = table.xip_flash();
            if flash > 0 && store >= flash {
                return Err(format!(
                    "board {}: [csharp_interpreter] states a program store of {store} bytes, and its flash holds {flash} \
                     with the firmware in it",
                    table.board
                ));
            }
        }
    }
    if let Some(record) = &table.stored_settings {
        check_stored_settings(&table, record)?;
    }
    if let Some(record) = &table.flash_region {
        check_flash_region(&table, record)?;
    }
    for (at, region) in table.memory.iter().enumerate() {
        if region.name.is_empty() {
            return Err(format!("board {}: memory region {at} states no name", table.board));
        }
        if !["flash", "ram"].contains(&region.kind.as_str()) {
            return Err(format!(
                "board {}: memory region '{}' is kind '{}' -- a region holds code or it holds data, so the kinds are flash and ram",
                table.board, region.name, region.kind
            ));
        }
        if region.size <= 0 {
            return Err(format!("board {}: memory region '{}' states no size", table.board, region.name));
        }
        if region.device_size >= 0 && region.device_size < region.size {
            return Err(format!(
                "board {}: memory region '{}' reaches 0x{:X} bytes of a 0x{:X}-byte device -- the accessible size cannot exceed the part",
                table.board, region.name, region.size, region.device_size
            ));
        }
        if table.memory.iter().filter(|other| other.name == region.name).count() > 1 {
            return Err(format!(
                "board {}: two memory regions are named '{}'",
                table.board, region.name
            ));
        }
        if region.part.chars().any(|c| c.is_whitespace() || c == ',') {
            return Err(format!(
                "board {}: memory region '{}' names its part as '{}' -- a part is the name the schematic prints, and a description of it belongs in the record's source",
                table.board, region.name, region.part
            ));
        }
    }
    for (at, row) in table.discriminators.iter().enumerate() {
        if row.name.is_empty() {
            return Err(format!("board {}: discriminator {at} states no name", table.board));
        }
        if table.discriminators.iter().filter(|other| other.name == row.name).count() > 1 {
            return Err(format!(
                "board {}: two discriminators are named '{}' -- a reading names the one it came from",
                table.board, row.name
            ));
        }
        let confirms_ok = row.confirms == "part"
            || row
                .confirms
                .strip_prefix("memory:")
                .is_some_and(|region| table.memory.iter().any(|m| m.name == region));
        if !confirms_ok {
            return Err(format!(
                "board {}: discriminator '{}' confirms '{}', which is neither 'part' nor 'memory:<region>' naming a region this board declares",
                table.board, row.name, row.confirms
            ));
        }
        if row.reads.is_empty() {
            return Err(format!(
                "board {}: discriminator '{}' states no 'reads' -- a rung may not be claimed without saying what read earns it",
                table.board, row.name
            ));
        }
        if row.validation == "none" || !SOURCING_VALIDATION.contains(&row.validation.as_str()) {
            return Err(format!(
                "board {}: discriminator '{}' states validation '{}' -- a discriminator is 'identified' or 'exercised'",
                table.board, row.name, row.validation
            ));
        }
        if row.expect < 0 {
            return Err(format!(
                "board {}: discriminator '{}' states no 'expect' -- a read with no expected answer confirms nothing",
                table.board, row.name
            ));
        }
        if row.source.is_empty() {
            return Err(format!(
                "board {}: discriminator '{}' is not SOURCE-CITED",
                table.board, row.name
            ));
        }
        if row.validation == "identified" {
            if let Some(region) = row
                .confirms
                .strip_prefix("memory:")
                .and_then(|name| table.memory.iter().find(|m| m.name == name))
            {
                if let Some(identity) = region.fact("identity") {
                    if identity != row.expect {
                        return Err(format!(
                            "board {}: discriminator '{}' expects 0x{:X}, but region '{}' records the identity its fitted device answered as 0x{identity:X} -- one number, two statements, and they disagree",
                            table.board, row.name, row.expect, region.name
                        ));
                    }
                }
            }
        }
    }
    for (at, row) in table.connectors.iter().enumerate() {
        if row.name.is_empty() {
            return Err(format!("board {}: connector {at} states no name", table.board));
        }
        if table.connectors.iter().filter(|other| other.name == row.name).count() > 1 {
            return Err(format!(
                "board {}: two connectors are named '{}' -- a board with two sockets of one standard numbers them, because their side-band lines differ",
                table.board, row.name
            ));
        }
        if !CONNECTOR_STANDARDS.contains(&row.standard.as_str()) {
            return Err(format!(
                "board {}: connector '{}' follows standard '{}', which is not one of {} -- a socket names a standard some document defines",
                table.board,
                row.name,
                row.standard,
                CONNECTOR_STANDARDS.join("/")
            ));
        }
        if row.source.is_empty() {
            return Err(format!(
                "board {}: connector '{}' is not SOURCE-CITED",
                table.board, row.name
            ));
        }
        if row.buses.is_empty() && row.pins.is_empty() {
            return Err(format!(
                "board {}: connector '{}' brings out neither a bus nor a pin -- a socket nothing reaches through is a name, not a fact",
                table.board, row.name
            ));
        }
        for bus in &row.buses {
            if !CONNECTOR_BUS_SIGNALS.contains(&bus.signal.as_str()) {
                return Err(format!(
                    "board {}: connector '{}' brings out signal '{}', which is not one of {} -- a bus brought out whole is named for its kind",
                    table.board,
                    row.name,
                    bus.signal,
                    CONNECTOR_BUS_SIGNALS.join("/")
                ));
            }
            if bus.role.is_empty() {
                return Err(format!(
                    "board {}: connector '{}' brings out '{}' but names no role -- a bus is named once, by the binding that serves it",
                    table.board, row.name, bus.signal
                ));
            }
            if row.buses.iter().filter(|other| other.signal == bus.signal).count() > 1 {
                return Err(format!(
                    "board {}: connector '{}' brings out '{}' twice -- one socket carries one bus of a kind",
                    table.board, row.name, bus.signal
                ));
            }
        }
        for pin in &row.pins {
            if pin.signal.is_empty() || pin.pin.is_empty() {
                return Err(format!(
                    "board {}: connector '{}' has a line stating {} -- a single line states both its socket position and the pin behind it",
                    table.board,
                    row.name,
                    if pin.signal.is_empty() { "no signal" } else { "no pin" }
                ));
            }
            if row.pins.iter().filter(|other| other.signal == pin.signal).count() > 1 {
                return Err(format!(
                    "board {}: connector '{}' names position '{}' twice -- a socket position is one hole",
                    table.board, row.name, pin.signal
                ));
            }
            if row.pins.iter().filter(|other| other.pin == pin.pin).count() > 1 {
                return Err(format!(
                    "board {}: connector '{}' brings {} out at two positions -- one pin reaches one hole",
                    table.board, row.name, pin.pin
                ));
            }
        }
    }
    if let Some(default) = table.carriers.iter().find(|c| c.default) {
        table.carrier = default.clone();
    } else if let Some(only) = table.carriers.first() {
        table.carrier = only.clone();
    }
    Ok(table)
}


/// A family's loaded chip strata plus the modules that extend it.
#[derive(Clone, Debug, Default)]
pub struct FamilySet {
    /// The family id.
    pub family: String,
    /// The block tables, sorted by (block, mode).
    pub blocks: Vec<BlockTable>,
    /// The instance map.
    pub instances: InstancesTable,
    /// The pin map.
    pub pins: PinsTable,
    /// The parts table.
    pub parts: PartsTable,
    /// The modules whose host family this is, sorted by module id.
    pub modules: Vec<ModuleTable>,
}

impl FamilySet {
    /// The block table for (block, mode), when loaded.
    #[must_use]
    pub fn block(&self, block: &str, mode: &str) -> Option<&BlockTable> {
        self.blocks.iter().find(|b| b.block == block && b.mode == mode)
    }

    /// The (pin, function) cell's row, when the cell holds one.
    ///
    /// A cell may hold a row per block where its column serves several -- the samd21's analog
    /// column carries the ADC's inputs beside the comparators', the touch controller's lines and the
    /// references, each row naming its own instance. Such a cell is refused here rather than
    /// answered by whichever row comes first, because the column alone does not say which block a
    /// pad reaches and a first match would decide it by table order. A caller that knows the block
    /// asks [`Self::pin_row_for`].
    pub fn pin_row(&self, pin: &str, function: &str) -> Result<Option<&PinRow>, String> {
        let rows: Vec<&PinRow> =
            self.pins.rows.iter().filter(|r| r.pin == pin && r.function == function).collect();
        match rows.as_slice() {
            [] => Ok(None),
            [row] => Ok(Some(*row)),
            many => Err(format!(
                "pins: {pin} function {function} holds a row for each of {} -- the column alone does not say which block the pad reaches, so its lookup must name the instance",
                many.iter().map(|row| row.instance.as_str()).collect::<Vec<_>>().join(", ")
            )),
        }
    }

    /// The row of the (pin, function) cell that routes to `instance`, when the cell has one.
    #[must_use]
    pub fn pin_row_for(&self, pin: &str, function: &str, instance: &str) -> Option<&PinRow> {
        self.pins.rows.iter().find(|r| r.pin == pin && r.function == function && r.instance == instance)
    }

    /// The module named `module`, when loaded.
    #[must_use]
    pub fn module(&self, module: &str) -> Option<&ModuleTable> {
        self.modules.iter().find(|m| m.module == module)
    }
}

fn read(path: &std::path::Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Loads `csp/<family>/` (blocks, instances, pins, parts) plus every `csp/*/module.toml`
/// whose host family matches, from the repo root.
pub fn load_family(repo_root: &std::path::Path, family: &str) -> Result<FamilySet, String> {
    let csp = repo_root.join("csp").join(family);
    let mut set = FamilySet { family: family.to_string(), ..Default::default() };

    let blocks_dir = csp.join("blocks");
    let mut block_paths: Vec<_> = match std::fs::read_dir(&blocks_dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|p| p.extension().is_some_and(|x| x == "toml"))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("{}: {e}", blocks_dir.display())),
    };
    block_paths.sort();
    for path in block_paths {
        match parse(&read(&path)?)? {
            Strata::Block(block) if block.family == family => set.blocks.push(block),
            Strata::Block(block) => {
                return Err(format!("{}: block belongs to family '{}'", path.display(), block.family));
            }
            _ => return Err(format!("{}: expected kind = \"block\"", path.display())),
        }
    }

    match parse(&read(&csp.join("instances.toml"))?)? {
        Strata::Instances(t) => set.instances = t,
        _ => return Err("instances.toml: expected kind = \"instances\"".to_string()),
    }
    match parse(&read(&csp.join("pins.toml"))?)? {
        Strata::Pins(t) => set.pins = t,
        _ => return Err("pins.toml: expected kind = \"pins\"".to_string()),
    }
    match parse(&read(&csp.join("parts.toml"))?)? {
        Strata::Parts(t) => set.parts = t,
        _ => return Err("parts.toml: expected kind = \"parts\"".to_string()),
    }

    let csp_root = repo_root.join("csp");
    let mut module_dirs: Vec<_> = std::fs::read_dir(&csp_root)
        .map_err(|e| format!("{}: {e}", csp_root.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("module.toml"))
        .filter(|p| p.is_file())
        .collect();
    module_dirs.sort();
    for path in module_dirs {
        if let Strata::Module(module) = parse(&read(&path)?)? {
            if module.family == family {
                set.modules.push(module);
            }
        } else {
            return Err(format!("{}: expected kind = \"module\"", path.display()));
        }
    }

    validate_family(&set)?;
    Ok(set)
}

fn validate_family(set: &FamilySet) -> Result<(), String> {
    for row in &set.pins.rows {
        if !row.is_unrouted() && set.instances.row(&row.instance).is_none() {
            return Err(format!("pins: '{}' names unknown instance '{}'", row.pin, row.instance));
        }
        if !set.parts.rows.is_empty() && !set.parts.rows.iter().any(|p| p.has_pin(&row.pin)) {
            return Err(format!(
                "pins: '{}' is in no part's present-list (if the pin exists on silicon, grow the parts row from the datasheet)",
                row.pin
            ));
        }
    }
    for module in &set.modules {
        if !set.parts.rows.iter().any(|p| p.part == module.part) {
            return Err(format!(
                "module {}: host part '{}' is not in parts.toml",
                module.module, module.part
            ));
        }
        validate_bindings(set, &module.bindings, &module.part, &module.module)?;
    }
    refuse_two_ceilings_on_one_clock_channel(&set.instances)
}

/// Refuses two instance rows that share a generic clock channel but state different ceilings for it.
///
/// The ceiling is the channel's, not the instance's. Where a family routes one channel to two
/// instances -- the SAM D21's timers, in pairs -- the datasheet limits the channel, so both rows state
/// the one fact, and an edit to one row alone would leave the pair disagreeing about one clock. A row
/// that states no ceiling, beside one that does, disagrees with it too.
fn refuse_two_ceilings_on_one_clock_channel(instances: &InstancesTable) -> Result<(), String> {
    if !instances.record.iter().any(|field| field == "gclk_max_hz") {
        return Ok(());
    }
    let mut seen: Vec<(i64, &str, i64)> = Vec::new();
    for row in &instances.rows {
        let Some(channel) = instances.value(&row.name, "gclk_core_id").filter(|id| *id >= 0) else {
            continue;
        };
        let ceiling = instances.value(&row.name, "gclk_max_hz").unwrap_or(-1);
        if let Some(&(_, other, other_ceiling)) = seen.iter().find(|(id, _, _)| *id == channel) {
            if other_ceiling != ceiling {
                return Err(format!(
                    "instances: {other} and {} share generic clock channel 0x{channel:X} but state its ceiling as {other_ceiling} and {ceiling} -- the ceiling is the channel's, so both rows state the one value (-1 is none)",
                    row.name
                ));
            }
        } else {
            seen.push((channel, &row.name, ceiling));
        }
    }
    Ok(())
}

fn validate_bindings(
    set: &FamilySet,
    bindings: &[Binding],
    part: &str,
    owner: &str,
) -> Result<(), String> {
    let part_row = set.parts.rows.iter().find(|p| p.part == part);
    for binding in bindings {
        let Some(instance) = set.instances.row(&binding.instance) else {
            return Err(format!(
                "{owner}: binding '{}' names unknown instance '{}'",
                binding.role, binding.instance
            ));
        };
        let _ = instance;
        if binding.reference_uv >= 0 && binding.kind != "adc" {
            return Err(format!(
                "{owner}: binding '{}' states reference_uv but is kind '{}' -- the reference rail is an adc-binding fact",
                binding.role, binding.kind
            ));
        }
        if binding.slice >= 0 && binding.kind != "pwm" {
            return Err(format!(
                "{owner}: binding '{}' states slice but is kind '{}' -- a slice is a pwm-binding fact",
                binding.role, binding.kind
            ));
        }
        for (signal, pin) in &binding.pins {
            if let Some(row) = part_row {
                if !row.has_pin(&pin.pin) {
                    return Err(format!(
                        "{owner}: binding '{}' pin {} ({signal}) is not in part {}'s pin list (if the pin exists on silicon, grow the parts row from the datasheet)",
                        binding.role, pin.pin, part
                    ));
                }
                if let Some(holder) = row.reserved_by(&pin.pin) {
                    return Err(format!(
                        "{owner}: binding '{}' claims pin {} ({signal}), which part {} RESERVES for {} -- a binding cannot route a pin the part does not let a program own",
                        binding.role, pin.pin, part, holder
                    ));
                }
            }
            if pin.soft {
                continue;
            }
            let cell = match set.pin_row_for(&pin.pin, &binding.function, &binding.instance) {
                Some(cell) => cell,
                None => {
                    let Some(cell) = set.pin_row(&pin.pin, &binding.function)? else {
                        return Err(format!(
                            "{owner}: binding '{}' claims {} function {} but pins.toml has no such row (grow the pin map from the datasheet, never from the binding)",
                            binding.role, pin.pin, binding.function
                        ));
                    };
                    cell
                }
            };
            if cell.is_unrouted() {
                return Err(format!(
                    "{owner}: binding '{}' claims {} function {} reaches {}, but pins.toml states that NO controller reaches that cell ({})",
                    binding.role, pin.pin, binding.function, binding.instance, cell.source
                ));
            }
            if cell.instance != binding.instance {
                return Err(format!(
                    "{owner}: binding '{}' claims {}/{} routes to {}, but pins.toml says {}",
                    binding.role, pin.pin, binding.function, binding.instance, cell.instance
                ));
            }
            if pin.pad >= 0 && cell.signal != format!("pad{}", pin.pad) {
                return Err(format!(
                    "{owner}: binding '{}' claims {} is pad{}, but pins.toml says {}",
                    binding.role, pin.pin, pin.pad, cell.signal
                ));
            }
        }
    }
    Ok(())
}

/// State-and-verify for an STM32 main-PLL operating point: the plan states the divisors AND the
/// rates they produce, and this refuses unless the vendor's own arithmetic and ranges both hold.
///
/// A plan that states no `pll_n` is not this shape (a bare-oscillator plan states a rate and no
/// tree) and passes untouched. Every bound below is the manual's, quoted in the message that
/// enforces it, so a refusal names the caution it is applying rather than a bare number.
fn verify_plan_stm32_pll(board: &str, plan: &Plan) -> Result<(), String> {
    let Some(n) = plan.rate("pll_n") else { return Ok(()) };
    let name = &plan.name;
    let need = |key: &str| -> Result<i64, String> {
        plan.rate(key).ok_or_else(|| {
            format!("{board}: plan '{name}' states pll_n but no {key} -- an operating point states its whole tree or none of it")
        })
    };
    let input = match (plan.rate("hsi_hz"), plan.rate("hse_hz")) {
        (Some(_), Some(_)) => {
            return Err(format!(
                "{board}: plan '{name}' states BOTH hsi_hz and hse_hz -- the PLL runs from one source and the row must say which"
            ))
        }
        (Some(hz), None) | (None, Some(hz)) => hz,
        (None, None) => {
            return Err(format!(
                "{board}: plan '{name}' states pll_n but neither hsi_hz nor hse_hz -- the PLL input has no rate"
            ))
        }
    };
    let m = need("pll_m")?;
    let p = need("pll_p")?;

    if !(2..=63).contains(&m) {
        return Err(format!(
            "{board}: plan '{name}' states pll_m {m}, outside the 2 to 63 the divider encodes"
        ));
    }
    if input % m != 0 {
        return Err(format!(
            "{board}: plan '{name}': PLL input {input} is not divisible by pll_m {m}, so the VCO input rate this row implies is not the rate it would run at"
        ));
    }
    let vco_in = input / m;
    if !(1_000_000..=2_000_000).contains(&vco_in) {
        return Err(format!(
            "{board}: plan '{name}': pll_m {m} puts the VCO input at {vco_in} Hz, outside the 1 to 2 MHz the manual requires (2 MHz is the recommended value, to limit jitter)"
        ));
    }
    if !(50..=432).contains(&n) {
        return Err(format!(
            "{board}: plan '{name}' states pll_n {n}, outside the 50 to 432 the multiplier encodes"
        ));
    }
    let vco = vco_in * n;
    if !(100_000_000..=432_000_000).contains(&vco) {
        return Err(format!(
            "{board}: plan '{name}': VCO input {vco_in} * pll_n {n} = {vco} Hz, outside the 100 to 432 MHz the manual requires"
        ));
    }
    if !matches!(p, 2 | 4 | 6 | 8) {
        return Err(format!(
            "{board}: plan '{name}' states pll_p {p}; the field encodes only 2, 4, 6 and 8"
        ));
    }
    let derived_sysclk = vco / p;
    let stated_sysclk = need("sysclk_hz")?;
    if derived_sysclk != stated_sysclk {
        return Err(format!(
            "{board}: plan '{name}' states sysclk_hz {stated_sysclk} but VCO {vco} / pll_p {p} = {derived_sysclk} (state-and-verify)"
        ));
    }
    if stated_sysclk > 216_000_000 {
        return Err(format!(
            "{board}: plan '{name}' reaches {stated_sysclk} Hz, above the 216 MHz ceiling the manual sets for this domain"
        ));
    }

    if let Some(q) = plan.rate("pll_q") {
        if !(2..=15).contains(&q) {
            return Err(format!(
                "{board}: plan '{name}' states pll_q {q}, outside the 2 to 15 the divider encodes"
            ));
        }
        if vco % q != 0 {
            return Err(format!(
                "{board}: plan '{name}': VCO {vco} is not divisible by pll_q {q}, so the 48 MHz domain would not be exact"
            ));
        }
        let derived_48 = vco / q;
        if let Some(stated_48) = plan.rate("pll48_hz") {
            if derived_48 != stated_48 {
                return Err(format!(
                    "{board}: plan '{name}' states pll48_hz {stated_48} but VCO {vco} / pll_q {q} = {derived_48} (state-and-verify)"
                ));
            }
        }
        if derived_48 > 48_000_000 {
            return Err(format!(
                "{board}: plan '{name}' clocks the 48 MHz domain at {derived_48} Hz; the manual requires the SD/MMC and random number generator clocks to be at or below 48 MHz"
            ));
        }
    } else if plan.rate("pll48_hz").is_some() {
        return Err(format!(
            "{board}: plan '{name}' states pll48_hz but no pll_q -- the rate is stated with nothing deriving it"
        ));
    }

    for (key, max, bus) in
        [("pclk_hz", 108_000_000_i64, "APB2"), ("pclk1_hz", 54_000_000_i64, "APB1")]
    {
        let Some(pclk) = plan.rate(key) else { continue };
        if pclk <= 0 || stated_sysclk % pclk != 0 {
            return Err(format!(
                "{board}: plan '{name}' states {key} {pclk}, which does not divide sysclk {stated_sysclk} -- {bus} is reached by a prescaler, not by an independent rate"
            ));
        }
        let div = stated_sysclk / pclk;
        if !matches!(div, 1 | 2 | 4 | 8 | 16) {
            return Err(format!(
                "{board}: plan '{name}' states {key} {pclk}, which is sysclk / {div}; the {bus} prescaler encodes only 1, 2, 4, 8 and 16"
            ));
        }
        if pclk > max {
            return Err(format!(
                "{board}: plan '{name}' clocks {bus} at {pclk} Hz, above its {max} Hz maximum"
            ));
        }
    }
    Ok(())
}


/// A fully resolved board: the parsed board plus its inherited module bindings and host part.
#[derive(Clone, Debug)]
pub struct ResolvedBoard {
    /// The parsed board table.
    pub board: BoardTable,
    /// The effective part id (the board's own, or the module's host part).
    pub part: String,
    /// The effective bindings: the module's (if any) then the board's own.
    pub bindings: Vec<Binding>,
    /// The module's control pins (empty for a bare-chip board).
    pub module_pins: Vec<ControlPin>,
}

/// Resolves a board against its family set: inherits module bindings, then validates
/// every effective binding.
pub fn resolve_board(set: &FamilySet, board: BoardTable) -> Result<ResolvedBoard, String> {
    let (part, mut bindings, module_pins) = if board.module.is_empty() {
        (board.part.clone(), Vec::new(), Vec::new())
    } else {
        let Some(module) = set.module(&board.module) else {
            return Err(format!("board {}: unknown module '{}'", board.board, board.module));
        };
        (module.part.clone(), module.bindings.clone(), module.module_pins.clone())
    };
    bindings.extend(board.bindings.clone());
    let Some(part_row) = set.parts.rows.iter().find(|p| p.part == part) else {
        return Err(format!("board {}: part '{}' is not in parts.toml", board.board, part));
    };
    if part_row.flash != 0 {
        if let Some(region) =
            board.memory.iter().find(|r| r.kind == "flash" && r.controller.is_empty())
        {
            return Err(format!(
                "board {}: memory region '{}' is the part's program flash, but part '{}' already states one (0x{:X}) -- a second home for a chip fact refuses. An EXTERNAL region names the controller that brings it up.",
                board.board, region.name, part, part_row.flash
            ));
        }
    }
    let store = board.interpreter.as_ref().and_then(|record| record.program_store);
    if let Some(store) = store.filter(|&store| board.xip_flash() == 0 && store >= part_row.flash) {
        if part_row.flash <= 0 {
            return Err(format!(
                "board {}: [csharp_interpreter] states a program store of {store} bytes, and neither the board nor its part \
                 states a flash to keep it in",
                board.board
            ));
        }
        return Err(format!(
            "board {}: [csharp_interpreter] states a program store of {store} bytes, and its flash holds {} with the firmware \
             in it",
            board.board, part_row.flash
        ));
    }
    for region in &board.memory {
        if !region.controller.is_empty() && set.instances.row(&region.controller).is_none() {
            return Err(format!(
                "board {}: memory region '{}' is brought up by '{}', which csp/{}/instances.toml does not place",
                board.board, region.name, region.controller, set.family
            ));
        }
    }
    if set.family == "esp32c6" {
        let bound = bindings.iter().flat_map(|binding| binding.pins.iter().map(|(_, pin)| pin.pin.as_str()));
        let lines = board.devices.iter().chain(module_pins.iter()).flat_map(|line| [line.pin.as_str(), line.twin.as_str()]);
        let brought_out = board.connectors.iter().flat_map(|connector| connector.pins.iter().map(|line| line.pin.as_str()));
        for pin in bound.chain(lines).chain(brought_out).filter(|pin| !pin.is_empty()) {
            esp32c6_line(&format!("board {}", board.board), pin)?;
        }
    }
    validate_bindings(set, &bindings, &part, &board.board)?;
    for line in board.devices.iter().chain(module_pins.iter()) {
        if line.reserved && line.pin.is_empty() {
            return Err(format!(
                "board {}: device '{}' is reserved but wired to no pin -- only a pin-wired line can be kept from a program's GPIO controller",
                board.board, line.name
            ));
        }
        if line.input_only {
            if line.pin.is_empty() || line.reserved {
                return Err(format!(
                    "board {}: device '{}' is input-only, which only a pin-wired line a program may open can be",
                    board.board, line.name
                ));
            }
            if !set.family.starts_with("stm32") {
                return Err(format!(
                    "board {}: device '{}' is input-only, and the {} family's GPIO row states no input-only pads",
                    board.board, line.name, set.family
                ));
            }
        }
        if !line.pin.is_empty() && line.active.is_empty() {
            return Err(format!(
                "board {}: device '{}' is wired to {} and states no `active` level -- write one of {} \
                 (`none` for a line with no asserted level, such as a clock or a bidirectional data \
                 pin; `unknown` where nobody has established it yet)",
                board.board,
                line.name,
                line.pin,
                ACTIVE_LEVELS.join(", ")
            ));
        }
        if !line.pin.is_empty() && !part_row.has_pin(&line.pin) {
            return Err(format!(
                "board {}: device '{}' is wired to {}, which is not in part {}'s pin list (if the pin exists on silicon, grow the parts row from the datasheet)",
                board.board, line.name, line.pin, part
            ));
        }
        if let Some(owner) = part_row.reserved_by(&line.pin) {
            return Err(format!(
                "board {}: device '{}' is wired to {}, which part {} RESERVES for {} -- the pin exists but a program does not own it, so the write lands on a cell the board cannot drive and the device stays silent",
                board.board, line.name, line.pin, part, owner
            ));
        }
        if !line.twin.is_empty() {
            if line.pin.is_empty() {
                return Err(format!(
                    "board {}: device '{}' names a twin, {}, but no pin -- a twin is a second pad of a pin-wired line",
                    board.board, line.name, line.twin
                ));
            }
            let keeps = line.reserved && BUS_TABLE_FAMILIES.contains(&set.family.as_str());
            if set.family != "rp2350" && !keeps {
                return Err(format!(
                    "board {}: device '{}' names a twin, {}, and the {} family's GPIO driver knows no pairs of pads: a program could drive the two against each other",
                    board.board, line.name, line.twin, set.family
                ));
            }
            if !part_row.has_pin(&line.twin) {
                return Err(format!(
                    "board {}: device '{}' names twin {}, which is not in part {}'s pin list",
                    board.board, line.name, line.twin, part
                ));
            }
            if let Some(owner) = part_row.reserved_by(&line.twin) {
                return Err(format!(
                    "board {}: device '{}' names twin {}, which part {} RESERVES for {}",
                    board.board, line.name, line.twin, part, owner
                ));
            }
        }
    }
    let mut pin_claims: Vec<(&str, String)> = Vec::new();
    for binding in &bindings {
        for (_, pin) in &binding.pins {
            pin_claims.push((pin.pin.as_str(), format!("binding '{}'", binding.role)));
        }
    }
    for line in module_pins.iter().chain(board.devices.iter()) {
        if !line.pin.is_empty() {
            pin_claims.push((line.pin.as_str(), format!("device line '{}'", line.name)));
        }
        if !line.twin.is_empty() {
            pin_claims.push((line.twin.as_str(), format!("device line '{}' (its twin)", line.name)));
        }
    }
    for (index, (pin, claimant)) in pin_claims.iter().enumerate() {
        if let Some((_, first)) = pin_claims[..index].iter().find(|(p, _)| p == pin) {
            return Err(format!(
                "board {}: pin {pin} is claimed by both {first} and {claimant} -- one pin, one claimant",
                board.board
            ));
        }
    }
    if !board.carriers.is_empty() {
        for carrier in &board.carriers {
            if !carrier.plan.is_empty() && !board.plans.iter().any(|p| p.name == carrier.plan) {
                return Err(format!(
                    "board {}: carrier '{}' names plan '{}' but no [[plans]] row declares it",
                    board.board, carrier.kind, carrier.plan
                ));
            }
        }
        let defaults = board.carriers.iter().filter(|c| c.default).count();
        if defaults != 1 {
            return Err(format!(
                "board {}: expected exactly one default carrier, found {defaults} -- a board that declares carriers names the one a bare deploy reaches for",
                board.board
            ));
        }
    }
    for plan in &board.plans {
        verify_plan_stm32_pll(&board.board, plan)?;
    }
    for carrier in &board.carriers {
        if !carrier.role.is_empty() && !bindings.iter().any(|b| b.role == carrier.role) {
            return Err(format!(
                "board {}: carrier names role '{}' but no binding declares it",
                board.board, carrier.role
            ));
        }
    }
    for device in &board.devices {
        let pin_wired = !device.pin.is_empty();
        let bus_wired = !device.role.is_empty() || device.address >= 0;
        if pin_wired == bus_wired {
            return Err(format!(
                "board {}: device '{}' must be EITHER pin-wired (pin =) or bus-wired (role = + address =)",
                board.board, device.name
            ));
        }
        if bus_wired {
            if device.role.is_empty() || device.address < 0 {
                return Err(format!(
                    "board {}: bus device '{}' needs both role and address",
                    board.board, device.name
                ));
            }
            if !bindings.iter().any(|b| b.role == device.role) {
                return Err(format!(
                    "board {}: device '{}' rides role '{}' but no binding declares it",
                    board.board, device.name, device.role
                ));
            }
        }
    }
    for connector in &board.connectors {
        let mut brought_out: Vec<(String, String)> = Vec::new();
        for bus in &connector.buses {
            let Some(binding) = bindings.iter().find(|b| b.role == bus.role) else {
                return Err(format!(
                    "board {}: connector '{}' brings out role '{}' but no binding declares it",
                    board.board, connector.name, bus.role
                ));
            };
            if binding.kind != bus.signal {
                return Err(format!(
                    "board {}: connector '{}' brings out '{}' over role '{}', which is a {} binding -- the socket's group and the bound kind are one fact",
                    board.board, connector.name, bus.signal, bus.role, binding.kind
                ));
            }
            for (signal, pin) in &binding.pins {
                brought_out.push((pin.pin.clone(), format!("role '{}' as {signal}", bus.role)));
            }
        }
        for line in &connector.pins {
            if !part_row.has_pin(&line.pin) {
                return Err(format!(
                    "board {}: connector '{}' brings {} out at position {}, which is not in part {}'s pin list (if the pin exists on silicon, grow the parts row from the datasheet)",
                    board.board, connector.name, line.pin, line.signal, part
                ));
            }
            if let Some(owner) = part_row.reserved_by(&line.pin) {
                return Err(format!(
                    "board {}: connector '{}' brings {} out at position {}, but part {} RESERVES that pin for {} -- a program does not own it, so nothing plugged into the socket can be reached through it",
                    board.board, connector.name, line.pin, line.signal, part, owner
                ));
            }
            if let Some((_, by)) = brought_out.iter().find(|(pin, _)| *pin == line.pin) {
                return Err(format!(
                    "board {}: connector '{}' brings {} out both as position {} and through {} -- one wire, one statement",
                    board.board, connector.name, line.pin, line.signal, by
                ));
            }
            brought_out.push((line.pin.clone(), format!("position {}", line.signal)));
        }
    }
    Ok(ResolvedBoard { board, part, bindings, module_pins })
}

/// True when a row list still holds something a doc comment could document.
fn documents_something(rest: &[Row]) -> bool {
    rest.iter().any(|row| !matches!(row, Row::Blank | Row::Comment(_)))
}

/// Renders a section comment with one marker per line, at a given indent.
///
/// A doc marker, so a section's warning travels with the constants it qualifies rather than being
/// separable from them -- a caution such as "this dummy-cycle count must be asked of the part, and a
/// wrong one returns plausible garbage rather than failing" is worth nothing if it can be parted
/// from the numbers it guards.
///
/// A doc comment must document something, so a comment nothing follows keeps the ordinary marker
/// -- an empty trailing doc comment is not valid Rust.
fn push_section_comment(out: &mut String, indent: &str, marker: &str, comment: &str) {
    for line in comment.split('\n') {
        out.push_str(&format!("{indent}{marker} {line}\n"));
    }
}

/// Opens a generated C# facts class. It is `internal`: its constants are a chip's, a board's, an
/// extension's or a part's own facts, read by the drivers and classes compiled into the same
/// assembly, and a program reaches a board through `Lamella.Hardware.TargetBoard` and dotnet/iot's
/// types alone.
fn emit_header(out: &mut String, class: &str, what: &str, sources: &[String], regen: &str) {
    out.push_str(&format!(
        "// GENERATED by lamella-bsp-gen from {list} -- DO NOT EDIT.\n// Regenerate: {regen}\n//\n// {what}\nnamespace Lamella.Generated\n{{\n    internal sealed class {class}\n    {{\n        private {class}() {{ }}\n",
        list = sources.join(" + "),
    ));
}

fn push_const(out: &mut String, kind: &str, name: &str, value: &str) {
    out.push_str(&format!("        public const {kind} {name} = {value};\n"));
}

/// What `<ROLE>_DRIVER_FAMILY` means, rendered at a given indent.
///
/// A doc comment rather than a section comment, because this one has to reach a reader of the
/// published source: only `///` and `//!` survive stripping in a `.rs` or `.cs`, and a plain `//`
/// section header does not. This is a new public string, so the sentence that says how to read it
/// has to travel with it.
fn driver_family_note(indent: &str) -> String {
    let lines = [
        "driver family: which REGISTER MAP is behind a role, as `<chip family>-<block>`. The",
        "role's `KIND` says what the application asked for -- a uart, an spi -- and two",
        "peripherals of the same kind can share no register at all, so a consumer that selects a",
        "driver at run time needs both: KIND is what was asked for, this is what the silicon is.",
        "Neither alone is enough. One SERCOM block serves uart, spi and i2c, so the block does not",
        "name a driver; and a uart is a different register map on every family, so the kind does",
        "not either. Derived from the bound instance's block, so it cannot be transcribed wrongly.",
    ];
    let mut out = String::from("\n");
    for line in lines {
        out.push_str(&format!("{indent}/// {line}\n"));
    }
    out
}

fn finish_class(out: &mut String) -> Result<(), String> {
    out.push_str("    }\n}\n");
    let mut seen = std::collections::HashSet::new();
    for line in out.lines() {
        if let Some(rest) = line.trim().strip_prefix("public const ") {
            if let Some(name) = rest.split_whitespace().nth(1) {
                if !seen.insert(name.to_string()) {
                    return Err(format!("duplicate emitted constant '{name}'"));
                }
            }
        }
    }
    Ok(())
}

/// The rows of `block`'s channel map that its family layout states, by the one rule every layout
/// emitter shares: [`crate::family_channels`].
fn family_channels(block: &BlockTable) -> Result<&[crate::Channel], String> {
    crate::family_channels(&format!("block {}", block.block), &block.channels)
}

/// The generated layout class name for a block: `Samd21SercomUsartLayout`.
#[must_use]
pub fn layout_class(block: &BlockTable) -> String {
    format!("{}{}{}Layout", pascal(&block.family), pascal(&block.block), pascal(&block.mode))
}

/// Emits a block's C# layout class: `_OFF` offsets, `_WIDTH` widths, field masks + `_LSB`
/// shifts, and block constants -- all block-relative, no addresses.
pub fn emit_layout_csharp(block: &BlockTable, source: &str, regen: &str) -> Result<String, String> {
    let class = layout_class(block);
    let mut out = String::new();
    let what = format!(
        "The {} {}{} block layout: offsets are instance-base-relative (`base + *_OFF`);\n// instance bases live in {}Instances. Widths are access widths.",
        block.family,
        block.block,
        if block.mode.is_empty() { String::new() } else { format!(" ({} mode)", block.mode) },
        pascal(&block.family),
    );
    emit_header(&mut out, &class, &what, &[source.to_string()], regen);

    out.push_str("\n        // -- register offsets (block-relative) + access widths --\n");
    for register in &block.registers {
        push_const(&mut out, "uint", &format!("{}_OFF", register.name), &format_int(register.offset));
        push_const(&mut out, "int", &format!("{}_WIDTH", register.name), &register.width.to_string());
    }

    out.push_str("\n        // -- fields: <REG>_<FIELD> = the shifted mask; _LSB = the shift --\n");
    for register in &block.registers {
        for field in &register.fields {
            push_const(&mut out, "uint", &format!("{}_{}", register.name, field.name), &format!("0x{:X}", field.mask()));
            push_const(&mut out, "uint", &format!("{}_{}_LSB", register.name, field.name), &field.lsb.to_string());
        }
    }

    if !block.constants.is_empty() {
        out.push_str("\n        // -- block constants --\n");
        for (name, value) in &block.constants {
            let kind = if value.value < 0 { "int" } else { "uint" };
            push_const(&mut out, kind, name, &format_int(*value));
        }
    }
    let prescaler = prescaler_lookup(block)?;
    if !prescaler.is_empty() {
        out.push_str("
        /// <summary>The division PRESCALER code <paramref name=\"code\"/> selects, from the
        /// PRESCALER_DIV constants above, or 0 for a code none of them names.</summary>
        public static uint PrescalerDivisor(uint code)
        {
            switch (code)
            {
");
        for (code, division) in &prescaler {
            out.push_str(&format!("                case {code}: return {division};
"));
        }
        out.push_str("            }
            return 0;
        }
");
    }

    if !block.facts.is_empty() {
        out.push_str("\n        // -- facts as data (chip/electrical facts conversions read) --\n");
        for (name, fact) in &block.facts {
            match fact {
                Fact::Int(value) => {
                    let kind = if value.value < 0 { "int" } else { "uint" };
                    push_const(&mut out, kind, &pascal(name), &format_int(*value));
                }
                Fact::Float(text) => {
                    push_const(&mut out, "double", &pascal(name), text);
                }
            }
        }
    }
    let channels = family_channels(block)?;
    if !channels.is_empty() {
        out.push_str("\n        // -- channel map: Channel_<source> = the mux/AINSEL index; Channel<i>_Pin = the\n        // GPIO index a pin-fed channel taps (the inverse, so no driver carries a pin\n        // literal); ChannelCount = how many rows the map has; IsChannel = whether an\n        // index is one of them --\n");
        for channel in channels {
            push_const(
                &mut out,
                "int",
                &format!("Channel_{}", pascal(&channel.source)),
                &channel.index.to_string(),
            );
        }
        for channel in channels {
            if let Some(('g', pin_index)) = split_pin(&channel.source) {
                push_const(
                    &mut out,
                    "int",
                    &format!("Channel{}_Pin", channel.index),
                    &pin_index.to_string(),
                );
            }
        }
        push_const(&mut out, "int", "ChannelCount", &channels.len().to_string());
        out.push_str("\n        /// <summary>Whether <paramref name=\"channel\"/> is the index of a row in the\n        /// channel map above. The indexes need not run without gaps, so ChannelCount alone\n        /// does not answer this.</summary>\n        public static bool IsChannel(int channel)\n        {\n            switch (channel)\n            {\n");
        for channel in channels {
            out.push_str(&format!("                case {}: return true;\n", channel.index));
        }
        out.push_str("            }\n            return false;\n        }\n");
    }
    for record in &block.calibrations {
        out.push_str(&format!(
            "\n        // -- calibration '{}' (form: {}); integer coefficients, no hardcoding downstream --\n",
            record.name, record.form
        ));
        for (coefficient, value) in &record.coefficients {
            let kind = if value.value < 0 { "int" } else { "uint" };
            push_const(
                &mut out,
                kind,
                &format!("{}_{}", pascal(&record.name), pascal(coefficient)),
                &format_int(*value),
            );
        }
    }
    finish_class(&mut out)?;
    Ok(out)
}

/// The vendor segment a board contributes to a published identifier: the namespace its C# class
/// declares, and the segment its assembly name carries. `raspberry-pi` becomes `RaspberryPi`.
///
/// Public because it has two consumers that must not disagree -- the emitter writes it into
/// `BOARD_VENDOR`, and the gate holds each hand-written board class's `namespace` equal to it.
/// One function rather than one rule applied twice.
#[must_use]
pub fn vendor_segment(vendor: &str) -> String {
    pascal(vendor)
}

/// The generated instances class name for a family: `Samd21Instances`.
#[must_use]
pub fn instances_class(family: &str) -> String {
    format!("{}Instances", pascal(family))
}

/// Emits a family's C# instances class: per row and record field, `<NAME>_<FIELD>` (skipping
/// `-1` not-applicable values), plus a derived `_MASK` beside every `*_bit` field.
pub fn emit_instances_csharp(
    instances: &InstancesTable,
    source: &str,
    regen: &str,
) -> Result<String, String> {
    let class = instances_class(&instances.family);
    let mut out = String::new();
    let what = format!(
        "The {} instance map: where each block copy sits and its per-instance ids.\n// Layout offsets live in the *Layout classes; wiring lives in the per-board *Bindings.",
        instances.family
    );
    emit_header(&mut out, &class, &what, &[source.to_string()], regen);
    out.push('\n');
    for row in &instances.rows {
        let prefix = upper_snake(&row.name);
        for (field, value) in instances.record.iter().zip(&row.values) {
            if *value == -1 {
                continue;
            }
            let hex = field == "base";
            let spelled = if hex { format!("0x{value:X}") } else { value.to_string() };
            push_const(&mut out, "uint", &format!("{prefix}_{}", upper_snake(field)), &spelled);
            if let Some(stem) = field.strip_suffix("_bit") {
                push_const(
                    &mut out,
                    "uint",
                    &format!("{prefix}_{}_MASK", upper_snake(stem)),
                    &format!("0x{:X}", 1i64 << value),
                );
            }
        }
    }
    finish_class(&mut out)?;
    Ok(out)
}


/// What one pad's EIC cell reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtIntTarget {
    /// External interrupt line `n`.
    Line(u32),
    /// The non-maskable interrupt, which is not one of the lines.
    Nmi,
}

/// A family's pad-to-EXTINT map, checked complete by [`extint_map`].
struct ExtIntMap {
    family: String,
    /// The strata files the map was read from, for the generated header.
    sources: Vec<String>,
    /// (PORT group, pad index, what the pad raises), sorted by group and then by index.
    pads: Vec<(u32, u32, ExtIntTarget)>,
    /// The PMUX value selecting the EIC function, which every pad in the map shares.
    function: i64,
    /// The eic block's layout class (C#, Swift) and module (Rust), where `LINE_COUNT` is published.
    eic_layout_class: String,
    eic_layout_module: String,
}

/// The generated pad-to-EXTINT lookup class name for a family: `Samd21Pins`.
#[must_use]
pub fn pins_class(family: &str) -> String {
    format!("{}Pins", pascal(family))
}

/// Reads the pad-to-EXTINT map a family's pin table states, or `None` when the table has no EIC
/// rows.
///
/// The emitted lookup answers "no external interrupt" for every pad it has no row for, so an
/// incomplete map would describe a pad that raises a line as a pad that raises nothing. Every refusal
/// here protects that answer: the map is emitted only when each pad a part of the family lists has
/// exactly one EIC row, each row names a line the controller has or the non-maskable interrupt, every
/// line has a pad, and every row selects the same function.
fn extint_map(set: &FamilySet) -> Result<Option<ExtIntMap>, String> {
    let family = &set.family;
    let rows: Vec<&PinRow> = set.pins.rows.iter().filter(|row| row.instance == "eic").collect();
    let Some(first) = rows.first() else { return Ok(None) };

    let eic = set
        .block("eic", "")
        .ok_or_else(|| format!("pins.toml states EIC rows but there is no eic block table"))?;
    if eic.emit.is_some() {
        return Err(String::from(
            "the eic block's table narrows its languages with `emit`, but the pad-to-EXTINT lookup \
             names that block's layout in every language the family emits -- leave the key out",
        ));
    }
    let line_count = eic
        .constant("LINE_COUNT")
        .and_then(|count| u32::try_from(count).ok())
        .filter(|count| *count > 0)
        .ok_or_else(|| {
            format!(
                "the eic block states no LINE_COUNT -- the lookup's lines are checked against \
                 it, and a count read off a register width can be larger than the controller"
            )
        })?;
    let port = set
        .block("port", "")
        .ok_or_else(|| format!("pins.toml states EIC rows but there is no port block table"))?;
    let function = port
        .constant(&format!("FUNC_{}", first.function.to_ascii_uppercase()))
        .ok_or_else(|| format!("the port block states no FUNC_{} constant", first.function))?;

    let mut pads: Vec<(u32, u32, ExtIntTarget)> = Vec::new();
    for row in &rows {
        let (letter, index) = split_pin(&row.pin)
            .filter(|(letter, _)| letter.is_ascii_lowercase())
            .ok_or_else(|| format!("EIC row '{}' does not name a pad as P<group><index>", row.pin))?;
        let group = u32::from(letter) - u32::from('a');
        if row.function != first.function {
            return Err(format!(
                "EIC rows select function {} on {} and {} on {} -- the lookup publishes one \
                 function value for every pad it answers",
                first.function, first.pin, row.function, row.pin
            ));
        }
        let target = if row.signal == "nmi" {
            ExtIntTarget::Nmi
        } else {
            let line = row
                .signal
                .strip_prefix("extint")
                .and_then(|n| n.parse::<u32>().ok())
                .ok_or_else(|| {
                    format!(
                        "EIC row '{}' states signal '{}' -- an EIC row states `extint<n>` or \
                         `nmi`, and the lookup has no other answer to give",
                        row.pin, row.signal
                    )
                })?;
            if line >= line_count {
                return Err(format!(
                    "'{}' states EXTINT {line}, but the eic block states {line_count} lines",
                    row.pin
                ));
            }
            ExtIntTarget::Line(line)
        };
        if pads.iter().any(|(g, i, _)| *g == group && *i == index) {
            return Err(format!("'{}' has two EIC rows -- a pad raises one line", row.pin));
        }
        pads.push((group, index, target));
    }
    pads.sort_by_key(|(group, index, _)| (*group, *index));

    let unraised: Vec<String> = (0..line_count)
        .filter(|line| !pads.iter().any(|(_, _, target)| *target == ExtIntTarget::Line(*line)))
        .map(|line| line.to_string())
        .collect();
    if !unraised.is_empty() {
        return Err(format!(
            "no EIC row raises line {} of the {line_count} the eic block states -- a complete \
             map gives every line a pad",
            unraised.join(", ")
        ));
    }

    let mut missing: Vec<String> = Vec::new();
    for part in &set.parts.rows {
        for entry in &part.pins {
            let (lo, hi) = entry.split_once('-').unwrap_or((entry.as_str(), entry.as_str()));
            let (Some((letter, first_index)), Some((last_letter, last_index))) = (split_pin(lo), split_pin(hi))
            else {
                continue;
            };
            if letter != last_letter || !letter.is_ascii_lowercase() {
                continue;
            }
            let group = u32::from(letter) - u32::from('a');
            for index in first_index..=last_index {
                let name = format!("P{}{index:02}", letter.to_ascii_uppercase());
                if !pads.iter().any(|(g, i, _)| *g == group && *i == index) && !missing.contains(&name) {
                    missing.push(name);
                }
            }
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "{} {} in a part's present-list with no EIC row, so the lookup would answer that \
             {} no external interrupt -- transcribe the EIC column for every pad the parts list",
            missing.join(", "),
            if missing.len() == 1 { "is" } else { "are" },
            if missing.len() == 1 { "it raises" } else { "they raise" },
        ));
    }

    Ok(Some(ExtIntMap {
        family: family.clone(),
        sources: vec![
            format!("csp/{family}/pins.toml"),
            format!("csp/{family}/blocks/port.toml"),
            format!("csp/{family}/blocks/eic.toml"),
        ],
        pads,
        function,
        eic_layout_class: layout_class(eic),
        eic_layout_module: layout_module(eic),
    }))
}

/// The PORT groups a map covers, ascending.
fn extint_groups(map: &ExtIntMap) -> Vec<u32> {
    let mut groups: Vec<u32> = map.pads.iter().map(|(group, _, _)| *group).collect();
    groups.dedup();
    groups
}

/// `0 for PA, 1 for PB`: what each group number means, spelled from the groups the map covers.
fn extint_group_phrase(map: &ExtIntMap) -> String {
    extint_groups(map)
        .iter()
        .map(|group| format!("{group} for P{}", char::from_u32(u32::from('A') + group).unwrap_or('?')))
        .collect::<Vec<_>>()
        .join(", ")
}

/// One pad's answer as every emitted language spells it: the line number, or the NMI constant.
fn extint_answer(target: ExtIntTarget) -> String {
    match target {
        ExtIntTarget::Line(line) => line.to_string(),
        ExtIntTarget::Nmi => "EXTINT_NMI".to_string(),
    }
}

/// Emits a family's pad-to-EXTINT lookup as a C# class: the two answers that are not a line, the
/// PMUX value selecting the EIC, and `ExtIntLine(group, index)`.
fn emit_pins_csharp(map: &ExtIntMap, regen: &str) -> Result<String, String> {
    let class = pins_class(&map.family);
    let mut out = String::new();
    let what = format!(
        "The {} external interrupt line each pad raises, looked up by PORT group and pad index.\n// A pad raises its line only while its multiplexer selects the EIC function.",
        map.family
    );
    emit_header(&mut out, &class, &what, &map.sources, regen);

    out.push_str("\n        /// <summary>Returned by ExtIntLine for a pad that raises no external interrupt.</summary>\n");
    push_const(&mut out, "int", "EXTINT_NONE", "-1");
    out.push_str(
        "        /// <summary>Returned by ExtIntLine for the pad whose EIC function is the non-maskable\n        /// interrupt, which is not one of the external interrupt lines.</summary>\n",
    );
    push_const(&mut out, "int", "EXTINT_NMI", "-2");
    out.push_str(
        "        /// <summary>The PMUX function value that selects the EIC on every pad ExtIntLine\n        /// answers for.</summary>\n",
    );
    push_const(&mut out, "uint", "EXTINT_FUNCTION", &map.function.to_string());

    out.push_str(&format!(
        "\n        /// <summary>The external interrupt line a pad raises while its PMUX selects\n        /// EXTINT_FUNCTION: a line below {layout}.LINE_COUNT, EXTINT_NMI, or EXTINT_NONE.</summary>\n        /// <param name=\"group\">The PORT group: {groups}.</param>\n        /// <param name=\"index\">The pad's index within its group.</param>\n        public static int ExtIntLine(int group, int index)\n        {{\n",
        layout = map.eic_layout_class,
        groups = extint_group_phrase(map),
    ));
    for group in extint_groups(map) {
        out.push_str(&format!(
            "            if (group == {group})\n            {{\n                switch (index)\n                {{\n"
        ));
        for (_, index, target) in map.pads.iter().filter(|(g, _, _)| *g == group) {
            out.push_str(&format!("                    case {index}: return {};\n", extint_answer(*target)));
        }
        out.push_str("                }\n                return EXTINT_NONE;\n            }\n");
    }
    out.push_str("            return EXTINT_NONE;\n        }\n");
    finish_class(&mut out)?;
    Ok(out)
}

/// Emits a family's pad-to-EXTINT lookup as a Rust module: the same constants as
/// [`emit_pins_csharp`], and the lookup as a `const fn` spelled `extint_line`.
fn emit_pins_rust(map: &ExtIntMap, regen: &str) -> Result<String, String> {
    let mut out = String::new();
    let what = format!(
        "The {} external interrupt line each pad raises, with the lookup `extint_line`. A pad raises\n// its line only while its multiplexer selects the EIC function.",
        map.family,
    );
    emit_rust_header(&mut out, &what, &map.sources, regen);

    out.push_str("\n/// Returned by [`extint_line`] for a pad that raises no external interrupt.\n");
    push_rust_const(&mut out, "i32", "EXTINT_NONE", "-1");
    out.push_str(
        "/// Returned by [`extint_line`] for the pad whose EIC function is the non-maskable interrupt, which\n/// is not one of the external interrupt lines.\n",
    );
    push_rust_const(&mut out, "i32", "EXTINT_NMI", "-2");
    out.push_str("/// The PMUX function value that selects the EIC on every pad [`extint_line`] answers for.\n");
    push_rust_const(&mut out, "u32", "EXTINT_FUNCTION", &map.function.to_string());

    out.push_str(&format!(
        "\n/// The external interrupt line a pad raises while its PMUX selects [`EXTINT_FUNCTION`]: a line\n/// below `LINE_COUNT` in `{module}`, [`EXTINT_NMI`], or [`EXTINT_NONE`]. `group` is the PORT group,\n/// {groups}; `index` is the pad's index within its group.\n#[must_use]\npub const fn extint_line(group: u32, index: u32) -> i32 {{\n    match (group, index) {{\n",
        module = map.eic_layout_module,
        groups = extint_group_phrase(map),
    ));
    for (group, index, target) in &map.pads {
        out.push_str(&format!("        ({group}, {index}) => {},\n", extint_answer(*target)));
    }
    out.push_str("        _ => EXTINT_NONE,\n    }\n}\n");
    finish_rust(&out)?;
    Ok(out)
}

/// Emits a family's pad-to-EXTINT lookup as a Swift caseless enum: the same constants as
/// [`emit_pins_csharp`], and the lookup spelled `extIntLine`.
fn emit_pins_swift(map: &ExtIntMap, regen: &str) -> Result<String, String> {
    let class = pins_class(&map.family);
    let mut out = String::new();
    let what = format!(
        "The {} external interrupt line each pad raises, with the lookup `extIntLine`. A pad raises\n// its line only while its multiplexer selects the EIC function.",
        map.family,
    );
    emit_swift_header(&mut out, &what, &map.sources, regen);

    out.push_str(&format!("\npublic enum {class} {{\n"));
    out.push_str("    /// Returned by `extIntLine` for a pad that raises no external interrupt.\n");
    push_swift_const(&mut out, "Int32", "EXTINT_NONE", "-1");
    out.push_str(
        "    /// Returned by `extIntLine` for the pad whose EIC function is the non-maskable interrupt,\n    /// which is not one of the external interrupt lines.\n",
    );
    push_swift_const(&mut out, "Int32", "EXTINT_NMI", "-2");
    out.push_str("    /// The PMUX function value that selects the EIC on every pad `extIntLine` answers for.\n");
    push_swift_const(&mut out, "UInt32", "EXTINT_FUNCTION", &map.function.to_string());

    out.push_str(&format!(
        "\n    /// The external interrupt line a pad raises while its PMUX selects `EXTINT_FUNCTION`: a line\n    /// below `{layout}.LINE_COUNT`, `EXTINT_NMI`, or `EXTINT_NONE`. `group` is the PORT group,\n    /// {groups}; `index` is the pad's index within its group.\n    public static func extIntLine(group: UInt32, index: UInt32) -> Int32 {{\n        switch (group, index) {{\n",
        layout = map.eic_layout_class,
        groups = extint_group_phrase(map),
    ));
    for (group, index, target) in &map.pads {
        out.push_str(&format!("        case ({group}, {index}): return {}\n", extint_answer(*target)));
    }
    out.push_str("        default: return EXTINT_NONE\n        }\n    }\n}\n");
    finish_swift(&out)?;
    Ok(out)
}

/// The generated bindings class name for a board: `MicrochipSamD21XplainedProBindings`.
#[must_use]
pub fn bindings_class(board: &str) -> String {
    format!("{}Bindings", pascal(board))
}

/// The name of the class a board's C# package declares by hand beside its generated bindings: the
/// bindings name less the maker the board's id begins with, so `raspberrypi-pico-2-w` gives `Pico2W`. Its
/// namespace is `Lamella.Boards.` and the board's [`vendor_segment`]. `csharp/build-boards.ps1`
/// compiles the package into the board's facts assembly, which is `Lamella.Hardware.Facts` for every
/// board.
#[must_use]
pub fn board_class(board: &str) -> String {
    let name = pascal(board);
    let maker = board.split('-').next().unwrap_or_default();
    match name.get(maker.len()..) {
        Some(rest) if !rest.is_empty() => rest.to_string(),
        _ => name,
    }
}

/// The file the generated half of `Lamella.Hardware.TargetBoard` is written to, in a board's
/// `csharp` directory.
pub const TARGET_BOARD_FACTS_FILE: &str = "TargetBoardFacts.g.cs";

/// `Lamella.Hardware.PinFunctions`' flags, which a board's pin table states for each pin.
mod pin_function {
    /// A general-purpose input or output.
    pub const GPIO: u32 = 1;
    /// An I2C bus's data line.
    pub const I2C_SDA: u32 = 2;
    /// An I2C bus's clock line.
    pub const I2C_SCL: u32 = 4;
    /// An SPI bus's clock line.
    pub const SPI_SCK: u32 = 8;
    /// The line an SPI bus's controller sends on.
    pub const SPI_MOSI: u32 = 16;
    /// The line an SPI bus's controller receives on.
    pub const SPI_MISO: u32 = 32;
    /// An SPI bus's chip select.
    pub const SPI_CS: u32 = 64;
    /// The line a serial port sends on.
    pub const UART_TX: u32 = 128;
    /// The line a serial port receives on.
    pub const UART_RX: u32 = 256;
    /// A PWM channel's output.
    pub const PWM: u32 = 512;
    /// An input of the chip's converter.
    pub const ADC: u32 = 1024;
}

/// One pin's record in a board's facts: what `Lamella.Hardware.BoardPin` answers for it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PinFacts {
    /// The labels the board prints for the pin, in order.
    pub labels: Vec<String>,
    /// `PinFunctions` flags.
    pub functions: u32,
    /// The I2C bus the pin's I2C function belongs to.
    pub i2c_bus: Option<i64>,
    /// The SPI bus the pin's SPI function belongs to.
    pub spi_bus: Option<i64>,
    /// The PWM chip `TargetBoard.CreatePwmChannel` takes for the channel that drives the pin.
    pub pwm_chip: Option<i64>,
    /// That channel's number, which on the RP2350 is the GPIO line.
    pub pwm_channel: Option<i64>,
    /// The converter channel that reads the pin.
    pub adc_channel: Option<i64>,
}

/// One I2C bus in a board's facts: its number and its two pins, by pin number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct I2cBusFacts {
    /// The bus's number, the one `I2cConnectionSettings.BusId` takes.
    pub number: i64,
    /// The data pin's number.
    pub sda: Option<i64>,
    /// The clock pin's number.
    pub scl: Option<i64>,
}

/// One SPI bus in a board's facts: its number, its pins by pin number, and the slowest and fastest
/// rates its driver makes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpiBusFacts {
    /// The bus's number, the one `SpiConnectionSettings.BusId` takes.
    pub number: i64,
    /// The clock pin's number.
    pub sck: Option<i64>,
    /// The number of the pin the controller sends on.
    pub mosi: Option<i64>,
    /// The number of the pin the controller receives on.
    pub miso: Option<i64>,
    /// The chip selects' pin numbers, by line.
    pub selects: Vec<i64>,
    /// The slowest rate in hertz the driver makes.
    pub min_hz: i64,
    /// The fastest rate in hertz the driver makes.
    pub max_hz: i64,
}

/// Everything `Lamella.Hardware.TargetBoard` reads of a board beyond its id and its arming.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetBoardFacts {
    /// The board's maker, as the maker names itself.
    pub maker: String,
    /// The board's product name, as its maker names it.
    pub product: String,
    /// The chip's name, as its maker writes it.
    pub chip: String,
    /// The processor's clock in hertz under the default plan; 0 where the table states none.
    pub clock_hz: i64,
    /// By pin number, 0 to the highest; empty where the part states no complete pin set.
    pub pins: Vec<PinFacts>,
    /// The I2C buses the board's bindings bind, in table order.
    pub i2c: Vec<I2cBusFacts>,
    /// The SPI buses the board's bindings bind, in table order.
    pub spi: Vec<SpiBusFacts>,
}

/// The slice whose output the RP2350's GPIO `line` carries (datasheet 12.5.2, Table 1130): GPIO0 to GPIO15
/// are slices 0 to 7, A then B, GPIO16 to GPIO31 the same again, GPIO32 to GPIO39 slices 8 to 11, and
/// GPIO40 to GPIO47 those again.
#[must_use]
pub fn rp2350_pwm_slice(line: i64) -> i64 {
    if line < 32 { (line / 2) % 8 } else { 8 + ((line - 32) / 2) % 4 }
}

/// The chip's name as its maker writes it, from the part id: upper case, as `rp2350a` is the
/// RP2350A and `stm32f769ni` the STM32F769NI, but for the two makers whose names are not: Nordic's
/// `nRF51822` and Espressif's `ESP32-C6`.
#[must_use]
pub fn chip_name(part: &str) -> String {
    if let Some(rest) = part.strip_prefix("nrf") {
        return format!("nRF{}", rest.to_ascii_uppercase());
    }
    if let Some(rest) = part.strip_prefix("esp32") {
        return format!("ESP32-{}", rest.to_ascii_uppercase());
    }
    part.to_ascii_uppercase()
}

/// The frequency the board's default plan runs the processor at, or 0 where the table states none.
///
#[must_use]
pub fn cpu_clock_hz(family: &str, plan: Option<&Plan>) -> i64 {
    match family {
        "nrf51" => return 16_000_000,
        "nrf52833" => return 64_000_000,
        _ => {}
    }
    let Some(plan) = plan else { return 0 };
    let keys: &[&str] = match family {
        "rp2350" | "rp2040" => &["clk_sys_hz"],
        "sam3x" => &["mck_hz"],
        "esp32c6" => &["xtal_hz"],
        _ if family.starts_with("stm32") => &["sysclk_hz", "hclk_hz", "hsi_hz", "msi_hz", "msis_hz"],
        _ if family.starts_with("sam") && !family.starts_with("sam4") => &["gclk0_hz"],
        _ => &[],
    };
    keys.iter().find_map(|key| plan.rate(key)).unwrap_or(0)
}

/// The slowest and fastest clock an SPI bus's driver makes on `family`, as the driver computes them.
///
fn spi_rate_range(family: &str, board: &str, plan: Option<&Plan>) -> Result<(i64, i64), String> {
    match family {
        "rp2350" => {
            let sspclk = plan.and_then(|plan| plan.rate("clk_peri_hz")).ok_or_else(|| {
                format!("{board}: the default plan states no clk_peri_hz, which an SPI bus's rates divide")
            })?;
            Ok((sspclk / (254 * 256), sspclk / 2))
        }
        "nrf51" => Ok((125_000, 4_000_000)),
        "nrf52833" => Ok((125_000, 8_000_000)),
        "esp32c6" => {
            let xtal = plan.and_then(|plan| plan.rate("xtal_hz")).ok_or_else(|| {
                format!("{board}: the default plan states no xtal_hz, which an SPI bus's rates divide")
            })?;
            Ok((xtal / (16 * 64), xtal))
        }
        _ => Err(format!("{board}: the {family} family's SPI rates are not stated to this generator")),
    }
}

/// A bus's number as `Lamella.Hardware.TargetBoard` and the driver table give it, on every family:
/// the block number its instance ends in (`sercom3` is bus 3, `spi1` bus 1), which is the id its
/// board class binds it at. Two bindings of a kind on one block would be one bus listed twice, so
/// that is refused.
fn facts_bus_number(board: &str, binding: &Binding, listed: &[i64]) -> Result<i64, String> {
    let number = i64::from(bus_number(board, &binding.instance)?);
    if listed.contains(&number) {
        return Err(format!(
            "{board}: {} binding '{}' is on block {number}, as another {} binding is, and one block is one bus",
            binding.kind, binding.role, binding.kind
        ));
    }
    Ok(number)
}

/// The pin names a part's `pins` list states, each range expanded: `PA12-PA15` is PA12 to PA15, and
/// `P0.04-P0.15` P0.04 to P0.15.
fn expand_part_pins(board: &str, entries: &[String]) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in entries {
        let Some((first, last)) = entry.split_once('-') else {
            names.push(entry.clone());
            continue;
        };
        let (Some((port, from)), Some((last_port, to))) = (split_pin(first), split_pin(last)) else {
            return Err(format!("{board}: the part's pin range '{entry}' does not name two pins"));
        };
        if port != last_port || to < from {
            return Err(format!("{board}: the part's pin range '{entry}' is not one port, low to high"));
        }
        let digits = first.len() - first.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        let prefix = &first[..first.len() - digits];
        for index in from..=to {
            names.push(format!("{prefix}{index:0digits$}"));
        }
    }
    Ok(names)
}

/// What `Lamella.Hardware.TargetBoard` reads of `resolved` beyond its id.
///
/// The pins are numbered as the family's GPIO driver numbers them ([`logical_pin`]), 0 to the
/// highest the part's pin set names, and only where the part states that set complete: a number the
/// set leaves out names no pin and has no functions. A part whose set is a subset gives no pin table
/// and so no bus tables, since a bus's pins are pins of the table, and `TargetBoard` refuses those
/// members there. What a pin can be is the chip's function table where this generator holds it whole
/// (the RP2350's, by its regular F1 to F4 columns), and otherwise GPIO; to that each binding adds the
/// function it gives the pin. On the RP2350 every pin carries PWM chip 0 and its own line as the
/// channel, which `TargetBoard.CreatePwmChannel` maps to the line's slice and output, and a converter
/// channel only where the board leaves the channel's pad to it.
pub fn target_board_facts(set: &FamilySet, resolved: &ResolvedBoard) -> Result<TargetBoardFacts, String> {
    let board = &resolved.board.board;
    let family = set.family.as_str();
    let stated = |value: &str, key: &str| -> Result<String, String> {
        if value.is_empty() {
            return Err(format!("{board}: the board table states no {key}, which TargetBoard answers"));
        }
        if value.chars().any(|c| c.is_control() || c == '"' || c == '\\') {
            return Err(format!("{board}: the board table's {key} '{value}' holds a quote, a backslash or a control character"));
        }
        Ok(value.to_string())
    };
    let maker = stated(&resolved.board.maker, "maker")?;
    let product = stated(&resolved.board.product, "product")?;
    let plan = resolved.board.default_plan();
    let mut facts = TargetBoardFacts {
        maker,
        product,
        chip: chip_name(&resolved.part),
        clock_hz: cpu_clock_hz(family, plan),
        pins: Vec::new(),
        i2c: Vec::new(),
        spi: Vec::new(),
    };
    let part = set
        .parts
        .rows
        .iter()
        .find(|row| row.part == resolved.part)
        .ok_or_else(|| format!("{board}: part '{}' is not in parts.toml", resolved.part))?;
    if !part.pins_complete {
        return Ok(facts);
    }
    let mut numbered: Vec<(i64, String)> = Vec::new();
    for name in expand_part_pins(board, &part.pins)? {
        let number = logical_pin(family, board, &name)?;
        if let Some(earlier) = pins_listed(&numbered, number) {
            return Err(format!("{board}: part '{}' lists pin {number} twice, as {earlier} and as {name}", resolved.part));
        }
        numbered.push((number, name));
    }
    let count = numbered.iter().map(|(number, _)| number + 1).max().unwrap_or(0);
    if count == 0 {
        return Err(format!("{board}: part '{}' states its whole pin set and it names no pin", resolved.part));
    }
    let mut pins = vec![PinFacts::default(); usize::try_from(count).unwrap_or(0)];
    for (number, name) in &numbered {
        let pin = &mut pins[*number as usize];
        pin.functions |= pin_function::GPIO;
        if resolved.board.pin_labels == "chip" {
            pin.labels.push(name.clone());
        }
        if family == "rp2350" {
            let n = *number;
            pin.functions |= pin_function::PWM;
            pin.pwm_chip = Some(0);
            pin.pwm_channel = Some(n);
            pin.functions |= if n % 2 == 0 { pin_function::I2C_SDA } else { pin_function::I2C_SCL };
            pin.i2c_bus = Some((n / 2) % 2);
            pin.functions |= match n % 4 {
                0 => pin_function::SPI_MISO | pin_function::UART_TX,
                1 => pin_function::SPI_CS | pin_function::UART_RX,
                2 => pin_function::SPI_SCK,
                _ => pin_function::SPI_MOSI,
            };
            pin.spi_bus = Some((n / 8) % 2);
        }
    }
    let number_of = |pin: &PinRef| -> Result<i64, String> {
        let number = logical_pin(family, board, &pin.pin)?;
        if number < 0 || number >= count || pins_listed(&numbered, number).is_none() {
            return Err(format!("{board}: a binding names {}, which the part's complete pin set does not", pin.pin));
        }
        Ok(number)
    };
    for binding in &resolved.bindings {
        let signal = |name: &str| binding.pins.iter().find(|(signal, _)| signal == name).map(|(_, pin)| pin);
        match binding.kind.as_str() {
            "i2c" => {
                let listed: Vec<i64> = facts.i2c.iter().map(|bus| bus.number).collect();
                let bus = facts_bus_number(board, binding, &listed)?;
                let mut entry = I2cBusFacts { number: bus, sda: None, scl: None };
                for (name, flag) in [("sda", pin_function::I2C_SDA), ("scl", pin_function::I2C_SCL)] {
                    let Some(pin) = signal(name) else {
                        return Err(format!("{board}: i2c binding '{}' states no {name} pin", binding.role));
                    };
                    let number = number_of(pin)?;
                    pins[number as usize].functions |= flag;
                    pins[number as usize].i2c_bus = Some(bus);
                    if name == "sda" { entry.sda = Some(number) } else { entry.scl = Some(number) }
                }
                facts.i2c.push(entry);
            }
            "spi" => {
                let listed: Vec<i64> = facts.spi.iter().map(|bus| bus.number).collect();
                let bus = facts_bus_number(board, binding, &listed)?;
                let (min_hz, max_hz) = spi_rate_range(family, board, plan)?;
                let mut entry = SpiBusFacts { number: bus, sck: None, mosi: None, miso: None, selects: Vec::new(), min_hz, max_hz };
                for (name, flag) in [
                    ("sck", pin_function::SPI_SCK),
                    ("mosi", pin_function::SPI_MOSI),
                    ("miso", pin_function::SPI_MISO),
                    ("cs", pin_function::SPI_CS),
                ] {
                    let Some(pin) = signal(name) else {
                        if name == "cs" {
                            continue;
                        }
                        return Err(format!("{board}: spi binding '{}' states no {name} pin", binding.role));
                    };
                    let number = number_of(pin)?;
                    pins[number as usize].functions |= flag;
                    pins[number as usize].spi_bus = Some(bus);
                    match name {
                        "sck" => entry.sck = Some(number),
                        "mosi" => entry.mosi = Some(number),
                        "miso" => entry.miso = Some(number),
                        _ => entry.selects.push(number),
                    }
                }
                facts.spi.push(entry);
            }
            "uart" => {
                if let Some((name, _)) = binding.pins.iter().find(|(name, _)| name != "tx" && name != "rx") {
                    return Err(format!("{board}: uart binding '{}' names a signal '{name}', and its lines are tx and rx", binding.role));
                }
                if binding.pins.is_empty() {
                    return Err(format!("{board}: uart binding '{}' states neither tx nor rx", binding.role));
                }
                for (name, flag) in [("tx", pin_function::UART_TX), ("rx", pin_function::UART_RX)] {
                    let Some(pin) = signal(name) else { continue };
                    let number = number_of(pin)?;
                    pins[number as usize].functions |= flag;
                }
            }
            "pwm" if family == "rp2350" => {
                for (name, pin) in &binding.pins {
                    if name != "a" && name != "b" {
                        return Err(format!(
                            "{board}: pwm binding '{}' names a signal '{name}', and a slice's outputs are a and b",
                            binding.role
                        ));
                    }
                    number_of(pin)?;
                }
            }
            "pwm" => {
                return Err(format!(
                    "{board}: pwm binding '{}' on the {family} family, whose PWM numbers this generator does not state",
                    binding.role
                ));
            }
            "adc" if family == "rp2350" => {
                let block = set.block("adc", "").ok_or_else(|| format!("{board}: the {family} family has no adc block"))?;
                let (channels, _) = rp_adc_channels(set, resolved, &block.channels)?;
                for channel in channels {
                    let (Some(pin), None) = (channel.pin, &channel.reserved_by) else { continue };
                    if pin < 0 || pin >= count {
                        continue;
                    }
                    pins[pin as usize].functions |= pin_function::ADC;
                    pins[pin as usize].adc_channel = Some(channel.index);
                }
            }
            "adc" => {
                return Err(format!(
                    "{board}: adc binding '{}' on the {family} family, whose converter channels this generator does not state",
                    binding.role
                ));
            }
            other => {
                return Err(format!("{board}: binding '{}' is of kind '{other}', whose pins a board's facts cannot state", binding.role));
            }
        }
    }
    for pin in &pins {
        for label in &pin.labels {
            if label.is_empty() || label.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '\\') {
                return Err(format!("{board}: the pin label '{label}' is empty or holds a space, a quote or a control character"));
            }
        }
    }
    facts.pins = pins;
    Ok(facts)
}

/// The name a part's pin set lists for `number`, where it lists one.
fn pins_listed(numbered: &[(i64, String)], number: i64) -> Option<&str> {
    numbered.iter().find(|(n, _)| *n == number).map(|(_, name)| name.as_str())
}

/// A C# string literal holding `units`, one char each: a printable ASCII char as itself, and every
/// other char as `\uXXXX`.
fn csharp_char_table(units: &[u32]) -> Result<String, String> {
    let mut out = String::from("\"");
    for &unit in units {
        if unit >= 0xD800 {
            return Err(format!("a facts table value {unit} does not fit one char below the surrogates"));
        }
        match char::from_u32(unit) {
            Some(c) if (' '..='~').contains(&c) && c != '"' && c != '\\' => out.push(c),
            _ => out.push_str(&format!("\\u{unit:04X}")),
        }
    }
    out.push('"');
    Ok(out)
}

/// A number a facts table stores plus one, 0 standing for none.
fn stored(value: Option<i64>) -> Result<u32, String> {
    match value {
        None => Ok(0),
        Some(value) => u32::try_from(value + 1).map_err(|_| format!("a facts table value {value} is negative")),
    }
}

/// A rate stored as two chars of 15 bits, high first.
fn stored_wide(value: i64) -> Result<[u32; 2], String> {
    let value = u32::try_from(value).map_err(|_| format!("a facts table rate {value} is negative or too large"))?;
    Ok([value >> 15, value & 0x7FFF])
}

/// Emits what `Lamella.Hardware.TargetBoard` asks a board's facts for: the board's id, which is the
/// name a build selects the board by, the call that arms the board, and [`target_board_facts`].
///
/// `TargetBoard` is compiled once, in `libs/Lamella.Hardware`, against the facts assembly's fixed name,
/// `Lamella.Hardware.Facts`, and `csharp/build-boards.ps1` compiles this file into the board's own
/// facts assembly of that name. So every member here is a method or a property, never a constant: a
/// constant would be compiled into `Lamella.Hardware` from the boardless facts it is built against.
/// `board_class` is the class the board's package declares by hand
/// ([`board_class`]), when it declares one. Its type initializer binds the board's buses, so arming
/// reads its `BoardModel`, which runs that initializer the first time and nothing after. A read
/// rather than a construction, because a class's constructor may do more than bind: the Pico 2's
/// raises the clock tree. A board whose package declares no class has nothing to bind, and arming it
/// reads the generated bindings' identity alone.
///
/// The pin and bus tables are string literals, which an AOT image keeps in flash and a program
/// decodes only when it asks for a pin or a bus; their layout is in the emitted comments.
pub fn emit_target_board_facts_csharp(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    board_class: Option<&str>,
    sources: &[String],
    regen: &str,
) -> Result<String, String> {
    let id = &resolved.board.board;
    let facts = target_board_facts(set, resolved)?;
    let arm = match board_class {
        Some(class) => format!(
            "        /// <summary>Binds the board's buses, and answers the board's wire identity: reading a\n        \
             /// static of the board's class runs its type initializer, which binds them the first time\n        \
             /// and does nothing after.</summary>\n        \
             internal static int Arm()\n        {{\n            \
             return global::Lamella.Boards.{vendor}.{class}.BoardModel;\n        }}\n",
            vendor = vendor_segment(&resolved.board.vendor),
        ),
        None => format!(
            "        /// <summary>Answers the board's wire identity, and binds nothing: this board's package\n        \
             /// declares no class that binds its buses.</summary>\n        \
             internal static int Arm()\n        {{\n            \
             return {bindings}.BOARD_MODEL;\n        }}\n",
            bindings = bindings_class(id),
        ),
    };
    let mut pin_units = Vec::new();
    for pin in &facts.pins {
        pin_units.push(pin.functions);
        for value in [pin.i2c_bus, pin.spi_bus, pin.pwm_chip, pin.pwm_channel, pin.adc_channel] {
            pin_units.push(stored(value)?);
        }
    }
    let labels: Vec<u32> = if facts.pins.iter().any(|pin| !pin.labels.is_empty()) {
        facts.pins.iter().map(|pin| pin.labels.join(" ")).collect::<Vec<_>>().join("\n").chars().map(u32::from).collect()
    } else {
        Vec::new()
    };
    let mut i2c_units = Vec::new();
    for bus in &facts.i2c {
        i2c_units.push(u32::try_from(bus.number).map_err(|_| format!("{id}: a negative I2C bus number"))?);
        i2c_units.push(stored(bus.sda)?);
        i2c_units.push(stored(bus.scl)?);
    }
    let mut spi_units = Vec::new();
    for bus in &facts.spi {
        spi_units.push(u32::try_from(bus.number).map_err(|_| format!("{id}: a negative SPI bus number"))?);
        spi_units.push(stored(bus.sck)?);
        spi_units.push(stored(bus.mosi)?);
        spi_units.push(stored(bus.miso)?);
        spi_units.push(u32::try_from(bus.selects.len()).map_err(|_| format!("{id}: too many chip selects"))?);
        for select in &bus.selects {
            spi_units.push(stored(Some(*select))?);
        }
        spi_units.extend(stored_wide(bus.min_hz)?);
        spi_units.extend(stored_wide(bus.max_hz)?);
    }
    let string_property = |summary: &str, name: &str, literal: &str| {
        format!(
            "        /// <summary>{summary}</summary>\n        internal static string {name}\n        {{\n            get {{ return {literal}; }}\n        }}\n"
        )
    };
    let int_property = |summary: &str, name: &str, value: i64| {
        format!(
            "        /// <summary>{summary}</summary>\n        internal static int {name}\n        {{\n            get {{ return {value}; }}\n        }}\n"
        )
    };
    let clock_summary = if facts.clock_hz == 0 {
        "The processor's clock frequency in hertz: 0, as the board's table states none under its default\n        /// plan, which TargetBoard.ClockFrequency refuses to answer."
    } else {
        "The processor's clock frequency in hertz under the board's default plan."
    };
    let mut members = String::new();
    members.push_str(&string_property("The board's maker, as the maker names itself.", "Maker", &format!("\"{}\"", facts.maker)));
    members.push('\n');
    members.push_str(&string_property("The board's product name, as its maker names it.", "Product", &format!("\"{}\"", facts.product)));
    members.push('\n');
    members.push_str(&string_property("The board's chip.", "Chip", &format!("\"{}\"", facts.chip)));
    members.push('\n');
    members.push_str(&int_property(clock_summary, "ClockFrequency", facts.clock_hz));
    members.push('\n');
    members.push_str(&int_property(
        "How many pins the pin table numbers, from 0.",
        "PinCount",
        i64::try_from(facts.pins.len()).map_err(|_| format!("{id}: too many pins"))?,
    ));
    members.push('\n');
    members.push_str(&string_property(
        "The pin table, by pin number: six chars a pin, its functions, then its I2C bus, SPI bus, PWM\n        /// chip, PWM channel and converter channel, each stored plus one, 0 for none.",
        "Pins",
        &csharp_char_table(&pin_units)?,
    ));
    members.push('\n');
    members.push_str(&string_property(
        "The label table, by pin number: a pin's labels separated by spaces, the pins separated by\n        /// line feeds.",
        "Labels",
        &csharp_char_table(&labels)?,
    ));
    members.push('\n');
    members.push_str(&string_property(
        "The I2C bus table: three chars a bus, its number, then its data and clock pins, each stored\n        /// plus one.",
        "I2cBuses",
        &csharp_char_table(&i2c_units)?,
    ));
    members.push('\n');
    members.push_str(&string_property(
        "The SPI bus table: each bus's number, its clock, out and in pins, its chip-select count and\n        /// each select's pin, every pin stored plus one, then its slowest and fastest rates, each two chars\n        /// of 15 bits, high first.",
        "SpiBuses",
        &csharp_char_table(&spi_units)?,
    ));
    members.push('\n');
    members.push_str(&pwm_line_members(set, resolved, &facts)?);
    Ok(format!(
        "// GENERATED by lamella-bsp-gen from {list} -- DO NOT EDIT.\n\
         // Regenerate: {regen}\n\
         //\n\
         // What Lamella.Hardware.TargetBoard answers on the {id}: its name, how it is armed, and its facts.\n\
         namespace Lamella.Generated\n\
         {{\n    \
         internal static class TargetBoardFacts\n    \
         {{\n        \
         /// <summary>The board's id, the name a build selects this board by.</summary>\n        \
         internal static string Name\n        {{\n            get {{ return \"{id}\"; }}\n        }}\n\n\
         {arm}\n\
         {members}    \
         }}\n\
         }}\n",
        list = sources.join(" + "),
    ))
}

/// One resolved uart-binding emission: the values the neutral binding contract names, derived
/// from (port block, instance row, pad rows, the plan, the carrier rate).
struct UartEmission {
    prefix: String,
    /// The raw role id (FACTS key + role-handle value in the Python emission).
    role: String,
    /// The bound instance id (a FACTS descriptive key).
    instance: String,
    sercom_base: i64,
    irq: i64,
    gclk_clkctrl_value: i64,
    apbc_mask: i64,
    /// The single PMUX byte the tx/rx pair shares, and the byte value that muxes BOTH of them --
    /// `Some` only when the two pins fall in the same PMUX element. A whole-byte store is correct
    /// there precisely because both nibbles belong to the pair being configured.
    ///
    /// `None` when the pins straddle two PMUX bytes, which is a real board shape rather than a
    /// hypothetical: the SAM HA1 Xplained Pro kits put their virtual COM port on PA27 and PA28,
    /// and PMUX[n] covers pins 2n and 2n+1, so those land in PMUX[13] and PMUX[14]. A consumer
    /// that needs to work on every board reads the per-pin fields below instead; this pair is
    /// kept because four hand-written board classes already consume it and it is the cheaper
    /// write where it applies.
    pmux_pair: Option<(i64, i64)>,
    /// Per-pin mux, emitted for EVERY board whether the pair is aligned or not: the PMUX byte's
    /// address, the nibble mask within it, and the value to OR in after masking. A read-modify-
    /// write through these is correct in both shapes, where the whole-byte `pmux_pair` store is
    /// correct only in one -- on a straddling pair it would clobber the neighbouring pin's nibble.
    pmux_tx: (i64, i64, i64),
    pmux_rx: (i64, i64, i64),
    pincfg_tx_reg: i64,
    pincfg_rx_reg: i64,
    txpo: i64,
    rxpo: i64,
    /// (const name suffix, divisor), one per carrier whose wire rides this binding, under THAT
    /// carrier's plan; empty when no carrier rides it.
    bauds: Vec<(String, i64)>,
}

/// The GCLK.CLKCTRL word that routes one peripheral's core clock from one generator on a samd21:
/// ID | GEN | CLKEN, each placed by the gclk block's own CLKCTRL fields. The ONE composition the
/// uart, i2c and spi arms share, so a rule added here reaches all three.
fn gclk_clkctrl_value(
    set: &FamilySet,
    board: &str,
    gclk_core_id: i64,
    generator: i64,
) -> Result<i64, String> {
    let gclk = set.block("gclk", "").ok_or_else(|| format!("{board}: no gclk block table"))?;
    let clkctrl = gclk.register("CLKCTRL").ok_or_else(|| format!("{board}: gclk has no CLKCTRL"))?;
    let shift = |field: &str| -> Result<u32, String> {
        clkctrl
            .fields
            .iter()
            .find(|f| f.name == field)
            .map(|f| f.lsb)
            .ok_or_else(|| format!("{board}: CLKCTRL has no {field} field"))
    };
    Ok(gclk_core_id << shift("ID")? | generator << shift("GEN")? | 1i64 << shift("CLKEN")?)
}

/// The GCLK peripheral channel that clocks one peripheral on a same54-shape part, as
/// `(register address, word)`. The channel is a REGISTER, addressed by the instance's channel
/// index: element `gclk_id` of the PCHCTRL array, strided by the register's own declared width
/// rather than a literal 4, so an array whose elements are not 32 bits cannot be silently
/// mis-strided. The word is GEN | CHEN: GEN selects the generator and CHEN is what actually starts
/// the clock -- composing without CHEN yields a register that reads back the right generator and a
/// peripheral that never ticks. The ONE composition the uart, i2c and adc arms share.
fn gclk_pchctrl(
    set: &FamilySet,
    board: &str,
    gclk_id: i64,
    generator: i64,
) -> Result<(i64, i64), String> {
    let gclk = set.block("gclk", "").ok_or_else(|| format!("{board}: no gclk block table"))?;
    let pchctrl =
        gclk.register("PCHCTRL0").ok_or_else(|| format!("{board}: gclk has no PCHCTRL0"))?;
    let gclk_base = set
        .instances
        .value("gclk", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'gclk'"))?;
    let pch_shift = |field: &str| -> Result<u32, String> {
        pchctrl
            .fields
            .iter()
            .find(|f| f.name == field)
            .map(|f| f.lsb)
            .ok_or_else(|| format!("{board}: PCHCTRL0 has no {field} field"))
    };
    let register = gclk_base + pchctrl.offset.value + gclk_id * i64::from(pchctrl.width / 8);
    let word = generator << pch_shift("GEN")? | 1i64 << pch_shift("CHEN")?;
    Ok((register, word))
}

/// The rate of `binding`'s generator under `plan`, refused when the plan states none. `which`
/// names the plan the way the refusal should -- a carrier's own "plan", or the board's "default
/// plan" -- because that is the table the author has to edit.
fn plan_gclk_hz(board: &str, plan: &Plan, which: &str, binding: &Binding) -> Result<i64, String> {
    plan.gclk_hz(binding.gclk_gen).ok_or_else(|| {
        format!(
            "{board}: {which} '{}' states no gclk{}_hz rate for binding '{}'",
            plan.name, binding.gclk_gen, binding.role
        )
    })
}

/// A block's `PRESCALER_DIV<n>` constants as a table of `(division, code)`, sorted by division.
///
/// The constants' NAMES carry the divisions -- read as a table, not as the power of two behind some
/// of them, because the timers' list skips 32 and 128 -- so a block states its prescaler once and
/// every reader takes the same rows: a resolver choosing a code when it generates, and the lookup a
/// block's layout answers with at run time.
///
/// A name whose suffix is not a positive whole number, written without a leading zero, is refused
/// rather than skipped: skipped, its code would answer 0 at run time, and a resolver would choose
/// among the rows that remained. So is a division named twice, whose code would depend on which row
/// a reader met first.
fn prescaler_divisions(block: &BlockTable) -> Result<Vec<(i64, i64)>, String> {
    let mut divisions: Vec<(i64, i64)> = Vec::new();
    for (name, value) in &block.constants {
        let Some(suffix) = name.strip_prefix("PRESCALER_DIV") else {
            continue;
        };
        let whole = !suffix.is_empty() && !suffix.starts_with('0') && suffix.bytes().all(|b| b.is_ascii_digit());
        let Some(division) = whole.then(|| suffix.parse::<i64>().ok()).flatten() else {
            return Err(format!(
                "block {}: constant {name} names no division -- the suffix of a PRESCALER_DIV<n> constant is the positive whole number the code divides by",
                block.block
            ));
        };
        divisions.push((division, value.value));
    }
    divisions.sort_unstable();
    if let Some(pair) = divisions.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(format!(
            "block {}: division {} is named twice, for PRESCALER codes {} and {}",
            block.block, pair[0].0, pair[0].1, pair[1].1
        ));
    }
    Ok(divisions)
}

/// The rows [`prescaler_divisions`] reads as `(code, division)`, ordered by code for a layout's
/// lookup, with a code named for two divisions refused: the lookup's answer would depend on row
/// order.
fn prescaler_lookup(block: &BlockTable) -> Result<Vec<(i64, i64)>, String> {
    let mut by_code: Vec<(i64, i64)> = prescaler_divisions(block)?.into_iter().map(|(d, c)| (c, d)).collect();
    by_code.sort_unstable();
    if let Some(pair) = by_code.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(format!(
            "block {}: PRESCALER code {} is named for two divisions, {} and {}",
            block.block, pair[0].0, pair[0].1, pair[1].1
        ));
    }
    Ok(by_code)
}

/// The PRESCALER code that runs an adc binding's converter as fast as its block permits, from the
/// binding's generic-clock rate under `plan`.
///
/// STATE-AND-VERIFY, as the rp2350 arm does for its clk_adc. The block states the limits -- the
/// generic clock's ceiling `gclk_adc_max_hz`, and the range `clk_adc_min_hz` to `clk_adc_max_hz` of
/// the prescaled converter clock -- and its `PRESCALER_DIV<n>` codes; the plan states the rate. A
/// board whose rate no code serves is refused here rather than converting out of specification at
/// run time, which a converter does without complaint: its results keep arriving. Every family
/// whose converter divides a generic clock this way calls this one function.
fn adc_prescaler(
    board: &str,
    binding: &Binding,
    plan: &Plan,
    adc: &BlockTable,
    core_clock_hz: i64,
) -> Result<i64, String> {
    let fact = |key: &str| -> Result<i64, String> {
        adc.facts
            .iter()
            .find(|(n, _)| n == key)
            .and_then(|(_, f)| match f {
                Fact::Int(int) => Some(int.value),
                Fact::Float(_) => None,
            })
            .ok_or_else(|| format!("{board}: the adc block states no integer fact '{key}'"))
    };
    let gclk_max = fact("gclk_adc_max_hz")?;
    if core_clock_hz > gclk_max {
        return Err(format!(
            "{board}: adc binding '{}' clocks the converter at {core_clock_hz} Hz under plan '{}', above the block's gclk_adc_max_hz {gclk_max}",
            binding.role, plan.name
        ));
    }
    let clk_min = fact("clk_adc_min_hz")?;
    let clk_max = fact("clk_adc_max_hz")?;
    let divisions = prescaler_divisions(adc)?;
    let Some(&(division, prescaler)) =
        divisions.iter().find(|(division, _)| core_clock_hz <= clk_max * division)
    else {
        return Err(format!(
            "{board}: adc binding '{}': no PRESCALER_DIV<n> constant of the adc block brings {core_clock_hz} Hz to clk_adc_max_hz {clk_max} or below",
            binding.role
        ));
    };
    if core_clock_hz < clk_min * division {
        return Err(format!(
            "{board}: adc binding '{}': {core_clock_hz} Hz divided by {division}, the least division under the ceiling, is below clk_adc_min_hz {clk_min}",
            binding.role
        ));
    }
    Ok(prescaler)
}

fn resolve_uart(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<UartEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let irq = instances.value(name, "irq").unwrap_or(-1);
    let gclk_id = instances
        .value(name, "gclk_core_id")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no gclk_core_id"))?;
    let apbc_bit = instances
        .value(name, "apbc_bit")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no apbc_bit"))?;

    if binding.gclk_gen < 0 {
        return Err(format!(
            "{board}: uart binding '{}' declares no gclk_gen (which generator its core clock rides under the default plan)",
            binding.role
        ));
    }
    let gclk_clkctrl_value = gclk_clkctrl_value(set, board, gclk_id, binding.gclk_gen)?;

    let tx = binding.pins.iter().find(|(s, _)| s == "tx").map(|(_, p)| p);
    let rx = binding.pins.iter().find(|(s, _)| s == "rx").map(|(_, p)| p);
    let (Some(tx), Some(rx)) = (tx, rx) else {
        return Err(format!("{board}: uart binding '{}' needs tx and rx pins", binding.role));
    };
    let (tx_port, tx_index) = split_pin(&tx.pin).ok_or_else(|| format!("{board}: bad pin {}", tx.pin))?;
    let (rx_port, rx_index) = split_pin(&rx.pin).ok_or_else(|| format!("{board}: bad pin {}", rx.pin))?;
    if tx_port != rx_port {
        return Err(format!(
            "{board}: uart binding '{}' pins {}/{} are in different PORT groups -- one group base cannot serve both, and no board has wanted this",
            binding.role, tx.pin, rx.pin
        ));
    }
    let group = format!("port{tx_port}");
    let group_base = instances
        .value(&group, "base")
        .ok_or_else(|| format!("{board}: no instance row for port group '{group}'"))?;
    let port = set.block("port", "").ok_or_else(|| format!("{board}: no port block table"))?;
    let pmux0 = port.register("PMUX0").ok_or_else(|| format!("{board}: port has no PMUX0"))?;
    let pincfg0 = port.register("PINCFG0").ok_or_else(|| format!("{board}: port has no PINCFG0"))?;
    let func = port
        .constant(&format!("FUNC_{}", binding.function.to_ascii_uppercase()))
        .ok_or_else(|| format!("{board}: port block has no FUNC_{} constant", binding.function))?;
    let pmux_of = |index: u32| -> (i64, i64, i64) {
        let reg = group_base + pmux0.offset.value + i64::from(index / 2);
        if index % 2 == 0 { (reg, 0x0F, func) } else { (reg, 0xF0, func << 4) }
    };
    let pmux_tx = pmux_of(tx_index);
    let pmux_rx = pmux_of(rx_index);
    let pmux_pair = (tx_index / 2 == rx_index / 2).then(|| (pmux_tx.0, (func << 4) | func));
    let pincfg_tx_reg = group_base + pincfg0.offset.value + i64::from(tx_index);
    let pincfg_rx_reg = group_base + pincfg0.offset.value + i64::from(rx_index);

    let txpo = match tx.pad {
        0 => 0,
        2 => 1,
        other => return Err(format!("{board}: TX on pad{other} has no USART TXPO encoding")),
    };
    let rxpo = rx.pad;
    if !(0..=3).contains(&rxpo) {
        return Err(format!("{board}: RX pad must be 0..3, got {rxpo}"));
    }

    let mut bauds = Vec::new();
    for (carrier, plan) in resolved.board.carrier_points(&binding.role) {
        let f = plan_gclk_hz(board, plan, "plan", binding)?;
        let rate = carrier.baud;
        let divisor = 65536 - (65536 * 16 * rate) / f;
        bauds.push((format!("BAUD_{rate}_{}", upper_snake(&plan.name)), divisor));
    }

    Ok(UartEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        sercom_base: base,
        irq,
        gclk_clkctrl_value,
        apbc_mask: 1i64 << apbc_bit,
        pmux_pair,
        pmux_tx,
        pmux_rx,
        pincfg_tx_reg,
        pincfg_rx_reg,
        txpo,
        rxpo,
        bauds,
    })
}

/// One resolved sercom-usart emission for the PCHCTRL clock architecture -- the SAM C21, L21,
/// L22, R30, L10/L11 and D5x/E5x shape, as opposed to the SAM D20/D21/DA1/HA1/R21 one.
///
/// The pin half is identical to [`UartEmission`]'s and the clock half is not, which is the whole
/// reason this is a separate arm rather than a flag on that one. Both architectures put the same
/// PORT block under the same PMUX/PINCFG offsets, so muxing a pad is the same act. What differs:
///
///   SYSCTRL families   one indexed GCLK.CLKCTRL register; the channel id is a FIELD in the word
///                      written, and the APB gate is always APBC.
///   PCHCTRL families   an ARRAY, PCHCTRL[m], addressed by the channel id; the value carries only
///                      the generator and the enable. The APB gate register is per-instance --
///                      the instance row states WHICH mask register as an offset from MCLK.
///
/// So the channel id moves from the value into the address, and the APB mask register stops being
/// a constant. Neither difference can be expressed by parameterising the other arm without making
/// both harder to read than two functions are.
struct PchctrlSercomUartEmission {
    prefix: String,
    /// The raw role id (FACTS key + role-handle value in the Python emission).
    role: String,
    /// The bound instance id (a FACTS descriptive key).
    instance: String,
    sercom_base: i64,
    irq: i64,
    /// The address of THIS peripheral's channel register, PCHCTRL[m], where m is the instance's
    /// generic-clock id. The id is in the ADDRESS here, not in the value.
    gclk_pchctrl_reg: i64,
    /// GEN | CHEN. CHEN is what starts the clock: composing without it yields a register that
    /// reads back the requested generator and a peripheral that never ticks.
    gclk_pchctrl_value: i64,
    /// The APB mask register that gates this instance, composed from the MCLK base and the
    /// per-instance offset the instance row states -- APBA, APBB, APBC and APBD are four different
    /// registers and which one gates a SERCOM is not derivable from the family.
    apb_mask_reg: i64,
    apb_mask: i64,
    /// Per-pin mux, always -- see [`UartEmission`]'s fields for why the whole-byte form is only
    /// offered when the pair shares a byte.
    pmux_pair: Option<(i64, i64)>,
    pmux_tx: (i64, i64, i64),
    pmux_rx: (i64, i64, i64),
    pincfg_tx_reg: i64,
    pincfg_rx_reg: i64,
    txpo: i64,
    rxpo: i64,
    /// (const name suffix, divisor), one per carrier whose wire rides this binding.
    bauds: Vec<(String, i64)>,
}

/// Resolves a `kind = "uart"` binding on a PCHCTRL-clocked SERCOM family.
///
/// The pin half is [`resolve_uart`]'s exactly, down to the per-pin PMUX nibbles; the clock half is
/// [`resolve_i2c_same54`]'s. Both halves read every number out of the strata, so a family joins
/// this arm by having its tables read rather than by being named here.
fn resolve_uart_pchctrl(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<PchctrlSercomUartEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let irq = instances.value(name, "irq").unwrap_or(-1);
    let gclk_id = instances
        .value(name, "gclk_core_id")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no gclk_core_id"))?;
    let apb_mask_offset = instances
        .value(name, "apb_mask_offset")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no apb_mask_offset"))?;
    let apb_bit = instances
        .value(name, "apb_bit")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no apb_bit"))?;

    if binding.gclk_gen < 0 {
        return Err(format!(
            "{board}: uart binding '{}' declares no gclk_gen (which generator its core clock rides under the default plan)",
            binding.role
        ));
    }

    let (gclk_pchctrl_reg, gclk_pchctrl_value) =
        gclk_pchctrl(set, board, gclk_id, binding.gclk_gen)?;

    let mclk_base = instances
        .value("mclk", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'mclk'"))?;

    let tx = binding.pins.iter().find(|(s, _)| s == "tx").map(|(_, p)| p);
    let rx = binding.pins.iter().find(|(s, _)| s == "rx").map(|(_, p)| p);
    let (Some(tx), Some(rx)) = (tx, rx) else {
        return Err(format!("{board}: uart binding '{}' needs tx and rx pins", binding.role));
    };
    let (tx_port, tx_index) = split_pin(&tx.pin).ok_or_else(|| format!("{board}: bad pin {}", tx.pin))?;
    let (rx_port, rx_index) = split_pin(&rx.pin).ok_or_else(|| format!("{board}: bad pin {}", rx.pin))?;
    if tx_port != rx_port {
        return Err(format!(
            "{board}: uart binding '{}' pins {}/{} are in different PORT groups -- one group base cannot serve both, and no board has wanted this",
            binding.role, tx.pin, rx.pin
        ));
    }
    let group = format!("port{tx_port}");
    let group_base = instances
        .value(&group, "base")
        .ok_or_else(|| format!("{board}: no instance row for port group '{group}'"))?;
    let port = set.block("port", "").ok_or_else(|| format!("{board}: no port block table"))?;
    let pmux0 = port.register("PMUX0").ok_or_else(|| format!("{board}: port has no PMUX0"))?;
    let pincfg0 = port.register("PINCFG0").ok_or_else(|| format!("{board}: port has no PINCFG0"))?;
    let func = port
        .constant(&format!("FUNC_{}", binding.function.to_ascii_uppercase()))
        .ok_or_else(|| format!("{board}: port block has no FUNC_{} constant", binding.function))?;
    let pmux_of = |index: u32| -> (i64, i64, i64) {
        let reg = group_base + pmux0.offset.value + i64::from(index / 2);
        if index % 2 == 0 { (reg, 0x0F, func) } else { (reg, 0xF0, func << 4) }
    };
    let pmux_tx = pmux_of(tx_index);
    let pmux_rx = pmux_of(rx_index);
    let pmux_pair = (tx_index / 2 == rx_index / 2).then(|| (pmux_tx.0, (func << 4) | func));

    let txpo = match tx.pad {
        0 => 0,
        2 => 1,
        other => return Err(format!("{board}: TX on pad{other} has no USART TXPO encoding")),
    };
    let rxpo = rx.pad;
    if !(0..=3).contains(&rxpo) {
        return Err(format!("{board}: RX pad must be 0..3, got {rxpo}"));
    }

    let mut bauds = Vec::new();
    for (carrier, plan) in resolved.board.carrier_points(&binding.role) {
        let f = plan_gclk_hz(board, plan, "plan", binding)?;
        let rate = carrier.baud;
        let divisor = 65536 - (65536 * 16 * rate) / f;
        bauds.push((format!("BAUD_{rate}_{}", upper_snake(&plan.name)), divisor));
    }

    Ok(PchctrlSercomUartEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        sercom_base: base,
        irq,
        gclk_pchctrl_reg,
        gclk_pchctrl_value,
        apb_mask_reg: mclk_base + apb_mask_offset,
        apb_mask: 1i64 << apb_bit,
        pmux_pair,
        pmux_tx,
        pmux_rx,
        pincfg_tx_reg: group_base + pincfg0.offset.value + i64::from(tx_index),
        pincfg_rx_reg: group_base + pincfg0.offset.value + i64::from(rx_index),
        txpo,
        rxpo,
        bauds,
    })
}

/// One resolved samd21 sercom-i2c binding emission (the SERCOM I2C-master shape): the sercom
/// base, the composed GCLK.CLKCTRL word, the APBC gate mask, the PMUX byte the SDA/SCL pair
/// shares plus each pin's PINCFG address, and the plan's core-clock RATE.
///
/// The rate, and NOT a divisor, is the emitted clock fact. An I2C bus speed is a runtime
/// `Configure` choice the caller makes (100 kHz, 400 kHz), so the BAUD register value is
/// derived on the device from this rate -- the same division of labor the pl022 spi arm uses
/// for SSPCLK. A divisor here would be a plan fact pretending to be a board one.
struct SercomI2cEmission {
    prefix: String,
    role: String,
    instance: String,
    sercom_base: i64,
    irq: i64,
    gclk_clkctrl_value: i64,
    apbc_mask: i64,
    pmux_reg: i64,
    pmux_pair: i64,
    pincfg_sda_reg: i64,
    pincfg_scl_reg: i64,
    core_clock_hz: i64,
}

/// Resolves a samd21 `kind = "i2c"` binding. Structurally the usart arm's twin -- same instance
/// records, same GCLK composition, same shared-PMUX-byte pin pair -- differing only in what the
/// SERCOM is being asked to be: no pad routing (I2C fixes SDA to pad0 and SCL to pad1, so there
/// is nothing for a board to choose) and a rate rather than a divisor.
fn resolve_i2c_samd21(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<SercomI2cEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let irq = instances.value(name, "irq").unwrap_or(-1);
    let gclk_id = instances
        .value(name, "gclk_core_id")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no gclk_core_id"))?;
    let apbc_bit = instances
        .value(name, "apbc_bit")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no apbc_bit"))?;

    if binding.gclk_gen < 0 {
        return Err(format!(
            "{board}: i2c binding '{}' declares no gclk_gen (which generator its core clock rides under the default plan)",
            binding.role
        ));
    }
    let gclk_clkctrl_value = gclk_clkctrl_value(set, board, gclk_id, binding.gclk_gen)?;

    let sda = binding.pins.iter().find(|(s, _)| s == "sda").map(|(_, p)| p);
    let scl = binding.pins.iter().find(|(s, _)| s == "scl").map(|(_, p)| p);
    let (Some(sda), Some(scl)) = (sda, scl) else {
        return Err(format!("{board}: i2c binding '{}' needs sda and scl pins", binding.role));
    };
    let (sda_port, sda_index) = split_pin(&sda.pin).ok_or_else(|| format!("{board}: bad pin {}", sda.pin))?;
    let (scl_port, scl_index) = split_pin(&scl.pin).ok_or_else(|| format!("{board}: bad pin {}", scl.pin))?;
    if sda_port != scl_port || sda_index / 2 != scl_index / 2 {
        return Err(format!(
            "{board}: i2c binding '{}' pins {}/{} do not share a PMUX byte -- per-pin nibble emission is the named growth path; refuse until a real board needs it",
            binding.role, sda.pin, scl.pin
        ));
    }
    let group = format!("port{sda_port}");
    let group_base = instances
        .value(&group, "base")
        .ok_or_else(|| format!("{board}: no instance row for port group '{group}'"))?;
    let port = set.block("port", "").ok_or_else(|| format!("{board}: no port block table"))?;
    let pmux0 = port.register("PMUX0").ok_or_else(|| format!("{board}: port has no PMUX0"))?;
    let pincfg0 = port.register("PINCFG0").ok_or_else(|| format!("{board}: port has no PINCFG0"))?;
    let func = port
        .constant(&format!("FUNC_{}", binding.function.to_ascii_uppercase()))
        .ok_or_else(|| format!("{board}: port block has no FUNC_{} constant", binding.function))?;

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let core_clock_hz = plan_gclk_hz(board, plan, "default plan", binding)?;

    Ok(SercomI2cEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        sercom_base: base,
        irq,
        gclk_clkctrl_value,
        apbc_mask: 1i64 << apbc_bit,
        pmux_reg: group_base + pmux0.offset.value + i64::from(sda_index / 2),
        pmux_pair: (func << 4) | func,
        pincfg_sda_reg: group_base + pincfg0.offset.value + i64::from(sda_index),
        pincfg_scl_reg: group_base + pincfg0.offset.value + i64::from(scl_index),
        core_clock_hz,
    })
}

/// One resolved SAM E54 `kind = "i2c"` binding. The samd21 arm's twin in everything the SERCOM
/// itself does, and its opposite in how the peripheral is CLOCKED -- which is why it is a separate
/// shape rather than a widened one:
///
///   A channel address, not a composed word. That family routes a core clock by composing one
///   CLKCTRL value -- id, generator and enable together -- into a single shared register. This one
///   has a register PER CHANNEL, so the channel index resolves to an ADDRESS here and the stored
///   value carries only the generator and the enable bit.
///
///   A mask register, not just a mask. That family gates every SERCOM from one APB mask. This one
///   spreads eight SERCOMs over THREE, so which register to write is a per-instance fact and a
///   descriptor carrying only a bit would name a register the driver had to guess.
///
/// Widening the samd21 struct to cover both would put four shipping boards behind a shape change
/// to serve one. This file already declines that trade four times over -- there are five i2c
/// emission shapes here because there are five ways to clock and mux an I2C master.
struct Same54SercomI2cEmission {
    prefix: String,
    role: String,
    instance: String,
    sercom_base: i64,
    irq: i64,
    gclk_pchctrl_reg: i64,
    gclk_pchctrl_value: i64,
    apb_mask_reg: i64,
    apb_mask: i64,
    pmux_reg: i64,
    pmux_pair: i64,
    pincfg_sda_reg: i64,
    pincfg_scl_reg: i64,
    core_clock_hz: i64,
}

/// Resolves a same54 `kind = "i2c"` binding. The pin half is the samd21 arm's exactly -- I2C fixes
/// SDA to pad0 and SCL to pad1, so there is no routing to choose, and an adjacent pin pair shares
/// one PMUX byte. The clock half is this family's own; see [`Same54SercomI2cEmission`].
fn resolve_i2c_same54(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<Same54SercomI2cEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let irq = instances.value(name, "irq").unwrap_or(-1);
    let gclk_id = instances
        .value(name, "gclk_core_id")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no gclk_core_id"))?;
    let apb_mask_offset = instances
        .value(name, "apb_mask_offset")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no apb_mask_offset"))?;
    let apb_bit = instances
        .value(name, "apb_bit")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no apb_bit"))?;

    if binding.gclk_gen < 0 {
        return Err(format!(
            "{board}: i2c binding '{}' declares no gclk_gen (which generator its core clock rides under the default plan)",
            binding.role
        ));
    }

    let (gclk_pchctrl_reg, gclk_pchctrl_value) =
        gclk_pchctrl(set, board, gclk_id, binding.gclk_gen)?;

    let mclk_base = instances
        .value("mclk", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'mclk'"))?;

    let sda = binding.pins.iter().find(|(s, _)| s == "sda").map(|(_, p)| p);
    let scl = binding.pins.iter().find(|(s, _)| s == "scl").map(|(_, p)| p);
    let (Some(sda), Some(scl)) = (sda, scl) else {
        return Err(format!("{board}: i2c binding '{}' needs sda and scl pins", binding.role));
    };
    let (sda_port, sda_index) =
        split_pin(&sda.pin).ok_or_else(|| format!("{board}: bad pin {}", sda.pin))?;
    let (scl_port, scl_index) =
        split_pin(&scl.pin).ok_or_else(|| format!("{board}: bad pin {}", scl.pin))?;
    if sda_port != scl_port || sda_index / 2 != scl_index / 2 {
        return Err(format!(
            "{board}: i2c binding '{}' pins {}/{} do not share a PMUX byte -- per-pin nibble emission is the named growth path; refuse until a real board needs it",
            binding.role, sda.pin, scl.pin
        ));
    }
    let group = format!("port{sda_port}");
    let group_base = instances
        .value(&group, "base")
        .ok_or_else(|| format!("{board}: no instance row for port group '{group}'"))?;
    let port = set.block("port", "").ok_or_else(|| format!("{board}: no port block table"))?;
    let pmux0 = port.register("PMUX0").ok_or_else(|| format!("{board}: port has no PMUX0"))?;
    let pincfg0 = port.register("PINCFG0").ok_or_else(|| format!("{board}: port has no PINCFG0"))?;
    let func = port
        .constant(&format!("FUNC_{}", binding.function.to_ascii_uppercase()))
        .ok_or_else(|| format!("{board}: port block has no FUNC_{} constant", binding.function))?;

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let core_clock_hz = plan_gclk_hz(board, plan, "default plan", binding)?;

    Ok(Same54SercomI2cEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        sercom_base: base,
        irq,
        gclk_pchctrl_reg,
        gclk_pchctrl_value,
        apb_mask_reg: mclk_base + apb_mask_offset,
        apb_mask: 1i64 << apb_bit,
        pmux_reg: group_base + pmux0.offset.value + i64::from(sda_index / 2),
        pmux_pair: (func << 4) | func,
        pincfg_sda_reg: group_base + pincfg0.offset.value + i64::from(sda_index),
        pincfg_scl_reg: group_base + pincfg0.offset.value + i64::from(scl_index),
        core_clock_hz,
    })
}

/// One resolved rp-family uart-binding emission (the PL011 shape): the
/// uart base, the combined reset-release mask (the binding's instance + both IO banks), the
/// per-pin IO_BANK0 CTRL addresses from the rp pin
/// derivation (GPIO<n>_CTRL = io_bank0 base + GPIO0_CTRL_OFF + GPIO_CTRL_STRIDE * n, both
/// factors read from the io-bank0 block), the funcsel, the plan's UART clock rate, and the
/// carrier rate's PL011 divisor pair.
struct RpUartEmission {
    prefix: String,
    role: String,
    instance: String,
    base: i64,
    reset_mask: i64,
    io_tx_ctrl: i64,
    io_rx_ctrl: i64,
    /// The per-pin PADS_BANK0 addresses as (tx, rx) -- the rp2350 delta (its pads reset
    /// ISOLATED, so each pin's pad register is part of the descriptor); None on the rp2040,
    /// whose pads are usable at reset and whose emission must not move (its gate anchors).
    pads: Option<(i64, i64)>,
    funcsel: i64,
    clk_peri_hz: i64,
    /// (`<rate>_<PLAN>` suffix, IBRD, FBRD), one per carrier whose wire rides this binding,
    /// under THAT carrier's plan; empty when no carrier rides it.
    bauds: Vec<(String, i64, i64)>,
}

/// The per-pin PADS_BANK0 register address (pads base + GPIO0 offset + GPIO_STRIDE * n) --
/// the rp-family pads derivation (stride 4 beside io's 8).
fn rp_pad_address(set: &FamilySet, board: &str, pin: &str) -> Result<i64, String> {
    let pads = set
        .block("pads-bank0", "")
        .ok_or_else(|| format!("{board}: no pads-bank0 block table"))?;
    let gpio0 = pads
        .register("GPIO0")
        .ok_or_else(|| format!("{board}: pads-bank0 has no GPIO0"))?;
    let stride = pads
        .constant("GPIO_STRIDE")
        .ok_or_else(|| format!("{board}: pads-bank0 has no GPIO_STRIDE constant"))?;
    let pads_base = set
        .instances
        .value("pads_bank0", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'pads_bank0'"))?;
    match split_pin(pin) {
        Some(('g', index)) => Ok(pads_base + gpio0.offset.value + stride * i64::from(index)),
        _ => Err(format!("{board}: '{pin}' is not a GP<n> pin (the rp-family spelling)")),
    }
}

fn resolve_uart_rp(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
    with_pads: bool,
) -> Result<RpUartEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let reset_bit = |row: &str| -> Result<i64, String> {
        instances
            .value(row, "reset_bit")
            .filter(|v| *v >= 0)
            .ok_or_else(|| format!("{board}: instance '{row}' has no reset_bit"))
    };
    let reset_mask =
        (1i64 << reset_bit(name)?) | (1i64 << reset_bit("io_bank0")?) | (1i64 << reset_bit("pads_bank0")?);

    let io = set.block("io-bank0", "").ok_or_else(|| format!("{board}: no io-bank0 block table"))?;
    let ctrl0 = io
        .register("GPIO0_CTRL")
        .ok_or_else(|| format!("{board}: io-bank0 has no GPIO0_CTRL"))?;
    let stride = io
        .constant("GPIO_CTRL_STRIDE")
        .ok_or_else(|| format!("{board}: io-bank0 has no GPIO_CTRL_STRIDE constant"))?;
    let io_base = instances
        .value("io_bank0", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'io_bank0'"))?;

    let tx = binding.pins.iter().find(|(s, _)| s == "tx").map(|(_, p)| p);
    let rx = binding.pins.iter().find(|(s, _)| s == "rx").map(|(_, p)| p);
    let (Some(tx), Some(rx)) = (tx, rx) else {
        return Err(format!("{board}: uart binding '{}' needs tx and rx pins", binding.role));
    };
    let pin_index = |pin: &str| -> Result<i64, String> {
        match split_pin(pin) {
            Some(('g', index)) => Ok(i64::from(index)),
            _ => Err(format!("{board}: '{pin}' is not a GP<n> pin (the rp-family spelling)")),
        }
    };
    let io_tx_ctrl = io_base + ctrl0.offset.value + stride * pin_index(&tx.pin)?;
    let io_rx_ctrl = io_base + ctrl0.offset.value + stride * pin_index(&rx.pin)?;
    let pads = if with_pads {
        Some((rp_pad_address(set, board, &tx.pin)?, rp_pad_address(set, board, &rx.pin)?))
    } else {
        None
    };

    let funcsel = binding
        .function
        .strip_prefix('F')
        .and_then(|d| d.parse::<i64>().ok())
        .ok_or_else(|| {
            format!("{board}: uart binding '{}' function '{}' is not F<digit>", binding.role, binding.function)
        })?;
    if let Some(expected) = io.constant("FUNCSEL_UART") {
        if expected != funcsel {
            return Err(format!(
                "{board}: uart binding '{}' funcsel {funcsel} disagrees with io-bank0 FUNCSEL_UART = {expected}",
                binding.role
            ));
        }
    }

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let clk_peri_hz = plan.rate("clk_peri_hz").ok_or_else(|| {
        format!("{board}: default plan '{}' states no clk_peri_hz rate", plan.name)
    })?;
    if plan.source == "xosc" {
        let xosc = plan
            .rate("xosc_hz")
            .ok_or_else(|| format!("{board}: plan '{}' (source xosc) states no xosc_hz", plan.name))?;
        if xosc != clk_peri_hz {
            return Err(format!(
                "{board}: plan '{}' states clk_peri_hz {clk_peri_hz} != xosc_hz {xosc} under source xosc",
                plan.name
            ));
        }
    }

    let mut bauds = Vec::new();
    for (carrier, carrier_plan) in resolved.board.carrier_points(&binding.role) {
        let clk = carrier_plan.rate("clk_peri_hz").ok_or_else(|| {
            format!("{board}: plan '{}' states no clk_peri_hz rate", carrier_plan.name)
        })?;
        let rate = carrier.baud;
        let div64 = (4 * clk + rate / 2) / rate;
        bauds.push((
            format!("{rate}_{}", upper_snake(&carrier_plan.name)),
            div64 >> 6,
            div64 & 0x3F,
        ));
    }

    Ok(RpUartEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        base,
        reset_mask,
        io_tx_ctrl,
        io_rx_ctrl,
        pads,
        funcsel,
        clk_peri_hz,
        bauds,
    })
}

/// One resolved pl022-spi binding emission (the rp2350 shape): the SSP
/// base, the combined reset-release mask (spi instance + both IO banks), per-signal IO CTRL +
/// PADS addresses from the rp pin derivations, the funcsel (verified against the io-bank0
/// function table), and the plan's SSPCLK rate (clk_peri, crystal-exact under source xosc --
/// the same state-and-verify as the uart arm). NO divisor pair: the PL022 rate is a runtime
/// Configure choice (CPSDVSR/SCR from SspclkHz), like the samd21 spi BAUD.
struct SpiPl022Emission {
    prefix: String,
    role: String,
    instance: String,
    base: i64,
    reset_mask: i64,
    /// Per signal, in (miso, cs, sck, mosi) order: (name, io_ctrl, pads). The chip select is here
    /// only when the binding names one.
    signals: Vec<(String, i64, i64)>,
    funcsel: i64,
    sspclk_hz: i64,
}

/// The rp-family reset-release mask for a bus binding: the instance's own reset bit plus
/// both IO banks.
fn rp_reset_mask(set: &FamilySet, board: &str, instance: &str) -> Result<i64, String> {
    let reset_bit = |row: &str| -> Result<i64, String> {
        set.instances
            .value(row, "reset_bit")
            .filter(|v| *v >= 0)
            .ok_or_else(|| format!("{board}: instance '{row}' has no reset_bit"))
    };
    Ok((1i64 << reset_bit(instance)?) | (1i64 << reset_bit("io_bank0")?) | (1i64 << reset_bit("pads_bank0")?))
}

/// The rp-family per-pin IO_BANK0 CTRL address (io base + GPIO0_CTRL offset + stride * n).
fn rp_io_ctrl_address(set: &FamilySet, board: &str, pin: &str) -> Result<i64, String> {
    let io = set.block("io-bank0", "").ok_or_else(|| format!("{board}: no io-bank0 block table"))?;
    let ctrl0 = io
        .register("GPIO0_CTRL")
        .ok_or_else(|| format!("{board}: io-bank0 has no GPIO0_CTRL"))?;
    let stride = io
        .constant("GPIO_CTRL_STRIDE")
        .ok_or_else(|| format!("{board}: io-bank0 has no GPIO_CTRL_STRIDE constant"))?;
    let io_base = set
        .instances
        .value("io_bank0", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'io_bank0'"))?;
    match split_pin(pin) {
        Some(('g', index)) => Ok(io_base + ctrl0.offset.value + stride * i64::from(index)),
        _ => Err(format!("{board}: '{pin}' is not a GP<n> pin (the rp-family spelling)")),
    }
}

/// The binding's F<k> function digit, verified against the io-bank0 function-table constant
/// when the block states one (two statements of one fact refuse on disagreement).
fn rp_funcsel(
    set: &FamilySet,
    board: &str,
    binding: &Binding,
    io_constant: &str,
) -> Result<i64, String> {
    let funcsel = binding
        .function
        .strip_prefix('F')
        .and_then(|d| d.parse::<i64>().ok())
        .ok_or_else(|| {
            format!(
                "{board}: {} binding '{}' function '{}' is not F<digit>",
                binding.kind, binding.role, binding.function
            )
        })?;
    let io = set.block("io-bank0", "").ok_or_else(|| format!("{board}: no io-bank0 block table"))?;
    if let Some(expected) = io.constant(io_constant) {
        if expected != funcsel {
            return Err(format!(
                "{board}: {} binding '{}' funcsel {funcsel} disagrees with io-bank0 {io_constant} = {expected}",
                binding.kind, binding.role
            ));
        }
    }
    Ok(funcsel)
}

/// The plan's crystal-exact clk_peri rate under source "xosc" (state-and-verify: clk_peri
/// rides the crystal directly on that route, so the two stated rates must agree).
fn rp_clk_peri_hz(resolved: &ResolvedBoard) -> Result<i64, String> {
    let board = &resolved.board.board;
    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let clk_peri_hz = plan.rate("clk_peri_hz").ok_or_else(|| {
        format!("{board}: default plan '{}' states no clk_peri_hz rate", plan.name)
    })?;
    if plan.source == "xosc" {
        let xosc = plan
            .rate("xosc_hz")
            .ok_or_else(|| format!("{board}: plan '{}' (source xosc) states no xosc_hz", plan.name))?;
        if xosc != clk_peri_hz {
            return Err(format!(
                "{board}: plan '{}' states clk_peri_hz {clk_peri_hz} != xosc_hz {xosc} under source xosc",
                plan.name
            ));
        }
    }
    Ok(clk_peri_hz)
}

fn resolve_spi_pl022(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<SpiPl022Emission, String> {
    let board = &resolved.board.board;
    let base = set
        .instances
        .value(&binding.instance, "base")
        .ok_or_else(|| format!("{board}: no base for {}", binding.instance))?;
    let reset_mask = rp_reset_mask(set, board, &binding.instance)?;

    let mut signals = Vec::new();
    for (signal, cell_signal) in [("miso", "rx"), ("cs", "ss_n"), ("sck", "sclk"), ("mosi", "tx")] {
        let Some(pin) = binding.pins.iter().find(|(s, _)| s == signal).map(|(_, p)| p) else {
            if signal == "cs" {
                continue;
            }
            return Err(format!("{board}: spi binding '{}' needs a {signal} pin", binding.role));
        };
        if pin.soft {
            return Err(format!(
                "{board}: spi binding '{}' marks {signal} soft -- the pl022 arm states every signal on a pin with the block's own function, the chip select included, and checks each against its cell",
                binding.role
            ));
        }
        let cell = set
            .pin_row(&pin.pin, &binding.function)?
            .ok_or_else(|| {
                format!(
                    "{board}: spi binding '{}' claims {} function {} but pins.toml has no such row",
                    binding.role, pin.pin, binding.function
                )
            })?;
        if cell.signal != cell_signal {
            return Err(format!(
                "{board}: spi binding '{}' routes {signal} to {}, but its pin-map cell is {}/{} (the pl022 {signal} pin must be the block's {cell_signal})",
                binding.role, pin.pin, cell.instance, cell.signal
            ));
        }
        signals.push((
            signal.to_string(),
            rp_io_ctrl_address(set, board, &pin.pin)?,
            rp_pad_address(set, board, &pin.pin)?,
        ));
    }

    Ok(SpiPl022Emission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        base,
        reset_mask,
        signals,
        funcsel: rp_funcsel(set, board, binding, "FUNCSEL_SPI")?,
        sspclk_hz: rp_clk_peri_hz(resolved)?,
    })
}

/// One resolved dw-i2c binding emission (the rp2350's Synopsys DW_apb_i2c): the block
/// base, the combined reset-release mask, the SDA/SCL IO CTRL + PADS
/// addresses, the funcsel (verified), and the plan's ic_clk rate -- which is clk_sys on this
/// chip (the clocking delta from its uart/spi siblings; no per-block mux exists to re-source
/// it). The SCL count formulas stay DRIVER math per the official pico-sdk driver.
struct DwI2cEmission {
    prefix: String,
    role: String,
    instance: String,
    base: i64,
    reset_mask: i64,
    io_sda_ctrl: i64,
    io_scl_ctrl: i64,
    pads_sda: i64,
    pads_scl: i64,
    funcsel: i64,
    ic_clk_hz: i64,
}

fn resolve_i2c_dw(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<DwI2cEmission, String> {
    let board = &resolved.board.board;
    let base = set
        .instances
        .value(&binding.instance, "base")
        .ok_or_else(|| format!("{board}: no base for {}", binding.instance))?;
    let signal = |signal_name: &str| -> Result<&PinRef, String> {
        binding
            .pins
            .iter()
            .find(|(s, _)| s == signal_name)
            .map(|(_, p)| p)
            .ok_or_else(|| {
                format!("{board}: i2c binding '{}' needs a {signal_name} pin", binding.role)
            })
    };
    let sda = signal("sda")?;
    let scl = signal("scl")?;
    for (pin, cell_signal) in [(sda, "sda"), (scl, "scl")] {
        let cell = set.pin_row(&pin.pin, &binding.function)?.ok_or_else(|| {
            format!(
                "{board}: i2c binding '{}' claims {} function {} but pins.toml has no such row",
                binding.role, pin.pin, binding.function
            )
        })?;
        if cell.signal != cell_signal {
            return Err(format!(
                "{board}: i2c binding '{}' routes {} to pin-map signal {}, expected {cell_signal}",
                binding.role, pin.pin, cell.signal
            ));
        }
    }

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let ic_clk_hz = plan.rate("clk_sys_hz").ok_or_else(|| {
        format!(
            "{board}: default plan '{}' states no clk_sys_hz rate (the dw-i2c ic_clk is clk_sys)",
            plan.name
        )
    })?;

    Ok(DwI2cEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        base,
        reset_mask: rp_reset_mask(set, board, &binding.instance)?,
        io_sda_ctrl: rp_io_ctrl_address(set, board, &sda.pin)?,
        io_scl_ctrl: rp_io_ctrl_address(set, board, &scl.pin)?,
        pads_sda: rp_pad_address(set, board, &sda.pin)?,
        pads_scl: rp_pad_address(set, board, &scl.pin)?,
        funcsel: rp_funcsel(set, board, binding, "FUNCSEL_I2C")?,
        ic_clk_hz,
    })
}

/// One resolved SAM E54 `kind = "adc"` binding. The rp arm binds a WHOLE CONVERTER and names no
/// pin, because that family's channels are fixed pads a driver selects by number at run time. This
/// one binds a PAD, because here a channel and a pad are a pairing the chip states per pin, and the
/// pad has to be handed to the analog function before the converter can see it.
///
/// And it carries a calibration address, which no other ADC role in this file does. This converter
/// does not work out of reset: three production values must be copied out of the NVM software
/// calibration area into CALIB "to allow conversion", in the manual's own words. So the descriptor
/// names WHERE to read them and WHERE that instance's three sit in the word -- the second is a
/// per-instance fact, because the two converters occupy different offsets of the same word.
struct Same54AdcEmission {
    prefix: String,
    role: String,
    instance: String,
    adc_base: i64,
    gclk_pchctrl_reg: i64,
    gclk_pchctrl_value: i64,
    /// The binding's generic-clock rate under the default plan.
    core_clock_hz: i64,
    /// The CTRLA.PRESCALER value that rate needs: the least division that brings CLK_ADC within
    /// the block's ceiling.
    prescaler: i64,
    apb_mask_reg: i64,
    apb_mask: i64,
    calib_reg: i64,
    nvm_calib_area: i64,
    nvm_calib_lsb: i64,
    pmux_reg: i64,
    pmux_mask: i64,
    pmux_value: i64,
    pincfg_reg: i64,
    muxpos: i64,
    reference_uv: i64,
}

/// Resolves a same54 `kind = "adc"` binding. The clock half is the i2c arm's; the pin half is not,
/// and the difference is worth stating: an I2C binding muxes a PAIR of adjacent pads and can write
/// both nibbles of one PMUX byte, while this binds ONE pad and must leave its neighbour's nibble
/// alone -- so the descriptor carries a mask and a value for a read-modify-write rather than a byte.
fn resolve_adc_same54(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<Same54AdcEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let gclk_id = instances
        .value(name, "gclk_core_id")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no gclk_core_id"))?;
    let apb_mask_offset = instances
        .value(name, "apb_mask_offset")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no apb_mask_offset"))?;
    let apb_bit = instances
        .value(name, "apb_bit")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no apb_bit"))?;
    let nvm_calib_lsb = instances
        .value(name, "nvm_calib_lsb")
        .filter(|v| *v >= 0)
        .ok_or_else(|| {
            format!(
                "{board}: instance {name} states no nvm_calib_lsb, and this converter does not \
                 convert until its production calibration is loaded -- the row must say where that \
                 instance's values sit in the NVM word"
            )
        })?;

    if binding.gclk_gen < 0 {
        return Err(format!(
            "{board}: adc binding '{}' declares no gclk_gen (which generator its core clock rides under the default plan)",
            binding.role
        ));
    }
    if binding.reference_uv <= 0 {
        return Err(format!(
            "{board}: adc binding '{}' states no reference_uv -- a count means nothing without the reference it is a fraction of",
            binding.role
        ));
    }

    let (gclk_pchctrl_reg, gclk_pchctrl_value) =
        gclk_pchctrl(set, board, gclk_id, binding.gclk_gen)?;

    let mclk_base = instances
        .value("mclk", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'mclk'"))?;

    let adc = set.block("adc", "").ok_or_else(|| format!("{board}: no adc block table"))?;
    let calib = adc.register("CALIB").ok_or_else(|| format!("{board}: adc has no CALIB"))?;
    let nvm_calib_area = adc
        .constant("NVM_CALIBRATION_AREA")
        .ok_or_else(|| format!("{board}: adc block has no NVM_CALIBRATION_AREA constant"))?;

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let core_clock_hz = plan_gclk_hz(board, plan, "default plan", binding)?;
    let prescaler = adc_prescaler(board, binding, plan, adc, core_clock_hz)?;

    let ain = binding.pins.iter().find(|(s, _)| s == "ain").map(|(_, p)| p);
    let Some(ain) = ain else {
        return Err(format!("{board}: adc binding '{}' needs an `ain` pin", binding.role));
    };
    let (port, index) =
        split_pin(&ain.pin).ok_or_else(|| format!("{board}: bad pin {}", ain.pin))?;

    let cell = set.pin_row_for(&ain.pin, &binding.function, &binding.instance).ok_or_else(|| {
        format!(
            "{board}: adc binding '{}' claims {} function {} for {} but pins.toml has no such row",
            binding.role, ain.pin, binding.function, binding.instance
        )
    })?;
    let muxpos = cell
        .signal
        .strip_prefix("ain")
        .and_then(|rest| rest.parse::<i64>().ok())
        .ok_or_else(|| {
            format!(
                "{board}: adc binding '{}' routes {} to pin-map signal '{}', which does not name an \
                 analog input -- an adc cell reads `ain<N>` and the N is the converter's channel",
                binding.role, ain.pin, cell.signal
            )
        })?;

    let group = format!("port{port}");
    let group_base = instances
        .value(&group, "base")
        .ok_or_else(|| format!("{board}: no instance row for port group '{group}'"))?;
    let port_block = set.block("port", "").ok_or_else(|| format!("{board}: no port block table"))?;
    let pmux0 = port_block.register("PMUX0").ok_or_else(|| format!("{board}: port has no PMUX0"))?;
    let pincfg0 =
        port_block.register("PINCFG0").ok_or_else(|| format!("{board}: port has no PINCFG0"))?;
    let func = port_block
        .constant(&format!("FUNC_{}", binding.function.to_ascii_uppercase()))
        .ok_or_else(|| format!("{board}: port block has no FUNC_{} constant", binding.function))?;
    let odd = i64::from(index % 2 == 1);
    let shift = odd * 4;

    Ok(Same54AdcEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        adc_base: base,
        gclk_pchctrl_reg,
        gclk_pchctrl_value,
        core_clock_hz,
        prescaler,
        apb_mask_reg: mclk_base + apb_mask_offset,
        apb_mask: 1i64 << apb_bit,
        calib_reg: base + calib.offset.value,
        nvm_calib_area,
        nvm_calib_lsb,
        pmux_reg: group_base + pmux0.offset.value + i64::from(index / 2),
        pmux_mask: 0xF << shift,
        pmux_value: func << shift,
        pincfg_reg: group_base + pincfg0.offset.value + i64::from(index),
        muxpos,
        reference_uv: binding.reference_uv,
    })
}

/// One resolved rp `kind = "adc"` binding: the converter base, its reset-release mask (the ADC
/// releases alone: its inputs are analog pads, with no IO-bank route), the board's reference rail
/// in microvolts, and the channel map of the board's own part's package.
///
/// The map is the package's, so it rides the binding. The adc block states one map per package and
/// the part row names its package, so each board emits the map its chip has, with the channels
/// whose pad the board gives to something else marked as reserved. The calibration records stay
/// chip truth in the adc block's layout, and the plan's clk_adc rate is verified against the rate
/// the block requires.
struct RpAdcEmission {
    prefix: String,
    role: String,
    instance: String,
    base: i64,
    reset_mask: i64,
    reference_uv: i64,
    /// The channel map of the board's own part's package, in AINSEL order.
    channels: Vec<RpAdcChannel>,
    /// The temperature sensor's channel in that map.
    temperature_channel: i64,
    /// Bit n set: channel n's pad belongs to another line or binding of the board.
    reserved_mask: i64,
}

/// One channel of an rp adc binding's map.
struct RpAdcChannel {
    index: i64,
    /// The mux source as the adc block names it (`GPIO26`, `temperature_sensor`).
    source: String,
    /// The GPIO a pin-fed channel reads.
    pin: Option<i64>,
    /// What owns the channel's pad, when something else on the board does: `line 'psram-cs'`.
    reserved_by: Option<String>,
    /// The twin of the channel's own line: its GPIO, IO_BANK0 CTRL and PADS_BANK0 registers.
    twin: Option<(i64, i64, i64)>,
}

fn resolve_adc_rp(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<RpAdcEmission, String> {
    let board = &resolved.board.board;
    let base = set
        .instances
        .value(&binding.instance, "base")
        .ok_or_else(|| format!("{board}: no base for {}", binding.instance))?;
    let reset_bit = set
        .instances
        .value(&binding.instance, "reset_bit")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance '{}' has no reset_bit", binding.instance))?;
    if binding.reference_uv <= 0 {
        return Err(format!(
            "{board}: adc binding '{}' states no reference_uv -- the reference rail is BOARD truth",
            binding.role
        ));
    }
    let adc_block = set
        .block(&binding.instance, "")
        .or_else(|| set.block("adc", ""))
        .ok_or_else(|| format!("{board}: no adc block table"))?;
    let required = adc_block
        .facts
        .iter()
        .find(|(n, _)| n == "clk_adc_hz")
        .and_then(|(_, f)| match f {
            Fact::Int(int) => Some(int.value),
            Fact::Float(_) => None,
        });
    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    if let Some(required) = required {
        let stated = plan.rate("clk_adc_hz").ok_or_else(|| {
            format!(
                "{board}: default plan '{}' states no clk_adc_hz rate (the adc block requires {required})",
                plan.name
            )
        })?;
        if stated != required {
            return Err(format!(
                "{board}: plan '{}' states clk_adc_hz {stated} but the adc block requires {required} (state-and-verify)",
                plan.name
            ));
        }
    }
    let (channels, temperature_channel) = rp_adc_channels(set, resolved, &adc_block.channels)?;
    let reserved_mask = channels
        .iter()
        .filter(|channel| channel.reserved_by.is_some())
        .fold(0i64, |mask, channel| mask | (1i64 << channel.index));
    Ok(RpAdcEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        base,
        reset_mask: 1i64 << reset_bit,
        reference_uv: binding.reference_uv,
        channels,
        temperature_channel,
        reserved_mask,
    })
}

/// The channel map of `resolved`'s own part's package, from the adc block's `[[channels]]` rows,
/// and the temperature sensor's channel in it.
///
/// The rows are the package's, and they must be whole. AINSEL selects channels 0 to count - 1, so the
/// package's rows are those indexes, each once, which is what lets a driver take the count as the
/// range. Each source is a GPIO or the temperature sensor, which must be there, and a GPIO is a pad
/// the part bonds.
///
/// A channel whose pad the board gives to something else is reserved, and names what has it: a line
/// wired to the pad (`line 'cyw43439-clk'`), a binding that routes it (`binding 'uart1'`), or the
/// part's own reservation. The one line that does not reserve its pad is the channel's own: a
/// device row on the pad that names a twin: another pad, which the board ties to the same net. That
/// channel stays open, and carries the twin, which needs the same analog setup when the channel
/// opens because a pull or a driven output on it loads the reading. A twin row names the channel's
/// pad as its pin; a row the other way round is refused, since the channel it reaches would have
/// no owner and no twin.
fn rp_adc_channels(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    rows: &[crate::Channel],
) -> Result<(Vec<RpAdcChannel>, i64), String> {
    let board = &resolved.board.board;
    let part = set
        .parts
        .rows
        .iter()
        .find(|row| row.part == resolved.part)
        .ok_or_else(|| format!("{board}: part '{}' is not in parts.toml", resolved.part))?;
    let package = &part.package;
    let mut rows: Vec<&crate::Channel> = rows.iter().filter(|row| row.package == *package).collect();
    if rows.is_empty() {
        return Err(format!(
            "{board}: the adc block states no channel row for package '{package}', part {}'s -- each [[channels]] row names the package it holds for",
            part.part
        ));
    }
    rows.sort_by_key(|row| row.index);
    for (position, row) in rows.iter().enumerate() {
        if let Some(other) = rows[..position].iter().find(|other| other.index == row.index) {
            return Err(format!(
                "{board}: the adc block's package '{package}' map names channel {} twice, for {} and {}",
                row.index, other.source, row.source
            ));
        }
        if let Some(other) = rows[..position].iter().find(|other| other.source == row.source) {
            return Err(format!(
                "{board}: the adc block's package '{package}' map names {} twice, as channels {} and {}",
                row.source, other.index, row.index
            ));
        }
    }
    let count = rows.len();
    if let Some(missing) = (0..count).find(|index| !rows.iter().any(|row| row.index == *index as i64)) {
        return Err(format!(
            "{board}: the adc block's package '{package}' map has {count} rows but no channel {missing} -- AINSEL selects channels 0 to {}, so the map runs without gaps",
            count - 1
        ));
    }
    let temperature_channel = rows
        .iter()
        .find(|row| row.source == "temperature_sensor")
        .map(|row| row.index)
        .ok_or_else(|| format!("{board}: the adc block's package '{package}' map has no temperature_sensor row"))?;

    let lines: Vec<&ControlPin> = resolved.board.devices.iter().chain(resolved.module_pins.iter()).collect();
    let mut channels = Vec::with_capacity(count);
    for row in rows {
        let mut channel =
            RpAdcChannel { index: row.index, source: row.source.clone(), pin: None, reserved_by: None, twin: None };
        if row.source == "temperature_sensor" {
            channels.push(channel);
            continue;
        }
        let Some(('g', gpio)) = split_pin(&row.source).filter(|_| row.source.starts_with("GPIO")) else {
            return Err(format!(
                "{board}: the adc block's package '{package}' map reads '{}' on channel {} -- a source is a GPIO<n> pad or temperature_sensor",
                row.source, row.index
            ));
        };
        let pad = format!("GP{gpio}");
        if !part.has_pin(&pad) {
            return Err(format!(
                "{board}: the adc block's package '{package}' map reads {pad} on channel {}, which is not in part {}'s pin list",
                row.index, part.part
            ));
        }
        channel.pin = Some(i64::from(gpio));
        if let Some(line) = lines.iter().find(|line| line.twin == pad) {
            return Err(format!(
                "{board}: channel {}'s pad {pad} is the twin of device '{}' (pin {}) -- a twin row names the channel's own pad as its pin, and the other pad as its twin",
                row.index, line.name, line.pin
            ));
        }
        if let Some(line) = lines.iter().find(|line| line.pin == pad) {
            if line.twin.is_empty() {
                channel.reserved_by = Some(format!("line '{}'", line.name));
            } else {
                let Some(('g', twin)) = split_pin(&line.twin) else {
                    return Err(format!("{board}: device '{}' names twin '{}', which is not a GP<n> pin", line.name, line.twin));
                };
                channel.twin = Some((
                    i64::from(twin),
                    rp_io_ctrl_address(set, board, &line.twin)?,
                    rp_pad_address(set, board, &line.twin)?,
                ));
            }
        }
        if let Some(binding) = resolved.bindings.iter().find(|binding| binding.pins.iter().any(|(_, pin)| pin.pin == pad)) {
            channel.reserved_by = Some(format!("binding '{}'", binding.role));
        }
        if let Some(owner) = part.reserved_by(&pad) {
            channel.reserved_by = Some(format!("part {} ({owner})", part.part));
        }
        channels.push(channel);
    }
    Ok((channels, temperature_channel))
}

/// The rp adc channel that digitizes `pad` on `resolved`'s board -- the channel whose own pad it is,
/// or whose twin it is -- and what owns that channel's pad when something else on the board does.
/// `None` when no channel of the part's package reads the pad.
///
/// The map is the one the adc binding emits from, so a composition asking which channel serves a
/// header position gets the answer the board's converter will act on.
pub fn rp_adc_channel_for_pad(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    pad: &str,
) -> Result<Option<(i64, Option<String>)>, String> {
    let board = &resolved.board.board;
    let block = set.block("adc", "").ok_or_else(|| format!("{board}: the {} family has no adc block", set.family))?;
    let Some(('g', gpio)) = split_pin(pad) else {
        return Err(format!("{board}: '{pad}' is not a GP<n> pad"));
    };
    let gpio = i64::from(gpio);
    let (channels, _) = rp_adc_channels(set, resolved, &block.channels)?;
    Ok(channels
        .into_iter()
        .find(|channel| channel.pin == Some(gpio) || channel.twin.map(|(twin, _, _)| twin) == Some(gpio))
        .map(|channel| (channel.index, channel.reserved_by)))
}

/// The channel map of an rp adc binding as every language emits it, from ONE derivation: the typed
/// emitters render each row with their own types, and the Python dict takes each name without the
/// binding's prefix, lowercased (`ADC_CHANNEL0_PIN` is "channel0_pin"). A count, the temperature
/// sensor's channel and the reserved mask, then per pin-fed channel its GPIO, the channel named by
/// its source, what owns it when something does, and its twin's GPIO, IO_BANK0 CTRL and
/// PADS_BANK0 registers when it has one.
fn rp_adc_channel_rows(adc: &RpAdcEmission) -> Vec<Row> {
    let p = &adc.prefix;
    let mut rows = vec![
        Row::Uint(format!("{p}_CHANNEL_COUNT"), adc.channels.len().to_string()),
        Row::Uint(format!("{p}_TEMPERATURE_CHANNEL"), adc.temperature_channel.to_string()),
        Row::Uint(format!("{p}_RESERVED_CHANNELS"), format!("0x{:X}", adc.reserved_mask)),
    ];
    for channel in &adc.channels {
        let Some(pin) = channel.pin else { continue };
        let i = channel.index;
        rows.push(Row::Uint(format!("{p}_CHANNEL{i}_PIN"), pin.to_string()));
        rows.push(Row::Uint(format!("{p}_{}_CHANNEL", upper_snake(&channel.source)), i.to_string()));
        if let Some(owner) = &channel.reserved_by {
            rows.push(Row::Str(format!("{p}_CHANNEL{i}_RESERVED_BY"), owner.clone()));
        }
        if let Some((twin, io_ctrl, pads)) = channel.twin {
            rows.push(Row::Uint(format!("{p}_CHANNEL{i}_TWIN_PIN"), twin.to_string()));
            rows.push(Row::Uint(format!("{p}_CHANNEL{i}_TWIN_IO_CTRL"), format!("0x{io_ctrl:X}")));
            rows.push(Row::Uint(format!("{p}_CHANNEL{i}_TWIN_PADS"), format!("0x{pads:X}")));
        }
    }
    rows
}

/// One resolved samd21 `kind = "adc"` binding: the converter, clocked under the default plan, and
/// every analog pad the board wires to it.
struct Samd21AdcEmission {
    prefix: String,
    role: String,
    instance: String,
    base: i64,
    irq: i64,
    apbc_mask: i64,
    gclk_clkctrl_value: i64,
    core_clock_hz: i64,
    /// The CTRLB.PRESCALER value this binding's core clock needs: the smallest division that
    /// brings CLK_ADC within the block's ceiling.
    prescaler: i64,
    /// The PMUX nibble value of the binding's function letter, the analog column.
    pmux_func: i64,
    reference_uv: i64,
    /// One per wired pad, in the binding's order.
    pads: Vec<Samd21AdcPad>,
}

/// One analog pad a samd21 adc binding wires: the board's name for it, the converter channel it is,
/// and where its multiplexer nibble and pin configuration are. Named fields, because three byte
/// addresses in a row are a transposition no single board's anchors can see.
struct Samd21AdcPad {
    /// The binding's signal name for the pad (`ext1_pin3`).
    name: String,
    /// The pin map's `ain<N>`: the INPUTCTRL.MUXPOS code that selects the pad.
    channel: i64,
    /// The PORT PMUX byte covering the pad.
    pmux_reg: i64,
    /// The pad's nibble within that byte: 0 for an even pad, 4 for an odd one.
    pmux_shift: i64,
    /// The PORT PINCFG byte of the pad.
    pincfg_reg: i64,
}

/// Resolves a samd21 `kind = "adc"` binding: ONE converter, and every analog pad the board wired
/// to it, where the same54 arm resolves one pad per binding.
///
/// The difference is the driver behind each. The same54 one offers its single pad as channel 0.
/// This one numbers its channels by the multiplexer's own codes, so the internal inputs -- the
/// bandgap and the two scaled supplies -- sit under one controller beside the pads, and a board
/// states the pads it wired in one place. Each is named by the board, as a signal of the binding,
/// and its channel is read off the pin map rather than restated.
fn resolve_adc_samd21(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<Samd21AdcEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let irq = instances.value(name, "irq").unwrap_or(-1);
    let gclk_core_id = instances
        .value(name, "gclk_core_id")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no gclk_core_id"))?;
    let apbc_bit = instances
        .value(name, "apbc_bit")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no apbc_bit"))?;
    if binding.gclk_gen < 0 {
        return Err(format!(
            "{board}: adc binding '{}' declares no gclk_gen (which generator its core clock rides under the default plan)",
            binding.role
        ));
    }
    if binding.reference_uv <= 0 {
        return Err(format!(
            "{board}: adc binding '{}' states no reference_uv -- a count means nothing without the reference it is a fraction of",
            binding.role
        ));
    }

    let adc = set.block("adc", "").ok_or_else(|| format!("{board}: no adc block table"))?;

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let gclk_clkctrl_value = gclk_clkctrl_value(set, board, gclk_core_id, binding.gclk_gen)?;
    let core_clock_hz = plan_gclk_hz(board, plan, "default plan", binding)?;
    let prescaler = adc_prescaler(board, binding, plan, adc, core_clock_hz)?;

    let port = set.block("port", "").ok_or_else(|| format!("{board}: no port block table"))?;
    let pmux0 = port.register("PMUX0").ok_or_else(|| format!("{board}: port has no PMUX0"))?;
    let pincfg0 = port.register("PINCFG0").ok_or_else(|| format!("{board}: port has no PINCFG0"))?;
    let pmux_func = port
        .constant(&format!("FUNC_{}", binding.function.to_ascii_uppercase()))
        .ok_or_else(|| format!("{board}: port block has no FUNC_{} constant", binding.function))?;

    let mut pads: Vec<Samd21AdcPad> = Vec::new();
    for (label, pin) in &binding.pins {
        if pin.soft {
            return Err(format!(
                "{board}: adc binding '{}' marks pad '{label}' ({}) soft -- an analog input reaches the converter through its multiplexer, never as a GPIO",
                binding.role, pin.pin
            ));
        }
        let cell = set.pin_row_for(&pin.pin, &binding.function, &binding.instance).ok_or_else(|| {
            format!(
                "{board}: adc binding '{}' claims {} function {} for {} but pins.toml has no such row",
                binding.role, pin.pin, binding.function, binding.instance
            )
        })?;
        let channel = cell
            .signal
            .strip_prefix("ain")
            .and_then(|rest| rest.parse::<i64>().ok())
            .ok_or_else(|| {
                format!(
                    "{board}: adc binding '{}' routes {} to pin-map signal '{}', which does not name an \
                     analog input -- an adc cell reads `ain<N>` and the N is the converter's channel",
                    binding.role, pin.pin, cell.signal
                )
            })?;
        if !adc.channels.iter().any(|c| c.index == channel) {
            return Err(format!(
                "{board}: adc binding '{}' wires {} as ain{channel}, but the adc block has no channel row {channel}",
                binding.role, pin.pin
            ));
        }
        if let Some(other) = pads.iter().find(|pad| pad.channel == channel) {
            return Err(format!(
                "{board}: adc binding '{}' wires channel {channel} twice, as '{}' and as '{label}'",
                binding.role, other.name
            ));
        }
        let (port_letter, index) =
            split_pin(&pin.pin).ok_or_else(|| format!("{board}: bad pin {}", pin.pin))?;
        let group = format!("port{port_letter}");
        let group_base = instances
            .value(&group, "base")
            .ok_or_else(|| format!("{board}: no instance row for port group '{group}'"))?;
        pads.push(Samd21AdcPad {
            name: label.clone(),
            channel,
            pmux_reg: group_base + pmux0.offset.value + i64::from(index / 2),
            pmux_shift: i64::from(index % 2) * 4,
            pincfg_reg: group_base + pincfg0.offset.value + i64::from(index),
        });
    }

    Ok(Samd21AdcEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        base,
        irq,
        apbc_mask: 1i64 << apbc_bit,
        gclk_clkctrl_value,
        core_clock_hz,
        prescaler,
        pmux_func,
        reference_uv: binding.reference_uv,
        pads,
    })
}

/// One resolved samd21 `kind = "pwm"` binding: a TC or TCC counter clocked under the default plan,
/// and each waveform output the board wires to it.
struct Samd21PwmEmission {
    prefix: String,
    role: String,
    instance: String,
    base: i64,
    irq: i64,
    apbc_mask: i64,
    gclk_clkctrl_value: i64,
    core_clock_hz: i64,
    /// The counter's size in bits: a TCC's from its instance row, a TC's from its mode's block.
    counter_bits: i64,
    /// The PMUX nibble value of the binding's function letter, the timers' column.
    pmux_func: i64,
    /// One per wired output, in the binding's order.
    outputs: Vec<Samd21PwmOutput>,
}

/// One waveform output a samd21 pwm binding wires: the binding's name for it, `wo<n>` for WO[n], the
/// compare channel that drives it, and where its multiplexer nibble and pin configuration are.
struct Samd21PwmOutput {
    /// The binding's signal name for the output (`wo0`).
    name: String,
    /// The compare channel whose CCx sets the output's duty.
    cc: i64,
    /// The PORT PMUX byte covering the pad.
    pmux_reg: i64,
    /// The pad's nibble within that byte: 0 for an even pad, 4 for an odd one.
    pmux_shift: i64,
    /// The PORT PINCFG byte of the pad.
    pincfg_reg: i64,
}

/// Resolves a samd21 `kind = "pwm"` binding: one counter, a TC in its 8-bit mode or a TCC, and the
/// waveform outputs the board wires to it, each named by the binding as `wo<n>` for WO[n].
///
/// The instance row states what the counter has -- its outputs, its compare channels, a TCC's counter
/// size and its generic clock's ceiling -- so each refusal reads the row rather than a list kept here.
/// A TC runs in its 8-bit mode, the `tc` block's `count8` table, where PER sets the period and both
/// outputs carry a duty; a TCC runs single-slope PWM, where PER sets it too.
fn resolve_pwm_samd21(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<Samd21PwmEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let row = instances
        .row(name)
        .ok_or_else(|| format!("{board}: pwm binding '{}' names instance '{name}', which is not placed", binding.role))?;
    let block = match row.block.as_str() {
        "tc" => set
            .block("tc", "count8")
            .ok_or_else(|| format!("{board}: no tc block table in count8 mode"))?,
        "tcc" => set.block("tcc", "").ok_or_else(|| format!("{board}: no tcc block table"))?,
        other => {
            return Err(format!(
                "{board}: pwm binding '{}' names instance '{name}', a {other} block -- a samd21 pwm counter is a tc or a tcc",
                binding.role
            ));
        }
    };
    if binding.slice >= 0 {
        return Err(format!(
            "{board}: pwm binding '{}' states slice {} -- a samd21 pwm binding names its counter by instance, and has no slice",
            binding.role, binding.slice
        ));
    }
    let stated = |key: &str| -> Result<i64, String> {
        instances
            .value(name, key)
            .filter(|v| *v >= 0)
            .ok_or_else(|| format!("{board}: instance {name} states no {key}"))
    };
    let base = stated("base")?;
    let irq = instances.value(name, "irq").unwrap_or(-1);
    let gclk_core_id = stated("gclk_core_id")?;
    let apbc_bit = stated("apbc_bit")?;
    let wo_count = stated("wo_count")?;
    let cc_count = stated("cc_count")?;
    let gclk_max_hz = stated("gclk_max_hz")?;
    let row_bits = instances.value(name, "counter_bits").filter(|v| *v >= 0);
    let block_bits = block.facts.iter().find(|(n, _)| n == "counter_bits").and_then(|(_, f)| match f {
        Fact::Int(int) => Some(int.value),
        Fact::Float(_) => None,
    });
    let counter_bits = match (row_bits, block_bits) {
        (Some(bits), None) | (None, Some(bits)) => bits,
        (Some(_), Some(_)) => {
            return Err(format!(
                "{board}: {name}'s counter size is stated twice, by its instance row and by its mode's block -- a TCC's is its row's, a TC's its mode's"
            ));
        }
        (None, None) => {
            return Err(format!(
                "{board}: {name} states no counter size -- a TCC's is its instance row's counter_bits, a TC's its mode's block fact"
            ));
        }
    };
    if binding.gclk_gen < 0 {
        return Err(format!(
            "{board}: pwm binding '{}' declares no gclk_gen (which generator its counter rides under the default plan)",
            binding.role
        ));
    }

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let gclk_clkctrl_value = gclk_clkctrl_value(set, board, gclk_core_id, binding.gclk_gen)?;
    let core_clock_hz = plan_gclk_hz(board, plan, "default plan", binding)?;
    if core_clock_hz > gclk_max_hz {
        return Err(format!(
            "{board}: pwm binding '{}' clocks {name} at {core_clock_hz} Hz under plan '{}', above its generic clock channel's {gclk_max_hz} Hz (the instance row's gclk_max_hz)",
            binding.role, plan.name
        ));
    }

    let port = set.block("port", "").ok_or_else(|| format!("{board}: no port block table"))?;
    let pmux0 = port.register("PMUX0").ok_or_else(|| format!("{board}: port has no PMUX0"))?;
    let pincfg0 = port.register("PINCFG0").ok_or_else(|| format!("{board}: port has no PINCFG0"))?;
    let pmux_func = port
        .constant(&format!("FUNC_{}", binding.function.to_ascii_uppercase()))
        .ok_or_else(|| format!("{board}: port block has no FUNC_{} constant", binding.function))?;

    let mut outputs: Vec<Samd21PwmOutput> = Vec::new();
    for (label, pin) in &binding.pins {
        if pin.soft {
            return Err(format!(
                "{board}: pwm binding '{}' marks output '{label}' ({}) soft -- a waveform output reaches its pad through the multiplexer, never as a GPIO",
                binding.role, pin.pin
            ));
        }
        let wo = label
            .strip_prefix("wo")
            .and_then(|n| n.parse::<i64>().ok())
            .filter(|n| *label == format!("wo{n}"))
            .ok_or_else(|| {
                format!(
                    "{board}: pwm binding '{}' names a signal '{label}' -- a pwm binding names each output it wires wo<n>, for WO[n]",
                    binding.role
                )
            })?;
        if wo >= wo_count {
            return Err(format!(
                "{board}: pwm binding '{}' wires {label}, but {name} has {wo_count} waveform outputs, WO[0] to WO[{}]",
                binding.role,
                wo_count - 1
            ));
        }
        if wo >= cc_count {
            return Err(format!(
                "{board}: pwm binding '{}' wires {label}, past {name}'s {cc_count} compare channels -- that output repeats a channel through the output matrix, which this binding does not program",
                binding.role
            ));
        }
        let cell = set.pin_row_for(&pin.pin, &binding.function, name).ok_or_else(|| {
            format!(
                "{board}: pwm binding '{}' claims {} function {} for {name} but pins.toml has no such row",
                binding.role, pin.pin, binding.function
            )
        })?;
        if cell.signal != *label {
            return Err(format!(
                "{board}: pwm binding '{}' wires {} as {label}, but pins.toml says that cell of {name} is {}",
                binding.role, pin.pin, cell.signal
            ));
        }
        let (port_letter, index) = split_pin(&pin.pin).ok_or_else(|| format!("{board}: bad pin {}", pin.pin))?;
        let group = format!("port{port_letter}");
        let group_base = instances
            .value(&group, "base")
            .ok_or_else(|| format!("{board}: no instance row for port group '{group}'"))?;
        outputs.push(Samd21PwmOutput {
            name: label.clone(),
            cc: wo,
            pmux_reg: group_base + pmux0.offset.value + i64::from(index / 2),
            pmux_shift: i64::from(index % 2) * 4,
            pincfg_reg: group_base + pincfg0.offset.value + i64::from(index),
        });
    }
    if outputs.is_empty() {
        return Err(format!("{board}: pwm binding '{}' wires no output", binding.role));
    }

    Ok(Samd21PwmEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        base,
        irq,
        apbc_mask: 1i64 << apbc_bit,
        gclk_clkctrl_value,
        core_clock_hz,
        counter_bits,
        pmux_func,
        outputs,
    })
}

/// Refuses a board whose pwm bindings drive one counter twice, or whose bindings put one generic
/// clock channel on two generators.
///
/// Both are silent on the part. Two bindings on one counter are two drivers over one register block,
/// each re-timing the other's outputs. And a generic clock channel may serve two instances -- the SAM
/// D21 routes its timers' clocks in pairs, TCC0 with TCC1, TCC2 with TC3, TC4 with TC5 and TC6 with
/// TC7, one CLKCTRL.ID each (15.8.3) -- so a write routing the channel for one clocks both: the
/// second of two bindings a program brings up re-clocks the first, whose rates then change with
/// nothing to report it.
///
/// The channel half reads every binding the board resolves, a module's included, whose instance row
/// states a channel and which names a generator, rather than trusting that only one binding kind
/// routes a shared channel: a later kind that routes one is covered with no edit here.
fn refuse_shared_timer_clocks(
    board: &str,
    instances: &InstancesTable,
    bindings: &[Binding],
    pwms: &[Samd21PwmEmission],
) -> Result<(), String> {
    for (index, pwm) in pwms.iter().enumerate() {
        if let Some(other) = pwms[index + 1..].iter().find(|other| other.instance == pwm.instance) {
            return Err(format!(
                "{board}: pwm bindings '{}' and '{}' both drive {} -- one counter has one driver, and a second would re-time the first's outputs",
                pwm.role, other.role, pwm.instance
            ));
        }
    }
    let routed: Vec<(&Binding, i64)> = bindings
        .iter()
        .filter(|binding| binding.gclk_gen >= 0)
        .filter_map(|binding| {
            let channel = instances.value(&binding.instance, "gclk_core_id").filter(|id| *id >= 0)?;
            Some((binding, channel))
        })
        .collect();
    for (index, &(binding, channel)) in routed.iter().enumerate() {
        for &(other, other_channel) in &routed[index + 1..] {
            if channel == other_channel && binding.gclk_gen != other.gclk_gen {
                return Err(format!(
                    "{board}: bindings '{}' ({}) and '{}' ({}) share generic clock channel 0x{channel:X} but name generators {} and {} -- one write routing the channel clocks both, so bringing up the second re-clocks the first; put both on one generator",
                    binding.role, binding.instance, other.role, other.instance, binding.gclk_gen, other.gclk_gen
                ));
            }
        }
    }
    Ok(())
}

/// One resolved rp2350 `kind = "pwm"` binding: one slice of the PWM block, and each output the board
/// routes to a pad.
struct Rp2350PwmEmission {
    prefix: String,
    role: String,
    instance: String,
    base: i64,
    reset_mask: i64,
    slice: i64,
    funcsel: i64,
    /// The counter's clock, clk_sys under the default plan.
    clk_sys_hz: i64,
    /// One per routed output, in the binding's order.
    outputs: Vec<Rp2350PwmOutput>,
}

/// One output an rp2350 pwm binding routes: `a` or `b`, its index in the slice, and its pad.
struct Rp2350PwmOutput {
    /// The binding's name for the output (`a`).
    name: String,
    /// 0 for A and 1 for B: which half of the slice's CC sets its level.
    index: i64,
    io_ctrl: i64,
    pads: i64,
}

/// Resolves an rp2350 `kind = "pwm"` binding: one slice, and the outputs the board routes, each named
/// `a` or `b`.
///
/// The slice is stated and verified. Each output of slices 0 to 7 appears on two GPIOs, and each of
/// slices 8 to 11 on two more (datasheet 12.5.2, Table 1130), so a pad alone names a slice only through
/// the pin map, whose F4 cell for the pad is the slice's output by name (`a_1` is Table 1130's channel 1A). The
/// binding states its slice, and each pad's cell must be that slice's output of the same name: a
/// mismatch would put a duty cycle on another slice's pin.
fn resolve_pwm_rp2350(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<Rp2350PwmEmission, String> {
    let board = &resolved.board.board;
    let name = &binding.instance;
    let row = set
        .instances
        .row(name)
        .ok_or_else(|| format!("{board}: pwm binding '{}' names instance '{name}', which is not placed", binding.role))?;
    if row.block != "pwm" {
        return Err(format!(
            "{board}: pwm binding '{}' names instance '{name}', a {} block -- an rp2350 pwm binding drives a slice of the pwm block",
            binding.role, row.block
        ));
    }
    let block = set.block("pwm", "").ok_or_else(|| format!("{board}: no pwm block table"))?;
    let slice_count = block
        .constant("SLICE_COUNT")
        .ok_or_else(|| format!("{board}: the pwm block states no SLICE_COUNT"))?;
    if binding.slice < 0 {
        return Err(format!("{board}: pwm binding '{}' states no slice", binding.role));
    }
    if binding.slice >= slice_count {
        return Err(format!(
            "{board}: pwm binding '{}' names slice {}, but the pwm block has {slice_count} slices, 0 to {}",
            binding.role,
            binding.slice,
            slice_count - 1
        ));
    }
    let base = set
        .instances
        .value(name, "base")
        .ok_or_else(|| format!("{board}: no base for {name}"))?;

    let mut outputs: Vec<Rp2350PwmOutput> = Vec::new();
    for (label, pin) in &binding.pins {
        let index = match label.as_str() {
            "a" => 0,
            "b" => 1,
            _ => {
                return Err(format!(
                    "{board}: pwm binding '{}' names an output '{label}' -- a slice's outputs are a and b",
                    binding.role
                ));
            }
        };
        if pin.soft {
            return Err(format!(
                "{board}: pwm binding '{}' marks output '{label}' ({}) soft -- an output reaches its pad through the function select, never as a GPIO",
                binding.role, pin.pin
            ));
        }
        if outputs.iter().any(|output| output.name == *label) {
            return Err(format!("{board}: pwm binding '{}' routes output {label} twice", binding.role));
        }
        let cell = set.pin_row_for(&pin.pin, &binding.function, name).ok_or_else(|| {
            format!(
                "{board}: pwm binding '{}' claims {} function {} for {name} but pins.toml has no such row",
                binding.role, pin.pin, binding.function
            )
        })?;
        let expected = format!("{label}_{}", binding.slice);
        if cell.signal != expected {
            return Err(format!(
                "{board}: pwm binding '{}' routes {} as slice {}'s {label}, but pins.toml says that cell is {}",
                binding.role, pin.pin, binding.slice, cell.signal
            ));
        }
        outputs.push(Rp2350PwmOutput {
            name: label.clone(),
            index,
            io_ctrl: rp_io_ctrl_address(set, board, &pin.pin)?,
            pads: rp_pad_address(set, board, &pin.pin)?,
        });
    }
    if outputs.is_empty() {
        return Err(format!("{board}: pwm binding '{}' routes no output", binding.role));
    }

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let clk_sys_hz = plan.rate("clk_sys_hz").ok_or_else(|| {
        format!(
            "{board}: default plan '{}' states no clk_sys_hz rate (the pwm counter runs on clk_sys)",
            plan.name
        )
    })?;
    Ok(Rp2350PwmEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        base,
        reset_mask: rp_reset_mask(set, board, name)?,
        slice: binding.slice,
        funcsel: rp_funcsel(set, board, binding, "FUNCSEL_PWM")?,
        clk_sys_hz,
        outputs,
    })
}

/// Refuses a board whose pwm bindings drive one slice twice. That is silent on the part: two drivers
/// over one slice's registers, each re-timing the other's outputs.
fn refuse_shared_slices(board: &str, pwms: &[Rp2350PwmEmission]) -> Result<(), String> {
    for (index, pwm) in pwms.iter().enumerate() {
        if let Some(other) = pwms[index + 1..].iter().find(|other| other.slice == pwm.slice) {
            return Err(format!(
                "{board}: pwm bindings '{}' and '{}' both drive slice {} -- one slice has one driver, and a second would re-time the first's outputs",
                pwm.role, other.role, pwm.slice
            ));
        }
    }
    Ok(())
}

/// The rp2350 clock-plan emission (the state-and-verify case): the plan
/// STATES the chosen PLL values (fbdiv + both post dividers per PLL) AND the resulting
/// rates; the generator VERIFIES hz == xosc * fbdiv / (postdiv1 * postdiv2) -- refusing
/// mismatch, never deriving backwards -- and composes each PLL's PRIM register word from the
/// pll block's field positions (a composed config word, generated-output-only).
struct RpClockEmission {
    /// The plan's name, upper-snake, suffixing every const this block emits: a
    /// board may declare more than one operating point, so a bare `CLK_SYS_HZ` could not say
    /// which of its wires it means. Suffixed UNIFORMLY, the default included -- the same
    /// symmetry the carrier-rate divisors already spell.
    plan: String,
    xosc_hz: i64,
    clk_sys_hz: i64,
    clk_usb_hz: i64,
    /// The plan's clk_adc rate when stated (-1 = absent; the adc arm verifies it).
    clk_adc_hz: i64,
    pll_sys_fbdiv: i64,
    pll_sys_prim: i64,
    pll_usb_fbdiv: i64,
    pll_usb_prim: i64,
}

/// Every rp clock-plan emission this board makes: one per DISTINCT plan a carrier names that
/// states a pll tree. Most boards yield zero or one -- one per wire that runs on a PLL, and
/// none for a wire that rides the bare crystal (which is not this shape).
fn resolve_clocks_rp(set: &FamilySet, resolved: &ResolvedBoard) -> Result<Vec<RpClockEmission>, String> {
    let mut out = Vec::new();
    for plan in resolved.board.carrier_plans() {
        if let Some(clock) = resolve_clock_rp(set, resolved, plan)? {
            out.push(clock);
        }
    }
    Ok(out)
}

fn resolve_clock_rp(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    plan: &Plan,
) -> Result<Option<RpClockEmission>, String> {
    let board = &resolved.board.board;
    if plan.rate("pll_sys_fbdiv").is_none() {
        return Ok(None);
    }
    let Some(pll) = set.block("pll", "") else {
        return Err(format!("{board}: the plan states pll_* values but the family has no pll block"));
    };
    let prim = pll.register("PRIM").ok_or_else(|| format!("{board}: pll block has no PRIM"))?;
    let field_lsb = |name: &str| -> Result<u32, String> {
        prim.fields
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.lsb)
            .ok_or_else(|| format!("{board}: pll PRIM has no {name} field"))
    };
    let p1_lsb = field_lsb("POSTDIV1")?;
    let p2_lsb = field_lsb("POSTDIV2")?;

    let xosc_hz = plan
        .rate("xosc_hz")
        .ok_or_else(|| format!("{board}: plan '{}' states pll_* values but no xosc_hz", plan.name))?;
    let resolve_pll = |name: &str, out_hz_key: &str| -> Result<(i64, i64), String> {
        let chosen = |suffix: &str| -> Result<i64, String> {
            plan.rate(&format!("{name}_{suffix}")).ok_or_else(|| {
                format!("{board}: plan '{}' states no {name}_{suffix}", plan.name)
            })
        };
        let fbdiv = chosen("fbdiv")?;
        let postdiv1 = chosen("postdiv1")?;
        let postdiv2 = chosen("postdiv2")?;
        let stated_hz = plan
            .rate(out_hz_key)
            .ok_or_else(|| format!("{board}: plan '{}' states no {out_hz_key}", plan.name))?;
        let derived_hz = xosc_hz * fbdiv / (postdiv1 * postdiv2);
        if derived_hz != stated_hz {
            return Err(format!(
                "{board}: plan '{}' states {out_hz_key} {stated_hz} but xosc {xosc_hz} * fbdiv {fbdiv} / ({postdiv1} * {postdiv2}) = {derived_hz} (state-and-verify)",
            plan.name
            ));
        }
        Ok((fbdiv, (postdiv1 << p1_lsb) | (postdiv2 << p2_lsb)))
    };
    let (pll_sys_fbdiv, pll_sys_prim) = resolve_pll("pll_sys", "clk_sys_hz")?;
    let (pll_usb_fbdiv, pll_usb_prim) = resolve_pll("pll_usb", "clk_usb_hz")?;
    Ok(Some(RpClockEmission {
        plan: upper_snake(&plan.name),
        xosc_hz,
        clk_sys_hz: plan.rate("clk_sys_hz").expect("verified above"),
        clk_usb_hz: plan.rate("clk_usb_hz").expect("verified above"),
        clk_adc_hz: plan.rate("clk_adc_hz").unwrap_or(-1),
        pll_sys_fbdiv,
        pll_sys_prim,
        pll_usb_fbdiv,
        pll_usb_prim,
    }))
}

/// One resolved esp-family uart-binding emission (the C6 HP-UART shape):
/// the uart base, the instance's PCR slot registers (module clock/reset + function-clock
/// select -- resolved by slot name, `<INSTANCE>_CONF`/`<INSTANCE>_SCLK_CONF`), the per-pin
/// IO_MUX addresses from the esp pin derivation (GPIO<n> = io_mux base + GPIO0_OFF +
/// GPIO_STRIDE * n, both factors read from the block layout), the MCU_SEL function value, and
/// the plan's UART function-clock rate. No divisor pair is emitted: the carrier is not this
/// uart (on the C6 the wire is the chip's USB-Serial-JTAG), and a carrier-rate CLKDIV emission
/// is the named growth path when a board's wire actually rides an ESP uart.
struct EspUartEmission {
    prefix: String,
    role: String,
    instance: String,
    base: i64,
    pcr_conf: i64,
    pcr_sclk_conf: i64,
    io_mux_tx: i64,
    io_mux_rx: i64,
    mcu_sel: i64,
    sclk_hz: i64,
}

fn resolve_uart_esp32c6(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<EspUartEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;

    let slot = upper_snake(name);
    let pcr_conf = esp32c6_pcr_register(set, board, &format!("{slot}_CONF"))?;
    let pcr_sclk_conf = esp32c6_pcr_register(set, board, &format!("{slot}_SCLK_CONF"))?;

    let io = set.block("io-mux", "").ok_or_else(|| format!("{board}: no io-mux block table"))?;
    let gpio0 = io.register("GPIO0").ok_or_else(|| format!("{board}: io-mux has no GPIO0"))?;
    let stride = io
        .constant("GPIO_STRIDE")
        .ok_or_else(|| format!("{board}: io-mux has no GPIO_STRIDE constant"))?;
    let io_base = instances
        .value("io_mux", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'io_mux'"))?;
    let tx = binding.pins.iter().find(|(s, _)| s == "tx").map(|(_, p)| p);
    let rx = binding.pins.iter().find(|(s, _)| s == "rx").map(|(_, p)| p);
    let (Some(tx), Some(rx)) = (tx, rx) else {
        return Err(format!("{board}: uart binding '{}' needs tx and rx pins", binding.role));
    };
    let io_mux_tx = io_base + gpio0.offset.value + stride * i64::from(esp32c6_line(board, &tx.pin)?);
    let io_mux_rx = io_base + gpio0.offset.value + stride * i64::from(esp32c6_line(board, &rx.pin)?);

    let mcu_sel = binding
        .function
        .strip_prefix('F')
        .and_then(|d| d.parse::<i64>().ok())
        .ok_or_else(|| {
            format!("{board}: uart binding '{}' function '{}' is not F<digit>", binding.role, binding.function)
        })?;

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let sclk_hz = plan.rate("uart_sclk_hz").ok_or_else(|| {
        format!("{board}: default plan '{}' states no uart_sclk_hz rate", plan.name)
    })?;
    if plan.source == "xtal" {
        let xtal = plan
            .rate("xtal_hz")
            .ok_or_else(|| format!("{board}: plan '{}' (source xtal) states no xtal_hz", plan.name))?;
        if xtal != sclk_hz {
            return Err(format!(
                "{board}: plan '{}' states uart_sclk_hz {sclk_hz} != xtal_hz {xtal} under source xtal",
                plan.name
            ));
        }
    }
    if !resolved.board.carrier_points(&binding.role).is_empty() {
        return Err(format!(
            "{board}: a carrier riding an esp32c6 uart needs the CLKDIV divisor emission -- not implemented (add it with its anchor first)"
        ));
    }

    Ok(EspUartEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        base,
        pcr_conf,
        pcr_sclk_conf,
        io_mux_tx,
        io_mux_rx,
        mcu_sel,
        sclk_hz,
    })
}

/// The address of one of the ESP32-C6's PCR registers, which hold each module's clocks and its reset.
fn esp32c6_pcr_register(set: &FamilySet, board: &str, register: &str) -> Result<i64, String> {
    let pcr = set.block("pcr", "").ok_or_else(|| format!("{board}: no pcr block table"))?;
    let base =
        set.instances.value("pcr", "base").ok_or_else(|| format!("{board}: no instance row for 'pcr'"))?;
    pcr.register(register)
        .map(|row| base + row.offset.value)
        .ok_or_else(|| format!("{board}: pcr block has no {register} register (append it, source-cited)"))
}

/// One resolved ESP32-C6 I2C or SPI binding: its driver's binding, value by value in the order of the
/// constructor, which every language's constants and the board's bus table are both written from. A line of
/// the bus is the GPIO that the driver joins to the controller's signal through the GPIO matrix.
struct EspBusEmission {
    /// `i2c` or `spi`.
    kind: &'static str,
    prefix: String,
    role: String,
    instance: String,
    /// Each value's name, the value, and whether it is an address, which is written in hex.
    values: Vec<(&'static str, i64, bool)>,
}

impl EspBusEmission {
    /// The binding's constants, each by its name after the binding's prefix.
    fn constants(&self) -> impl Iterator<Item = (&'static str, String)> + '_ {
        self.values.iter().map(|&(name, value, address)| {
            (name, if address { format!("0x{value:X}") } else { value.to_string() })
        })
    }
}

/// The rate of the crystal whose cycles the ESP32-C6's I2C driver counts: the one its datasheet gives the chip.
const ESP32C6_XTAL_HZ: i64 = 40_000_000;

fn resolve_bus_esp32c6(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<EspBusEmission, String> {
    let board = &resolved.board.board;
    let base = set
        .instances
        .value(&binding.instance, "base")
        .ok_or_else(|| format!("{board}: no base for {}", binding.instance))?;
    let line = |signal: &str| -> Result<i64, String> {
        let (_, pin) = binding
            .pins
            .iter()
            .find(|(name, _)| name == signal)
            .ok_or_else(|| format!("{board}: {} binding '{}' needs a {signal} pin", binding.kind, binding.role))?;
        let cell = set.pin_row_for(&pin.pin, &binding.function, &binding.instance).ok_or_else(|| {
            format!(
                "{board}: {} binding '{}' claims {} function {} for {} but pins.toml has no such row",
                binding.kind, binding.role, pin.pin, binding.function, binding.instance
            )
        })?;
        if cell.signal != signal {
            return Err(format!(
                "{board}: {} binding '{}' routes {} to pin-map signal {}, expected {signal}",
                binding.kind, binding.role, pin.pin, cell.signal
            ));
        }
        logical_pin(&set.family, board, &pin.pin)
    };
    let pcr = |register: &str| esp32c6_pcr_register(set, board, register);
    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let xtal_hz = plan.rate("xtal_hz").ok_or_else(|| format!("{board}: plan '{}' states no xtal_hz", plan.name))?;

    let (kind, values) = if binding.kind == "i2c" {
        if xtal_hz != ESP32C6_XTAL_HZ {
            return Err(format!(
                "{board}: plan '{}' runs from a crystal of {xtal_hz} Hz, and the I2C driver counts in cycles of 40 MHz",
                plan.name
            ));
        }
        let values = vec![
            ("BASE", base, true),
            ("PCR_CONF", pcr("I2C_CONF")?, true),
            ("PCR_SCLK_CONF", pcr("I2C_SCLK_CONF")?, true),
            ("SDA", line("sda")?, false),
            ("SCL", line("scl")?, false),
        ];
        ("i2c", values)
    } else {
        if binding.pins.iter().any(|(signal, _)| signal == "cs") {
            line("cs")?;
        }
        let slot = upper_snake(&binding.instance);
        let values = vec![
            ("BASE", base, true),
            ("PCR_CONF", pcr(&format!("{slot}_CONF"))?, true),
            ("PCR_CLKM_CONF", pcr(&format!("{slot}_CLKM_CONF"))?, true),
            ("SCK", line("sck")?, false),
            ("MOSI", line("mosi")?, false),
            ("MISO", line("miso")?, false),
            ("MODULE_HZ", xtal_hz, false),
        ];
        ("spi", values)
    };
    Ok(EspBusEmission {
        kind,
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        values,
    })
}

/// One resolved sam3x-family uart-binding emission (the SAM3X UART shape):
/// the uart base and peripheral id, the PMC clock gate the id resolves to (PCER0 register + the
/// id's bit), the PIO mux cell the pins resolve to (the port's PDR/ABSR registers + the combined
/// line mask + the function letter's ABSR value), the plan's MCK, and the carrier rate's BRGR
/// divisor.
///
/// The SAM3X differs from every arm above it in two ways worth naming: its peripheral id is ONE
/// number serving as both the PMC gate bit and the NVIC line (so there is no separate irq record
/// field), and its UART has one fixed signal per pin rather than SERCOM's selectable pads (so the
/// bindings carry no pad and the mux is a bare line mask).
struct Sam3xUartEmission {
    prefix: String,
    role: String,
    instance: String,
    base: i64,
    pid: i64,
    pmc_pcer_reg: i64,
    pmc_pcer_mask: i64,
    pio_pdr_reg: i64,
    pio_absr_reg: i64,
    pio_mask: i64,
    pio_func: i64,
    mck_hz: i64,
    /// (`BRGR_CD_<rate>_<PLAN>` suffix, CD), one per carrier whose wire rides this binding,
    /// under THAT carrier's plan; empty when no carrier rides it.
    bauds: Vec<(String, i64)>,
}

fn resolve_uart_sam3x(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<Sam3xUartEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let pid = instances
        .value(name, "pid")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance '{name}' has no peripheral id (pid)"))?;

    let pmc = set.block("pmc", "").ok_or_else(|| format!("{board}: no pmc block table"))?;
    let pcer0 = pmc.register("PCER0").ok_or_else(|| format!("{board}: pmc has no PCER0"))?;
    let pmc_base = instances.value("pmc", "base").ok_or_else(|| format!("{board}: no instance row for 'pmc'"))?;
    if pid >= 32 {
        return Err(format!(
            "{board}: uart binding '{}' has pid {pid} >= 32, which gates through PCER1 -- transcribe PCER1 into the pmc block first",
            binding.role
        ));
    }
    let pmc_pcer_reg = pmc_base + pcer0.offset.value;
    let pmc_pcer_mask = 1i64 << pid;

    let tx = binding.pins.iter().find(|(s, _)| s == "tx").map(|(_, p)| p);
    let rx = binding.pins.iter().find(|(s, _)| s == "rx").map(|(_, p)| p);
    let (Some(tx), Some(rx)) = (tx, rx) else {
        return Err(format!("{board}: uart binding '{}' needs tx and rx pins", binding.role));
    };
    let line = |pin: &str| -> Result<(char, u32), String> {
        split_pin(pin).filter(|(port, _)| port.is_ascii_alphabetic()).ok_or_else(|| {
            format!("{board}: '{pin}' is not a P<port><line> pin (the sam3x spelling)")
        })
    };
    let (tx_port, tx_line) = line(&tx.pin)?;
    let (rx_port, rx_line) = line(&rx.pin)?;
    if tx_port != rx_port {
        return Err(format!(
            "{board}: uart binding '{}' straddles PIO ports ({} and {}) -- one binding, one controller (per-port emission is the growth path)",
            binding.role, tx.pin, rx.pin
        ));
    }
    let pio_group = format!("pio{tx_port}");
    let pio_base = instances
        .value(&pio_group, "base")
        .ok_or_else(|| format!("{board}: no instance row for '{pio_group}' (the port {tx} binds)", tx = tx.pin))?;
    let pio = set.block("pio", "").ok_or_else(|| format!("{board}: no pio block table"))?;
    let pdr = pio.register("PDR").ok_or_else(|| format!("{board}: pio has no PDR"))?;
    let absr = pio.register("ABSR").ok_or_else(|| format!("{board}: pio has no ABSR"))?;
    let pio_mask = (1i64 << tx_line) | (1i64 << rx_line);
    let pio_func = pio.constant(&format!("FUNC_{}", binding.function)).ok_or_else(|| {
        format!(
            "{board}: uart binding '{}' function '{}' has no FUNC_{} constant in the pio block",
            binding.role, binding.function, binding.function
        )
    })?;

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let mck_hz = plan
        .rate("mck_hz")
        .ok_or_else(|| format!("{board}: default plan '{}' states no mck_hz rate", plan.name))?;

    let mut bauds = Vec::new();
    for (carrier, carrier_plan) in resolved.board.carrier_points(&binding.role) {
        let mck = carrier_plan
            .rate("mck_hz")
            .ok_or_else(|| format!("{board}: plan '{}' states no mck_hz rate", carrier_plan.name))?;
        let rate = carrier.baud;
        let cd = (mck + (16 * rate) / 2) / (16 * rate);
        if cd == 0 || cd > 0xFFFF {
            return Err(format!(
                "{board}: carrier rate {rate} under plan '{}' needs BRGR CD {cd}, outside the 16-bit field (CD 0 disables the UART)",
                carrier_plan.name
            ));
        }
        bauds.push((format!("{rate}_{}", upper_snake(&carrier_plan.name)), cd));
    }

    Ok(Sam3xUartEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        base,
        pid,
        pmc_pcer_reg,
        pmc_pcer_mask,
        pio_pdr_reg: pio_base + pdr.offset.value,
        pio_absr_reg: pio_base + absr.offset.value,
        pio_mask,
        pio_func,
        mck_hz,
        bauds,
    })
}

/// The GPIO facts for ONE bound pin: which port gate to open, and the two read-modify-writes
/// that put the pin in alternate-function mode on the right function number.
///
/// Per pin rather than per binding, and that is the whole point of the shape. A uart's two pins
/// need not share anything: the F746G-DISCO transmits on port A and receives on port B, so its
/// two pins have different port gates, different MODER registers and different alternate-function
/// registers. Folding both pins into one mask per register -- one write covering both -- is a real
/// optimization and is only valid when the pins happen to coincide. This states each pin on its
/// own terms; where they do coincide, the two writes hit the same register and the result is
/// identical.
struct StUartPin {
    port_rcc_en_reg: i64,
    port_rcc_en_mask: i64,
    moder_reg: i64,
    moder_mask: i64,
    moder_value: i64,
    /// AFRL or AFRH, selected by the pin's index -- see [`st_uart_pin`].
    afr_reg: i64,
    afr_mask: i64,
    afr_value: i64,
}

/// One resolved st-usart binding emission (the modern ST USART IP, shared across the ST
/// families): the usart base, the RCC enable (register, mask) pair for the instance -- resolved
/// through the [base, rcc_en_off, rcc_en_bit] instance record, which is what makes the RCC-bank
/// split between ST lines DATA (one line's GPIOAEN is an AHB2 bit where another's IOPAEN is an
/// AHB bit) and lets ONE arm serve them all -- the per-pin GPIO facts, the APB rate feeding this
/// instance, and the carrier rate's BRR divisor (16x oversampling, ROUNDED division: e.g. 0x23 @
/// 4 MHz, 0x45 @ 8 MHz, 0x8B @ 16 MHz).
/// One ST external-interrupt binding: what an ISR needs that is not a register.
///
/// The token is opaque and that is the contract. The runtime never decodes it -- it carries the
/// value from the BSP's ISR to the managed side and hands it back to the driver, which maps it to
/// a pin. Keeping it opaque is what keeps the pad-to-line-to-vector mapping entirely in the strata
/// and the runtime free of any per-chip table.
///
/// The vector is looked up, not computed. Three vectors cover sixteen lines on this vendor and a
/// SAM D EIC delivers every line on one, so the grouping is per-family DATA in the block table.
struct StInterruptEmission {
    prefix: String,
    role: String,
    token: i64,
    line: i64,
    /// `1 << line` -- the bit this line occupies in EVERY register of this controller, because
    /// each of them is one bit per line at [n]. Emitted rather than left to a consumer's shift:
    /// the shift is trivial and getting it from the wrong number (the pad index, the vector) is
    /// not, and on a family whose controller is not one-bit-per-line this stops being a shift.
    line_mask: i64,
    nvic_position: i64,
    exti_base: i64,
    /// The pending register, absolute. Write one to clear: an ISR that returns without writing
    /// its line's bit here is re-entered immediately.
    pr_reg: i64,
    /// The interrupt-mask register, absolute. A line reaches the NVIC only with its bit set here.
    imr_reg: i64,
    /// The rising-edge trigger register, absolute.
    rtsr_reg: i64,
    /// The falling-edge trigger register, absolute. Setting BOTH this and RTSR for a line is how
    /// a both-edges pin change is asked for, which is what the `ValueChanged` surface means.
    ftsr_reg: i64,
    /// The pad's port input register, absolute, and the pad's bit in it: where the handler reads the
    /// level it passes on, after it clears the pending bit.
    port_idr_reg: i64,
    pin_mask: i64,
    port_rcc_en_reg: i64,
    port_rcc_en_mask: i64,
    syscfg_rcc_en_reg: i64,
    syscfg_rcc_en_mask: i64,
    exticr_reg: i64,
    exticr_mask: i64,
    exticr_value: i64,
}

struct StUartEmission {
    prefix: String,
    role: String,
    instance: String,
    /// The bound instance's block, `usart` or `lpuart`: the divisor's formula and the descriptor's
    /// name both follow it.
    block: String,
    base: i64,
    rcc_en_reg: i64,
    rcc_en_mask: i64,
    tx: StUartPin,
    rx: StUartPin,
    pclk_hz: i64,
    /// (`BRR_<rate>_<PLAN>` suffix, divisor), one per carrier whose wire rides this binding,
    /// under THAT carrier's plan; empty when no carrier rides it.
    bauds: Vec<(String, i64)>,
}

/// One muxed ST pin's facts, shared by every binding kind on these lines.
///
/// MODER holds 2 bits per pin at [2n]; the alternate-function nibble is 4 bits, but WHICH
/// register holds it is decided by the pin index and the nibble is counted from THAT register's
/// own base -- pins 0..7 in AFRL at [4n], pins 8..15 in AFRH at [4*(n-8)]. Getting that split
/// wrong is silent: the write lands in a real register, on a real pin, and muxes the wrong one.
///
/// `who` names the claimant for the error, because every failure here is a board fact being
/// wrong rather than a bug -- a pin index off the end of a port, a port the family does not
/// place, an AFR half the block table does not state.
fn st_mux_pin(
    set: &FamilySet,
    board: &str,
    rcc_base: i64,
    gpio: &BlockTable,
    af: i64,
    who: &str,
    pin: &PinRef,
) -> Result<StUartPin, String> {
    let moder = gpio.register("MODER").ok_or_else(|| format!("{board}: gpio has no MODER"))?;
    let mode_af = gpio
        .constant("MODER_MODE_AF")
        .ok_or_else(|| format!("{board}: gpio block has no MODER_MODE_AF constant"))?;
    let (port, index) = split_pin(&pin.pin).ok_or_else(|| format!("{board}: bad pin {}", pin.pin))?;
    if index > 15 {
        return Err(format!("{board}: {who} pin index {index} exceeds a port's 16 pins"));
    }
    let group = format!("gpio{port}");
    let group_base = set
        .instances
        .value(&group, "base")
        .ok_or_else(|| format!("{board}: no instance row for port group '{group}'"))?;
    let off = set
        .instances
        .value(&group, "rcc_en_off")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance '{group}' has no rcc_en_off"))?;
    let bit = set
        .instances
        .value(&group, "rcc_en_bit")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance '{group}' has no rcc_en_bit"))?;
    let (afr_name, nibble) = if index > 7 { ("AFRH", index - 8) } else { ("AFRL", index) };
    let afr = gpio
        .register(afr_name)
        .ok_or_else(|| format!("{board}: gpio has no {afr_name} (needed by {who} pin {})", pin.pin))?;
    Ok(StUartPin {
        port_rcc_en_reg: rcc_base + off,
        port_rcc_en_mask: 1i64 << bit,
        moder_reg: group_base + moder.offset.value,
        moder_mask: 0b11 << (2 * index),
        moder_value: mode_af << (2 * index),
        afr_reg: group_base + afr.offset.value,
        afr_mask: 0xF << (4 * nibble),
        afr_value: af << (4 * nibble),
    })
}

/// Resolves an ST external-interrupt binding into the facts an ISR needs.
///
/// Every value comes from a table and none is computed from a vendor assumption. The line is the
/// pin row's stated signal, the vector is looked up per line in the block, and the EXTICR geometry
/// is the block's own constants -- so a family whose controller groups lines differently, or
/// selects a port differently, changes its DATA rather than this function.
fn resolve_interrupt_stm32(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<StInterruptEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let exti = set.block("exti", "").ok_or_else(|| format!("{board}: no exti block table"))?;
    let konst = |name: &str| -> Result<i64, String> {
        exti.constants
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.value)
            .ok_or_else(|| format!("{board}: exti block states no `{name}`"))
    };

    let (_, pin) = binding
        .pins
        .first()
        .ok_or_else(|| format!("{board}: interrupt binding '{}' names no pin", binding.role))?;

    let row = set
        .pin_row(&pin.pin, &binding.function)?
        .ok_or_else(|| format!(
            "{board}: interrupt binding '{}' claims {} function {} but pins.toml has no such row              (grow the pin map from the datasheet, never from the binding)",
            binding.role, pin.pin, binding.function
        ))?;
    let line: i64 = row
        .signal
        .strip_prefix("line")
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!(
            "{board}: pin {} states signal '{}' -- an interrupt row's signal must be `line<n>`,              which is what carries the line NUMBER as a fact rather than as a guess at the pad index",
            pin.pin, row.signal
        ))?;

    let rcc_base = instances
        .value("rcc", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'rcc'"))?;
    let rcc_enable = |name: &str| -> Result<(i64, i64), String> {
        let off = instances
            .value(name, "rcc_en_off")
            .filter(|v| *v >= 0)
            .ok_or_else(|| format!("{board}: instance '{name}' has no rcc_en_off"))?;
        let bit = instances
            .value(name, "rcc_en_bit")
            .filter(|v| *v >= 0)
            .ok_or_else(|| format!("{board}: instance '{name}' has no rcc_en_bit"))?;
        Ok((rcc_base + off, 1i64 << bit))
    };

    let (port, index) = split_pin(&pin.pin)
        .ok_or_else(|| format!("{board}: cannot read a port letter from pin '{}'", pin.pin))?;
    let (port_rcc_en_reg, port_rcc_en_mask) = rcc_enable(&format!("gpio{}", port.to_ascii_lowercase()))?;
    let (syscfg_rcc_en_reg, syscfg_rcc_en_mask) = rcc_enable("syscfg")?;
    let port_group = format!("gpio{}", port.to_ascii_lowercase());
    let port_base = instances
        .value(&port_group, "base")
        .ok_or_else(|| format!("{board}: no instance row for port group '{port_group}'"))?;
    let gpio = set.block("gpio", "").ok_or_else(|| format!("{board}: no gpio block table"))?;
    let port_idr_reg = port_base
        + gpio.register("IDR").ok_or_else(|| format!("{board}: gpio block states no `IDR` register"))?.offset.value;

    let syscfg_base = instances
        .value("syscfg", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'syscfg'"))?;
    let exti_base = instances
        .value("exti", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'exti'"))?;

    let per_reg = konst("EXTICR_LINES_PER_REG")?;
    let field_bits = konst("EXTICR_FIELD_BITS")?;
    let exticr_reg = syscfg_base + konst("EXTICR_FIRST_OFF")? + (line / per_reg) * konst("EXTICR_STRIDE")?;
    let shift = (line % per_reg) * field_bits;
    let exticr_mask = ((1i64 << field_bits) - 1) << shift;
    let exticr_value = konst(&format!("EXTICR_PORT_{}", port.to_ascii_uppercase()))? << shift;
    let nvic_position = konst(&format!("LINE{line}_VECTOR"))?;

    let reg = |name: &str| -> Result<i64, String> {
        exti.register(name)
            .map(|r| exti_base + r.offset.value)
            .ok_or_else(|| format!("{board}: exti block states no `{name}` register"))
    };

    Ok(StInterruptEmission {
        prefix: binding.role.to_ascii_uppercase().replace('-', "_"),
        role: binding.role.clone(),
        token: if binding.token >= 0 {
            binding.token
        } else {
            return Err(format!(
                "{board}: interrupt binding '{}' states no `token` -- the runtime carries it back                  to the driver and cannot invent one, and it must not default to the line number                  because two pads can share a line",
                binding.role
            ));
        },
        line,
        line_mask: 1i64 << line,
        nvic_position,
        exti_base,
        pr_reg: reg("PR")?,
        imr_reg: reg("IMR")?,
        rtsr_reg: reg("RTSR")?,
        ftsr_reg: reg("FTSR")?,
        port_idr_reg,
        pin_mask: 1i64 << index,
        port_rcc_en_reg,
        port_rcc_en_mask,
        syscfg_rcc_en_reg,
        syscfg_rcc_en_mask,
        exticr_reg,
        exticr_mask,
        exticr_value,
    })
}

fn resolve_uart_stm32(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<StUartEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let block = instances
        .row(name)
        .map(|row| row.block.clone())
        .ok_or_else(|| format!("{board}: uart binding '{}' names instance '{name}', which is not placed", binding.role))?;
    if block != "usart" && block != "lpuart" {
        return Err(format!(
            "{board}: uart binding '{}' names instance '{name}', a {block} block -- the stm32 uart arm derives a divisor for a usart or an lpuart block",
            binding.role
        ));
    }
    let rcc_base = instances
        .value("rcc", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'rcc'"))?;
    let rcc_enable = |row: &str| -> Result<(i64, i64), String> {
        let off = instances
            .value(row, "rcc_en_off")
            .filter(|v| *v >= 0)
            .ok_or_else(|| format!("{board}: instance '{row}' has no rcc_en_off"))?;
        let bit = instances
            .value(row, "rcc_en_bit")
            .filter(|v| *v >= 0)
            .ok_or_else(|| format!("{board}: instance '{row}' has no rcc_en_bit"))?;
        Ok((rcc_base + off, 1i64 << bit))
    };
    let (rcc_en_reg, rcc_en_mask) = rcc_enable(name)?;

    let tx = binding.pins.iter().find(|(s, _)| s == "tx").map(|(_, p)| p);
    let rx = binding.pins.iter().find(|(s, _)| s == "rx").map(|(_, p)| p);
    let (Some(tx), Some(rx)) = (tx, rx) else {
        return Err(format!("{board}: uart binding '{}' needs tx and rx pins", binding.role));
    };
    let gpio = set.block("gpio", "").ok_or_else(|| format!("{board}: no gpio block table"))?;
    let af = binding
        .function
        .strip_prefix("AF")
        .and_then(|d| d.parse::<i64>().ok())
        .ok_or_else(|| {
            format!("{board}: uart binding '{}' function '{}' is not AF<n>", binding.role, binding.function)
        })?;

    let tx_pin = st_mux_pin(set, board, rcc_base, gpio, af, &format!("uart binding '{}' tx", binding.role), tx)?;
    let rx_pin = st_mux_pin(set, board, rcc_base, gpio, af, &format!("uart binding '{}' rx", binding.role), rx)?;

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let pclk1_hz = plan.rate("pclk_hz").ok_or_else(|| {
        format!("{board}: default plan '{}' states no pclk_hz rate", plan.name)
    })?;
    let source_key = format!("{}_hz", plan.source);
    let source_hz = plan.rate(&source_key).ok_or_else(|| {
        format!("{board}: plan '{}' (source {}) states no {source_key}", plan.name, plan.source)
    })?;
    if source_hz != pclk1_hz {
        return Err(format!(
            "{board}: plan '{}' states pclk1_hz {pclk1_hz} != {source_key} {source_hz} -- a prescaled plan needs its own derivation (add it with its anchor)",
            plan.name
        ));
    }

    let mut bauds = Vec::new();
    for (carrier, carrier_plan) in resolved.board.carrier_points(&binding.role) {
        let pclk1 = carrier_plan.rate("pclk_hz").ok_or_else(|| {
            format!("{board}: plan '{}' states no pclk_hz rate", carrier_plan.name)
        })?;
        let rate = carrier.baud;
        let divisor = if block == "lpuart" {
            lpuart_divisor(board, &binding.role, name, pclk1, rate)?
        } else {
            (pclk1 + rate / 2) / rate
        };
        bauds.push((format!("BRR_{rate}_{}", upper_snake(&carrier_plan.name)), divisor));
    }

    Ok(StUartEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        block,
        base,
        rcc_en_reg,
        rcc_en_mask,
        tx: tx_pin,
        rx: rx_pin,
        pclk_hz: pclk1_hz,
        bauds,
    })
}

/// An LPUART's BRR word for `baud` from a kernel clock of `fck`: 256 x fck / baud, rounded.
///
/// The part runs an LPUART only with its clock within 3 to 4096 times the baud, and LPUART_BRR
/// holds 20 bits and may not be written below 0x300 (RM0432 51.4.7 and 51.7.5). A word outside
/// that range is refused rather than truncated, because a truncated word is a wrong rate that no
/// part reports.
fn lpuart_divisor(board: &str, role: &str, instance: &str, fck: i64, baud: i64) -> Result<i64, String> {
    if fck < 3 * baud || fck > 4096 * baud {
        return Err(format!(
            "{board}: uart binding '{role}' runs {instance} at {fck} Hz for {baud} baud -- an lpuart needs its clock within 3 to 4096 times the baud"
        ));
    }
    let word = (256 * fck + baud / 2) / baud;
    if !(0x300..=0xF_FFFF).contains(&word) {
        return Err(format!(
            "{board}: uart binding '{role}' needs LPUART_BRR {word:#X} for {baud} baud at {fck} Hz -- the register holds a 20-bit word, from 0x300"
        ));
    }
    Ok(word)
}

/// A soft (GPIO-driven) chip select: a plain output the DRIVER toggles, not a muxed cell.
///
/// A soft select exists because a board wired the device's select somewhere the controller's own
/// NSS does not reach -- so it is board truth, and refusing to emit it would push the pin into a
/// driver as a hand-written constant, which is the one transcription generation exists to remove.
struct StSoftCs {
    port_rcc_en_reg: i64,
    port_rcc_en_mask: i64,
    moder_reg: i64,
    moder_mask: i64,
    moder_value: i64,
    /// BSRR: the set/reset register. Writing the mask ASSERTS nothing on its own -- the low half
    /// sets and the high half clears, which is why both words are emitted rather than one mask.
    bsrr_reg: i64,
    bsrr_set: i64,
    bsrr_clear: i64,
}

/// One resolved st-spi binding emission: the instance, its RCC enable, the three muxed data pins,
/// and the soft chip select when the board states one.
///
/// No BAUD is derived here, deliberately, and that is the one design decision in this arm. A
/// USART binding derives its divisor because the wire rate is a carrier fact the board states. An
/// SPI master's rate is a property of the ATTACHED DEVICE -- the part's own maximum clock -- and a
/// binding names a bus, not a part. So this emits the APB rate feeding the instance and the block
/// table states the eight prescaler codes; the driver, which is the only layer that knows what is
/// on the other end, picks one. Deriving a rate here would put a device fact in a board file.
struct StSpiEmission {
    prefix: String,
    role: String,
    instance: String,
    base: i64,
    rcc_en_reg: i64,
    rcc_en_mask: i64,
    sck: StUartPin,
    miso: StUartPin,
    mosi: StUartPin,
    cs: Option<StSoftCs>,
    pclk_hz: i64,
}

fn resolve_spi_stm32(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<StSpiEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let rcc_base = instances
        .value("rcc", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'rcc'"))?;
    let enable = |row: &str| -> Result<(i64, i64), String> {
        let off = instances
            .value(row, "rcc_en_off")
            .filter(|v| *v >= 0)
            .ok_or_else(|| format!("{board}: instance '{row}' has no rcc_en_off"))?;
        let bit = instances
            .value(row, "rcc_en_bit")
            .filter(|v| *v >= 0)
            .ok_or_else(|| format!("{board}: instance '{row}' has no rcc_en_bit"))?;
        Ok((rcc_base + off, 1i64 << bit))
    };
    let (rcc_en_reg, rcc_en_mask) = enable(name)?;

    let gpio = set.block("gpio", "").ok_or_else(|| format!("{board}: no gpio block table"))?;
    let af = binding.function.strip_prefix("AF").and_then(|d| d.parse::<i64>().ok()).ok_or_else(
        || {
            format!(
                "{board}: spi binding '{}' function '{}' is not AF<n>",
                binding.role, binding.function
            )
        },
    )?;
    let pin_named = |signal: &str| -> Result<&PinRef, String> {
        binding
            .pins
            .iter()
            .find(|(s, _)| s == signal)
            .map(|(_, p)| p)
            .ok_or_else(|| format!("{board}: spi binding '{}' needs a {signal} pin", binding.role))
    };
    let mut muxed = Vec::new();
    for signal in ["sck", "miso", "mosi"] {
        let pin = pin_named(signal)?;
        if pin.soft {
            return Err(format!(
                "{board}: spi binding '{}' marks {signal} soft -- only the chip select may be a plain GPIO here; a soft clock or data line is a bit-banged master, not this binding",
                binding.role
            ));
        }
        let who = format!("spi binding '{}' {signal}", binding.role);
        muxed.push(st_mux_pin(set, board, rcc_base, gpio, af, &who, pin)?);
    }

    let cs = match binding.pins.iter().find(|(s, _)| s == "cs").map(|(_, p)| p) {
        None => None,
        Some(pin) if !pin.soft => {
            return Err(format!(
                "{board}: spi binding '{}' states a hardware chip select. This arm emits a SOFT select only: mark it `soft = true` and let the driver own the level, or leave it out and let the controller frame with its own NSS.",
                binding.role
            ));
        }
        Some(pin) => {
            let (port, index) = split_pin(&pin.pin)
                .ok_or_else(|| format!("{board}: bad chip-select pin {}", pin.pin))?;
            if index > 15 {
                return Err(format!("{board}: chip select {} exceeds a port's 16 pins", pin.pin));
            }
            let group = format!("gpio{port}");
            let group_base = instances
                .value(&group, "base")
                .ok_or_else(|| format!("{board}: no instance row for port group '{group}'"))?;
            let (port_rcc_en_reg, port_rcc_en_mask) = enable(&group)?;
            let moder = gpio.register("MODER").ok_or_else(|| format!("{board}: gpio has no MODER"))?;
            let bsrr = gpio.register("BSRR").ok_or_else(|| format!("{board}: gpio has no BSRR"))?;
            let mode_out = gpio
                .constant("MODER_MODE_OUTPUT")
                .ok_or_else(|| format!("{board}: gpio block has no MODER_MODE_OUTPUT constant"))?;
            Some(StSoftCs {
                port_rcc_en_reg,
                port_rcc_en_mask,
                moder_reg: group_base + moder.offset.value,
                moder_mask: 0b11 << (2 * index),
                moder_value: mode_out << (2 * index),
                bsrr_reg: group_base + bsrr.offset.value,
                bsrr_set: 1i64 << index,
                bsrr_clear: 1i64 << (index + 16),
            })
        }
    };

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let pclk_hz = plan
        .rate("pclk_hz")
        .ok_or_else(|| format!("{board}: default plan '{}' states no pclk_hz rate", plan.name))?;

    let mut muxed = muxed.into_iter();
    Ok(StSpiEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        base,
        rcc_en_reg,
        rcc_en_mask,
        sck: muxed.next().expect("three pins resolved"),
        miso: muxed.next().expect("three pins resolved"),
        mosi: muxed.next().expect("three pins resolved"),
        cs,
        pclk_hz,
    })
}

/// One resolved st-i2c binding emission (the newer ST I2C, the one with TIMINGR).
///
/// Two things here that a uart binding on the same part does not need:
///
/// * Both pins are open drain, and that is not a preference. A push-pull output cannot be pulled
///   low by the device at the other end, so a target's acknowledge is fought instead of seen and
///   the controller reads a bus where nothing ever answers -- with the mux perfectly correct.
/// * The rate is not a divisor and is not derived from one. This block's timing is five separate
///   counts, and the manual TABULATES the compliant sets per kernel-clock rate rather than giving
///   a formula that works without knowing the bus's rise time -- which is a board's electrical
///   property, not a chip fact. So generation composes the word for each point the block states
///   at this plan's kernel rate, the driver picks a speed, and no one writes a divisor down.
///
/// Whether an internal pull-up is wanted is deliberately NOT emitted: an open-drain bus needs a
/// pull somewhere, and whether the board already has one is board wiring nothing here states.
struct StI2cEmission {
    prefix: String,
    role: String,
    instance: String,
    base: i64,
    rcc_en_reg: i64,
    rcc_en_mask: i64,
    scl: StUartPin,
    sda: StUartPin,
    /// (register address, bit mask) of each pin's output-type bit -- ONE bit per pin, so the
    /// shift is the pin index and not twice it. Setting the bit is open drain.
    otyper: (i64, i64, i64),
    kernel_hz: i64,
    /// (`TIMINGR_<rate>_<PLAN>` suffix, composed word) for every operating point the block
    /// tabulates at this kernel rate.
    timings: Vec<(String, i64)>,
}

fn resolve_i2c_stm32(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<StI2cEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let rcc_base = instances
        .value("rcc", "base")
        .ok_or_else(|| format!("{board}: no instance row for 'rcc'"))?;
    let off = instances
        .value(name, "rcc_en_off")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance '{name}' has no rcc_en_off"))?;
    let bit = instances
        .value(name, "rcc_en_bit")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance '{name}' has no rcc_en_bit"))?;

    let scl = binding.pins.iter().find(|(s, _)| s == "scl").map(|(_, p)| p);
    let sda = binding.pins.iter().find(|(s, _)| s == "sda").map(|(_, p)| p);
    let (Some(scl), Some(sda)) = (scl, sda) else {
        return Err(format!("{board}: i2c binding '{}' needs scl and sda pins", binding.role));
    };
    let gpio = set.block("gpio", "").ok_or_else(|| format!("{board}: no gpio block table"))?;
    let af = binding
        .function
        .strip_prefix("AF")
        .and_then(|d| d.parse::<i64>().ok())
        .ok_or_else(|| {
            format!("{board}: i2c binding '{}' function '{}' is not AF<n>", binding.role, binding.function)
        })?;
    let scl_pin = st_mux_pin(set, board, rcc_base, gpio, af, &format!("i2c binding '{}' scl", binding.role), scl)?;
    let sda_pin = st_mux_pin(set, board, rcc_base, gpio, af, &format!("i2c binding '{}' sda", binding.role), sda)?;

    let (scl_port, scl_index) = split_pin(&scl.pin).expect("validated by st_mux_pin");
    let (sda_port, sda_index) = split_pin(&sda.pin).expect("validated by st_mux_pin");
    if scl_port != sda_port {
        return Err(format!(
            "{board}: i2c binding '{}' has {} and {} in different ports -- the output-type bits would need one register address each, which is the named growth path",
            binding.role, scl.pin, sda.pin
        ));
    }
    let otyper = gpio.register("OTYPER").ok_or_else(|| format!("{board}: gpio has no OTYPER"))?;
    let group_base = instances
        .value(&format!("gpio{scl_port}"), "base")
        .expect("validated by st_mux_pin");

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let kernel_hz = plan.rate("pclk_hz").ok_or_else(|| {
        format!("{board}: default plan '{}' states no pclk_hz rate", plan.name)
    })?;
    let i2c = set.block("i2c", "").ok_or_else(|| format!("{board}: no i2c block table"))?;
    let clock_label = format!("{}MHZ", kernel_hz / 1_000_000);
    let mut timings = Vec::new();
    for rate in ["100K", "400K"] {
        let field = |name: &str| i2c.constant(&format!("TIMING_{rate}_{clock_label}_{name}"));
        let (Some(presc), Some(scldel), Some(sdadel), Some(sclh), Some(scll)) =
            (field("PRESC"), field("SCLDEL"), field("SDADEL"), field("SCLH"), field("SCLL"))
        else {
            continue;
        };
        let word = i2c.place("TIMINGR", "PRESC", presc)?
            | i2c.place("TIMINGR", "SCLDEL", scldel)?
            | i2c.place("TIMINGR", "SDADEL", sdadel)?
            | i2c.place("TIMINGR", "SCLH", sclh)?
            | i2c.place("TIMINGR", "SCLL", scll)?;
        timings.push((format!("TIMINGR_{rate}_{}", upper_snake(&plan.name)), word));
    }
    if timings.is_empty() {
        return Err(format!(
            "{board}: i2c binding '{}' runs from a {kernel_hz} Hz kernel clock, and the i2c block tabulates no compliant timing at that rate -- add the point with its source rather than interpolating one",
            binding.role
        ));
    }

    Ok(StI2cEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        base,
        rcc_en_reg: rcc_base + off,
        rcc_en_mask: 1i64 << bit,
        scl: scl_pin,
        sda: sda_pin,
        otyper: (
            group_base + otyper.offset.value,
            1i64 << scl_index,
            1i64 << sda_index,
        ),
        kernel_hz,
        timings,
    })
}

/// One resolved nrf-twi binding emission (the polled TWI): the TWI base, the PSEL register
/// VALUES ((port << 5) | pin; anchors 0x8/0x10 for P0.08/P0.16), and the per-pin PIN_CNF
/// register addresses (port base + PIN_CNF0 + stride * pin -- the nRF has no pinmux table; a
/// peripheral claims pins through PSEL and the pin's electrical config lives in PIN_CNF).
///
/// The composed PSEL word suits BOTH nRF generations, but for different reasons, so the
/// coincidence is worth stating rather than relying on. A two-port part splits the register
/// into a pin field, a port bit at 5 and a connect bit (0 = connected), which is what the
/// shift builds. A single-port part has none of those: its register is a plain pin number
/// whose disconnected value is all-ones. The shift agrees there only because that part's port
/// is always 0 -- and a pin naming any other port fails earlier, when its port group has no
/// instance row, rather than silently composing a word the register cannot mean.
/// No divisor derivation: the TWI FREQUENCY register is ENUMERATED (K100/K250/K400 layout
/// constants); nothing derives from a plan rate.
struct NrfTwiEmission {
    prefix: String,
    role: String,
    instance: String,
    twi_base: i64,
    psel_scl: i64,
    psel_sda: i64,
    pin_cnf_scl_reg: i64,
    pin_cnf_sda_reg: i64,
}

fn resolve_i2c_nrf(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<NrfTwiEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let twi_base =
        instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;

    let signal = |signal_name: &str| -> Result<&PinRef, String> {
        binding
            .pins
            .iter()
            .find(|(s, _)| s == signal_name)
            .map(|(_, p)| p)
            .ok_or_else(|| {
                format!("{board}: i2c binding '{}' needs a {signal_name} pin", binding.role)
            })
    };
    let scl = signal("scl")?;
    let sda = signal("sda")?;

    let twi = set.block("twi", "").ok_or_else(|| format!("{board}: no twi block table"))?;
    let (psel_scl, pin_cnf_scl_reg) = resolve_nrf_pin(set, board, twi, "SCL", scl)?;
    let (psel_sda, pin_cnf_sda_reg) = resolve_nrf_pin(set, board, twi, "SDA", sda)?;

    Ok(NrfTwiEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        twi_base,
        psel_scl,
        psel_sda,
        pin_cnf_scl_reg,
        pin_cnf_sda_reg,
    })
}

/// The PSEL register VALUE that routes one pin to an nRF peripheral, and the address of that pin's
/// PIN_CNF register -- shared by every nRF binding resolver, so the routing rule is stated once.
///
/// The value is composed through the peripheral block's own PSEL register fields, never through a
/// shift written here. The two nRF generations state that register differently, and each is read
/// as its block states it: a two-port part splits it into PIN, PORT and CONNECT fields (the block
/// names it `PSEL_<SIGNAL>`), and a single-port part makes the whole word one pin-number field (the
/// block names it `PSEL<SIGNAL>`), so its port can only be 0. CONNECT stays 0, which is "connected"
/// on the parts that have the bit. A pin whose port group has no instance row fails here, before
/// any word is composed.
fn resolve_nrf_pin(
    set: &FamilySet,
    board: &str,
    block: &BlockTable,
    signal: &str,
    pin: &PinRef,
) -> Result<(i64, i64), String> {
    let (port, index) = split_pin(&pin.pin).ok_or_else(|| format!("{board}: bad pin {}", pin.pin))?;
    let port_digit = port
        .to_digit(10)
        .ok_or_else(|| format!("{board}: '{}' is not a P<port>.<pin> nRF pin", pin.pin))?;
    if index > 31 {
        return Err(format!("{board}: pin index {index} exceeds a GPIO port's 32 pins"));
    }
    let group = format!("port{port}");
    let group_base = set
        .instances
        .value(&group, "base")
        .ok_or_else(|| format!("{board}: no instance row for port group '{group}'"))?;

    let split = format!("PSEL_{signal}");
    let whole = format!("PSEL{signal}");
    let psel = if block.register(&split).is_some() {
        block.place(&split, "PIN", i64::from(index))? | block.place(&split, "PORT", i64::from(port_digit))?
    } else if block.register(&whole).is_some() {
        if port_digit != 0 {
            return Err(format!(
                "{board}: {} is on port {port_digit}, but the {} block's {whole} is a plain pin number with no port field",
                pin.pin, block.block
            ));
        }
        block.place(&whole, &whole, i64::from(index))?
    } else {
        return Err(format!("{board}: the {} block states neither {split} nor {whole}", block.block));
    };

    let gpio = set.block("gpio", "").ok_or_else(|| format!("{board}: no gpio block table"))?;
    let cnf0 = gpio
        .register("PIN_CNF0")
        .ok_or_else(|| format!("{board}: gpio has no PIN_CNF0"))?;
    let stride = gpio
        .constant("PIN_CNF_STRIDE")
        .ok_or_else(|| format!("{board}: gpio block has no PIN_CNF_STRIDE constant"))?;
    Ok((psel, group_base + cnf0.offset.value + stride * i64::from(index)))
}

/// One resolved nrf-spi binding emission (the polled SPI master, the legacy one on a part that
/// also has an EasyDMA master): the SPI base, the PSEL register VALUES for SCK, MOSI and MISO, and
/// each pin's PIN_CNF register address -- the nrf-twi shape with three signals, resolved by the
/// same routing helper.
///
/// The master drives no chip select: both manuals leave slave selection to a GPIO. So a binding's
/// `cs`, when the board names one, must be soft -- a plain output the driver drives for
/// `SpiConnectionSettings.ChipSelectLine` 0 -- and it reaches the driver through the binding's select
/// table, not through a register here. A muxed one is refused, because there is no select function
/// to mux it to.
struct NrfSpiEmission {
    prefix: String,
    role: String,
    instance: String,
    spi_base: i64,
    psel_sck: i64,
    psel_mosi: i64,
    psel_miso: i64,
    pin_cnf_sck_reg: i64,
    pin_cnf_mosi_reg: i64,
    pin_cnf_miso_reg: i64,
}

fn resolve_spi_nrf(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<NrfSpiEmission, String> {
    let board = &resolved.board.board;
    let name = &binding.instance;
    let row = set
        .instances
        .row(name)
        .ok_or_else(|| format!("{board}: spi binding '{}' names instance '{name}', which is not placed", binding.role))?;
    if row.block != "spi" {
        return Err(format!(
            "{board}: spi binding '{}' names instance '{name}', a {} block -- this emitter derives from the spi block's registers",
            binding.role, row.block
        ));
    }
    let spi_base = set.instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    if binding.pins.iter().any(|(s, pin)| s == "cs" && !pin.soft) {
        return Err(format!(
            "{board}: spi binding '{}' names a muxed chip select, and the nRF spi master drives none: mark it `soft = true`, a plain output the driver drives for ChipSelectLine 0",
            binding.role
        ));
    }

    let signal = |signal_name: &str| -> Result<&PinRef, String> {
        binding
            .pins
            .iter()
            .find(|(s, _)| s == signal_name)
            .map(|(_, p)| p)
            .ok_or_else(|| {
                format!("{board}: spi binding '{}' needs a {signal_name} pin", binding.role)
            })
    };
    let sck = signal("sck")?;
    let mosi = signal("mosi")?;
    let miso = signal("miso")?;

    let spi = set.block("spi", "").ok_or_else(|| format!("{board}: no spi block table"))?;
    let (psel_sck, pin_cnf_sck_reg) = resolve_nrf_pin(set, board, spi, "SCK", sck)?;
    let (psel_mosi, pin_cnf_mosi_reg) = resolve_nrf_pin(set, board, spi, "MOSI", mosi)?;
    let (psel_miso, pin_cnf_miso_reg) = resolve_nrf_pin(set, board, spi, "MISO", miso)?;

    Ok(NrfSpiEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        spi_base,
        psel_sck,
        psel_mosi,
        psel_miso,
        pin_cnf_sck_reg,
        pin_cnf_mosi_reg,
        pin_cnf_miso_reg,
    })
}

/// One resolved nrf-uart binding emission (the register-per-byte UART, the legacy one on a part that
/// also has an EasyDMA UARTE): the UART base, the PSEL register VALUES for TXD and RXD, each pin's
/// PIN_CNF register address -- the nrf-twi shape, resolved by the same routing helper -- and one
/// BAUDRATE word per carrier whose wire rides the binding.
///
/// The BAUDRATE word is looked up, never computed. The register is enumerated: the part's manual
/// documents one word per supported rate, which the block states as `BAUDRATE_<rate>`, and documents
/// no rule for composing another. So a carrier rate with no word is refused rather than computed or
/// rounded to a neighbour.
///
/// The word is only as accurate as HFCLK, so a carrier's plan must run HFCLK from the crystal.
/// After reset these parts run HFCLK from an internal oscillator whose stated tolerance reaches 5%
/// on the nRF51 and 8% on the nRF52833, and the nRF52833's specification requires the crystal for
/// stable communication. A plan whose `source` is not `xtal` emits no word; it is refused instead.
struct NrfUartEmission {
    prefix: String,
    role: String,
    instance: String,
    uart_base: i64,
    psel_txd: i64,
    psel_rxd: i64,
    pin_cnf_txd_reg: i64,
    pin_cnf_rxd_reg: i64,
    /// (`BAUDRATE_<rate>_<PLAN>` suffix, BAUDRATE word), one per carrier whose wire rides this
    /// binding, under THAT carrier's plan; empty when no carrier rides it.
    bauds: Vec<(String, i64)>,
}

fn resolve_uart_nrf(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<NrfUartEmission, String> {
    let board = &resolved.board.board;
    let name = &binding.instance;
    let row = set
        .instances
        .row(name)
        .ok_or_else(|| format!("{board}: uart binding '{}' names instance '{name}', which is not placed", binding.role))?;
    if row.block != "uart" {
        return Err(format!(
            "{board}: uart binding '{}' names instance '{name}', a {} block -- this emitter derives from the uart block's registers",
            binding.role, row.block
        ));
    }
    let uart_base = set.instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;

    let signal = |signal_name: &str| -> Result<&PinRef, String> {
        binding
            .pins
            .iter()
            .find(|(s, _)| s == signal_name)
            .map(|(_, p)| p)
            .ok_or_else(|| {
                format!("{board}: uart binding '{}' needs a {signal_name} pin", binding.role)
            })
    };
    let tx = signal("tx")?;
    let rx = signal("rx")?;

    let uart = set.block("uart", "").ok_or_else(|| format!("{board}: no uart block table"))?;
    let (psel_txd, pin_cnf_txd_reg) = resolve_nrf_pin(set, board, uart, "TXD", tx)?;
    let (psel_rxd, pin_cnf_rxd_reg) = resolve_nrf_pin(set, board, uart, "RXD", rx)?;

    let mut bauds = Vec::new();
    for (carrier, plan) in resolved.board.carrier_points(&binding.role) {
        if plan.source != "xtal" {
            return Err(format!(
                "{board}: the carrier on uart binding '{}' runs under plan '{}', whose HFCLK source is '{}' -- a BAUDRATE word is only as accurate as HFCLK, and a serial link needs HFCLK from the crystal (the uart block's notes); state a plan whose source is \"xtal\"",
                binding.role, plan.name, plan.source
            ));
        }
        let rate = carrier.baud;
        let word = uart.constant(&format!("BAUDRATE_{rate}")).ok_or_else(|| {
            format!(
                "{board}: carrier rate {rate} on uart binding '{}' has no BAUDRATE word -- the {} uart's BAUDRATE register is enumerated (its BAUDRATE_<rate> constants), so a rate with no stated word has no documented setting",
                binding.role, set.family
            )
        })?;
        bauds.push((format!("BAUDRATE_{rate}_{}", upper_snake(&plan.name)), word));
    }

    Ok(NrfUartEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        uart_base,
        psel_txd,
        psel_rxd,
        pin_cnf_txd_reg,
        pin_cnf_rxd_reg,
        bauds,
    })
}

/// One resolved sercom-spi binding emission (the samd21 shape): instance facts plus the
/// UNSHIFTED core-clock id -- a spi
/// binding may ride TWO plans (the W25's SERCOM2: gen 1 under usb-48mhz, gen 0 under
/// osc8m-8mhz, runtime-selected), so a composed CLKCTRL word would be the wrong stratum fact;
/// the consumer composes ID | GEN | CLKEN itself. Per-signal PMUX byte addresses + nibble
/// shifts instead of the uart's shared-pair byte: spi pins straddle PMUX pairs with a GPIO
/// neighbor that must stay unmuxed (the W25's MISO PA15 rides pair 7's odd nibble beside the
/// soft-CS PA14). DOPO/DIPO derive from the pad claims like TXPO/RXPO. NO BAUD emission until
/// the spi block states the formula (the wifi divisor is a runtime plan choice today).
struct SpiEmission {
    prefix: String,
    role: String,
    instance: String,
    sercom_base: i64,
    irq: i64,
    apbc_mask: i64,
    gclk_core_id: i64,
    /// Per muxed signal, in (mosi, sck, miso) order: (name, pmux_reg, pmux_shift, pincfg_reg).
    signals: Vec<(String, i64, i64, i64)>,
    /// The PMUX nibble VALUE the binding's function letter resolves to (the port block's
    /// `FUNC_<letter>`). Emitted because a driver cannot compose a PMUX byte without it, and the
    /// alternative is for each driver to carry a `PMUX_FUNC_C = 0x2` literal of its own --
    /// a hardware fact stranded in hand-written code.
    pmux_func: i64,
    dopo: i64,
    dipo: i64,
    cs_port_base: i64,
    cs_pin: i64,
    cs_mask: i64,
    /// `(GCLK.CLKCTRL word, core-clock Hz)` when the binding names the generator its core clock
    /// rides under the default plan -- the pair the i2c arm emits, from the same helpers. `None`
    /// for a binding that names no generator (a module's SPI riding two plans), whose consumer
    /// composes the word from the unshifted id itself.
    plan_clock: Option<(i64, i64)>,
}

fn resolve_spi(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    binding: &Binding,
) -> Result<SpiEmission, String> {
    let board = &resolved.board.board;
    let instances = &set.instances;
    let name = &binding.instance;
    let base = instances.value(name, "base").ok_or_else(|| format!("{board}: no base for {name}"))?;
    let irq = instances.value(name, "irq").unwrap_or(-1);
    let gclk_core_id = instances
        .value(name, "gclk_core_id")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no gclk_core_id"))?;
    let apbc_bit = instances
        .value(name, "apbc_bit")
        .filter(|v| *v >= 0)
        .ok_or_else(|| format!("{board}: instance {name} has no apbc_bit"))?;

    let plan_clock = if binding.gclk_gen >= 0 {
        let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
        Some((
            gclk_clkctrl_value(set, board, gclk_core_id, binding.gclk_gen)?,
            plan_gclk_hz(board, plan, "default plan", binding)?,
        ))
    } else {
        None
    };

    let signal = |signal_name: &str| -> Result<&PinRef, String> {
        binding
            .pins
            .iter()
            .find(|(s, _)| s == signal_name)
            .map(|(_, p)| p)
            .ok_or_else(|| {
                format!("{board}: spi binding '{}' needs a {signal_name} pin", binding.role)
            })
    };
    let mosi = signal("mosi")?;
    let sck = signal("sck")?;
    let miso = signal("miso")?;
    let cs = signal("cs")?;
    if !cs.soft {
        return Err(format!(
            "{board}: spi binding '{}' has a MUXED chip select. This emitter states a chip select the driver drives as a plain output, so a peripheral-muxed one has no emission to name",
            binding.role
        ));
    }

    let dopo = match (mosi.pad, sck.pad) {
        (0, 1) => 0,
        (2, 3) => 1,
        (mosi_pad, sck_pad) => {
            return Err(format!(
                "{board}: spi binding '{}' routes mosi pad{mosi_pad} + sck pad{sck_pad} -- only pad0+pad1 (DOPO 0) and pad2+pad3 (DOPO 1) are implemented; add the encoding with its anchor first",
                binding.role
            ));
        }
    };
    let dipo = miso.pad;
    if !(0..=3).contains(&dipo) {
        return Err(format!("{board}: MISO pad must be 0..3, got {dipo}"));
    }

    let port = set.block("port", "").ok_or_else(|| format!("{board}: no port block table"))?;
    let pmux0 = port.register("PMUX0").ok_or_else(|| format!("{board}: port has no PMUX0"))?;
    let pincfg0 = port.register("PINCFG0").ok_or_else(|| format!("{board}: port has no PINCFG0"))?;
    let group_base = |pin: &str| -> Result<i64, String> {
        let (port_letter, _) = split_pin(pin).ok_or_else(|| format!("{board}: bad pin {pin}"))?;
        let group = format!("port{port_letter}");
        instances
            .value(&group, "base")
            .ok_or_else(|| format!("{board}: no instance row for port group '{group}'"))
    };

    let mut signals = Vec::new();
    for (label, pin) in [("mosi", mosi), ("sck", sck), ("miso", miso)] {
        let (_, index) = split_pin(&pin.pin).ok_or_else(|| format!("{board}: bad pin {}", pin.pin))?;
        let base = group_base(&pin.pin)?;
        signals.push((
            label.to_string(),
            base + pmux0.offset.value + i64::from(index / 2),
            i64::from(index % 2) * 4,
            base + pincfg0.offset.value + i64::from(index),
        ));
    }

    let pmux_func = port
        .constant(&format!("FUNC_{}", binding.function.to_ascii_uppercase()))
        .ok_or_else(|| format!("{board}: port block has no FUNC_{} constant", binding.function))?;

    let (_, cs_index) = split_pin(&cs.pin).ok_or_else(|| format!("{board}: bad pin {}", cs.pin))?;
    Ok(SpiEmission {
        prefix: upper_snake(&binding.role),
        role: binding.role.clone(),
        instance: binding.instance.clone(),
        sercom_base: base,
        irq,
        apbc_mask: 1i64 << apbc_bit,
        gclk_core_id,
        signals,
        pmux_func,
        dopo,
        dipo,
        cs_port_base: group_base(&cs.pin)?,
        cs_pin: i64::from(cs_index),
        cs_mask: 1i64 << cs_index,
        plan_clock,
    })
}

/// The per-family uart/spi resolutions of a board's bindings, plus the skip notes for kinds
/// without an emitter -- shared by the C# and Rust emitters so they can never disagree.
/// One supply rail a board's pads ride, and what validates it: the clock gate of the block that
/// holds the validating field, when the block has one, then the field itself.
struct SupplyEmission {
    prefix: String,
    rail: String,
    /// The board's pads on the rail, sorted: every bound and device pin the rail isolates.
    pads: Vec<String>,
    gate: Option<(i64, i64)>,
    valid_reg: i64,
    valid_mask: i64,
}

/// The rails this board's pads ride, one emission per rail touched.
///
/// Per board, not per pin, and only where a pad touches the rail. Validating a rail is one write
/// for every pad on it, so a board states it once; and a board none of whose pins the rail powers
/// emits nothing, so its output is exactly what it was before rails were stated.
fn resolve_supplies(set: &FamilySet, resolved: &ResolvedBoard) -> Result<Vec<SupplyEmission>, String> {
    let board = &resolved.board.board;
    let Some(part) = set.parts.rows.iter().find(|row| row.part == resolved.part) else {
        return Ok(Vec::new());
    };
    let mut pads: Vec<&str> = resolved
        .bindings
        .iter()
        .flat_map(|binding| binding.pins.iter().map(|(_, pin)| pin.pin.as_str()))
        .chain(resolved.module_pins.iter().chain(resolved.board.devices.iter()).map(|control| control.pin.as_str()))
        .filter(|pin| !pin.is_empty())
        .collect();
    pads.sort_unstable();
    pads.dedup();
    let mut out = Vec::new();
    for (rail, _) in &part.rails {
        let touched: Vec<String> =
            pads.iter().filter(|pin| part.rail_of(pin) == Some(rail.as_str())).map(|pin| (*pin).to_string()).collect();
        if touched.is_empty() {
            continue;
        }
        let path = part
            .rail_valid
            .iter()
            .find(|(r, _)| r == rail)
            .map(|(_, path)| path.as_str())
            .expect("validated: every rail names one field");
        let mut segments = path.split('.');
        let (Some(instance), Some(register), Some(field)) = (segments.next(), segments.next(), segments.next()) else {
            unreachable!("validated: a rail's field is instance.REGISTER.FIELD");
        };
        let row = set.instances.row(instance).ok_or_else(|| {
            format!("{board}: rail '{rail}' is validated through instance '{instance}', which is not placed")
        })?;
        let block = set
            .block(&row.block, "")
            .ok_or_else(|| format!("{board}: rail '{rail}': no {} block table", row.block))?;
        let reg = block
            .register(register)
            .ok_or_else(|| format!("{board}: rail '{rail}': the {} block states no `{register}` register", row.block))?;
        let bits = reg
            .field(field)
            .ok_or_else(|| format!("{board}: rail '{rail}': `{register}` states no `{field}` field"))?;
        let base = set.instances.value(instance, "base").ok_or_else(|| format!("{board}: no base for {instance}"))?;
        let gate = match (set.instances.value(instance, "rcc_en_off"), set.instances.value(instance, "rcc_en_bit")) {
            (Some(off), Some(bit)) if off >= 0 && bit >= 0 => {
                let rcc = set
                    .instances
                    .value("rcc", "base")
                    .ok_or_else(|| format!("{board}: no instance row for 'rcc'"))?;
                Some((rcc + off, 1i64 << bit))
            }
            _ => None,
        };
        out.push(SupplyEmission {
            prefix: format!("SUPPLY_{}", upper_snake(rail)),
            rail: rail.clone(),
            pads: touched,
            gate,
            valid_reg: base + reg.offset.value,
            valid_mask: i64::try_from(bits.mask()).expect("a field mask fits 32 bits"),
        });
    }
    Ok(out)
}

struct BoardEmissions {
    skipped: Vec<String>,
    /// The supply rails the board's pads ride -- see [`resolve_supplies`].
    supplies: Vec<SupplyEmission>,
    /// Per emitted role, `(role, driver family)` -- see [`driver_family`].
    driver_families: Vec<(String, String)>,
    /// Every spi binding's select table, in binding order.
    chip_selects: Vec<ChipSelectTable>,
    sercom_uarts: Vec<UartEmission>,
    rp_uarts: Vec<RpUartEmission>,
    esp_uarts: Vec<EspUartEmission>,
    esp_buses: Vec<EspBusEmission>,
    sam3x_uarts: Vec<Sam3xUartEmission>,
    st_uarts: Vec<StUartEmission>,
    st_interrupts: Vec<StInterruptEmission>,
    st_i2cs: Vec<StI2cEmission>,
    sercom_spis: Vec<SpiEmission>,
    sercom_i2cs: Vec<SercomI2cEmission>,
    pchctrl_uarts: Vec<PchctrlSercomUartEmission>,
    same54_i2cs: Vec<Same54SercomI2cEmission>,
    same54_adcs: Vec<Same54AdcEmission>,
    samd21_adcs: Vec<Samd21AdcEmission>,
    samd21_pwms: Vec<Samd21PwmEmission>,
    rp2350_pwms: Vec<Rp2350PwmEmission>,
    /// How many PWM chips an RP2350 board's part has ([`rp2350_pwm_chips`]); 0 on another family.
    rp2350_pwm_chips: i64,
    pl022_spis: Vec<SpiPl022Emission>,
    st_spis: Vec<StSpiEmission>,
    nrf_twis: Vec<NrfTwiEmission>,
    nrf_spis: Vec<NrfSpiEmission>,
    nrf_uarts: Vec<NrfUartEmission>,
    dw_i2cs: Vec<DwI2cEmission>,
    rp_adcs: Vec<RpAdcEmission>,
    rp_clocks: Vec<RpClockEmission>,
}

/// How many PWM chips an RP2350 part has, PWM chip n being slice n: the slices its pins carry by
/// [`rp2350_pwm_slice`], 8 on the RP2350A's GP0 to GP29 and 12 on the RP2350B's GP0 to GP47. 0 for a
/// part that does not state its whole pin set, whose count this cannot read.
fn rp2350_pwm_chips(set: &FamilySet, resolved: &ResolvedBoard) -> Result<i64, String> {
    let board = &resolved.board.board;
    let part = set
        .parts
        .rows
        .iter()
        .find(|row| row.part == resolved.part)
        .ok_or_else(|| format!("{board}: part '{}' is not in parts.toml", resolved.part))?;
    if !part.pins_complete {
        return Ok(0);
    }
    let mut chips = 0;
    for name in expand_part_pins(board, &part.pins)? {
        chips = chips.max(rp2350_pwm_slice(logical_pin(&set.family, board, &name)?) + 1);
    }
    Ok(chips)
}

/// The driver family a role's bound instance belongs to: `<family>-<block>`.
///
/// A role descriptor already says what surface it is, and not what silicon it is. `kind` is what
/// the application asked for -- a uart, an spi -- and two peripherals with the same `kind` can
/// share no register whatsoever. So a consumer that picks a driver at run time had only the board
/// identity to key on, which is the same board-to-driver table one level away, or the shape of the
/// fact set, which is inference.
///
/// This is neither: an instance names the BLOCK it is a copy of, and a block table is per family,
/// so the pair (family, block) is exactly "which register map". It is derived at generation time
/// from facts that are already gated, so it can never be transcribed wrongly and can never drift
/// from the descriptor beside it.
///
/// **`kind` and this together name a driver; neither alone does.** The SAMD21 is why: its six
/// SERCOM instances all name the block `sercom`, and a SERCOM is a uart, an spi or an i2c
/// depending on how it is configured -- three drivers over one register map. So `samd21-sercom`
/// does not say which driver, and `uart` does not say which silicon. The two fields divide the
/// question cleanly: **`kind` is what the application asked for, this is what the silicon is.**
///
/// Deliberately NOT composed into a single `<family>-<block>-<kind>` string. On families where the
/// block and the surface share a name that reads `rp2350-uart-uart`, and a spelling with a special
/// case in it is one that gets written wrongly.
///
/// Deliberately NOT an IP name like `pl011`, either. The block id is what the strata state; naming
/// the IP would be a new fact nobody has checked, and it belongs in a block table as its own
/// ratifiable column if it is ever wanted. Two families that turn out to share an IP get two keys
/// pointing at one driver, which is honest -- one key would assert a register-level identity that
/// has not been established.
fn driver_family(set: &FamilySet, binding: &Binding) -> Result<String, String> {
    let instance = set.instances.row(&binding.instance).ok_or_else(|| {
        format!(
            "binding '{}' names instance '{}', which csp/{}/instances.toml does not place",
            binding.role, binding.instance, set.family
        )
    })?;
    Ok(format!("{}-{}", set.family, instance.block))
}

/// The select table of one spi binding: the pins `SpiConnectionSettings.ChipSelectLine` indexes, in
/// line order.
///
/// A line is an index, as dotnet/iot means it on Linux, where line n opens `/dev/spidev<bus>.<n>`:
/// line 0 is the bus's first chip select, -1 is none, and a program never names the pin. So each
/// entry is the pin a driver drives for its line, numbered as the family's GPIO driver numbers its
/// pins -- the number `GpioController` takes for the same pin -- so that one number means one pin
/// everywhere a program meets it.
///
/// Entry 0 is the chip select the binding names. A binding that names none has an empty table, and
/// a driver refuses every line on that bus but -1: it is a bus whose select is the program's own GPIO.
struct ChipSelectTable {
    prefix: String,
    pins: Vec<i64>,
}

fn resolve_chip_selects(set: &FamilySet, resolved: &ResolvedBoard, binding: &Binding) -> Result<ChipSelectTable, String> {
    let board = &resolved.board.board;
    let mut pins = Vec::new();
    if let Some((_, pin)) = binding.pins.iter().find(|(signal, _)| signal == "cs") {
        pins.push(logical_pin(&set.family, board, &pin.pin)?);
    }
    Ok(ChipSelectTable { prefix: upper_snake(&binding.role), pins })
}

/// The number a family's GPIO driver gives `pin` -- the logical numbering each driver's `LogicalPin`
/// composes from a port base and an index: GPIO n on the RP2350 and the ESP32-C6; port * 32 + index on
/// the nRF families, whose `P<port>.<index>` ports are 32 pins wide, and on the SAM D21, whose PORT
/// groups are too; and port * 16 + index on the ST families, whose ports are 16 pins wide.
///
/// The family decides, never the spelling alone. `split_pin` reads the RP2350's `GP7` and an ST
/// part's `PG7` as the same port and index, and they are pins 7 and 103. A family with no arm here
/// is refused rather than guessed, because a wrong number is a wrong pin.
fn logical_pin(family: &str, board: &str, pin: &str) -> Result<i64, String> {
    if family == "esp32c6" {
        return esp32c6_line(board, pin).map(i64::from);
    }
    let unknown = || format!("{board}: '{pin}' has no logical number this generator knows on the {family} family");
    let (port, index) = split_pin(pin).ok_or_else(unknown)?;
    let index = i64::from(index);
    let group = |width: i64| {
        port.is_ascii_lowercase().then(|| i64::from(u32::from(port) - u32::from('a')) * width + index)
    };
    let numbered = match family {
        "rp2350" => (port == 'g').then_some(index),
        "nrf51" | "nrf52833" => port.to_digit(10).map(|port| i64::from(port) * 32 + index),
        "samd21" => group(32),
        _ if family.starts_with("stm32") => group(16),
        _ => None,
    };
    numbered.ok_or_else(unknown)
}

/// The number of the ESP32-C6's GPIO line that `pin` names, 0 to 30, spelled `GPIO` and the number and in no other way.
fn esp32c6_line(board: &str, pin: &str) -> Result<u32, String> {
    match split_pin(pin) {
        Some(('g', index @ 0..=30)) if pin == format!("GPIO{index}") => Ok(index),
        _ => Err(format!("{board}: '{pin}' is not a GPIO line, and the ESP32-C6 has GPIO0 to GPIO30")),
    }
}

/// A select table as every language emits it, from ONE derivation: the count, then each entry under
/// its line. The typed emitters render each row with their own types, and the Python dict takes each
/// name without the binding's prefix, lowercased (`SPI0_CHIP_SELECT0` is "chip_select0").
fn chip_select_rows(table: &ChipSelectTable) -> Vec<Row> {
    let p = &table.prefix;
    let mut rows = vec![Row::Uint(format!("{p}_CHIP_SELECT_COUNT"), table.pins.len().to_string())];
    for (line, pin) in table.pins.iter().enumerate() {
        rows.push(Row::Uint(format!("{p}_CHIP_SELECT{line}"), pin.to_string()));
    }
    rows
}

/// The comment the typed emitters put above the select tables.
fn chip_select_note(indent: &str) -> String {
    let lines = [
        "chip selects: `SpiConnectionSettings.ChipSelectLine` is an index into a bus's chip",
        "selects, as dotnet/iot means it on Linux. Line n selects the pin in the bus's",
        "`_CHIP_SELECTn` constant, numbered as this family's GPIO driver numbers its pins; -1",
        "selects none; and a line at or past the bus's `_CHIP_SELECT_COUNT` names no select. Entry",
        "0 is the chip select the binding names, and a binding that names none has no entries.",
    ];
    let mut out = String::from("\n");
    for line in lines {
        out.push_str(&format!("{indent}/// {line}\n"));
    }
    out
}

fn resolve_board_emissions(set: &FamilySet, resolved: &ResolvedBoard) -> Result<BoardEmissions, String> {
    let mut emissions = BoardEmissions {
        skipped: Vec::new(),
        supplies: Vec::new(),
        driver_families: Vec::new(),
        chip_selects: Vec::new(),
        sercom_uarts: Vec::new(),
        rp_uarts: Vec::new(),
        esp_uarts: Vec::new(),
        esp_buses: Vec::new(),
        sam3x_uarts: Vec::new(),
        st_uarts: Vec::new(),
        st_interrupts: Vec::new(),
        st_i2cs: Vec::new(),
        sercom_spis: Vec::new(),
        sercom_i2cs: Vec::new(),
        pchctrl_uarts: Vec::new(),
        same54_i2cs: Vec::new(),
        same54_adcs: Vec::new(),
        samd21_adcs: Vec::new(),
        samd21_pwms: Vec::new(),
        rp2350_pwms: Vec::new(),
        rp2350_pwm_chips: 0,
        pl022_spis: Vec::new(),
        st_spis: Vec::new(),
        nrf_twis: Vec::new(),
        nrf_spis: Vec::new(),
        nrf_uarts: Vec::new(),
        dw_i2cs: Vec::new(),
        rp_adcs: Vec::new(),
        rp_clocks: resolve_clocks_rp(set, resolved)?,
    };
    for binding in &resolved.bindings {
        let emitted_before = emissions.skipped.len();
        match binding.kind.as_str() {
            "uart" => match set.family.as_str() {
                "samd10" | "samd11" | "samd20" | "samd21" | "samda1" | "samha1" | "samr21" => {
                    emissions.sercom_uarts.push(resolve_uart(set, resolved, binding)?)
                }
                "samc21" | "same54" | "saml1x" | "saml21" | "saml22" | "samr30" => {
                    emissions.pchctrl_uarts.push(resolve_uart_pchctrl(set, resolved, binding)?)
                }
                "rp2040" => emissions.rp_uarts.push(resolve_uart_rp(set, resolved, binding, false)?),
                "rp2350" => emissions.rp_uarts.push(resolve_uart_rp(set, resolved, binding, true)?),
                "esp32c6" => emissions.esp_uarts.push(resolve_uart_esp32c6(set, resolved, binding)?),
                "sam3x" => emissions.sam3x_uarts.push(resolve_uart_sam3x(set, resolved, binding)?),
                "nrf51" | "nrf52833" => emissions.nrf_uarts.push(resolve_uart_nrf(set, resolved, binding)?),
                "stm32l476" | "stm32l0" | "stm32l053" | "stm32l073" | "stm32l4r5" | "stm32u5a5" | "stm32f091" | "stm32f7" | "stm32f42x" | "stm32f769" | "stm32h7" => {
                    emissions.st_uarts.push(resolve_uart_stm32(set, resolved, binding)?);
                }
                other => {
                    return Err(format!(
                        "{}: no uart emission shape for family '{other}' -- add its derivation path first",
                        resolved.board.board
                    ));
                }
            },
            "spi" => {
                match set.family.as_str() {
                    "samd21" => emissions.sercom_spis.push(resolve_spi(set, resolved, binding)?),
                    "rp2350" => emissions.pl022_spis.push(resolve_spi_pl022(set, resolved, binding)?),
                    "esp32c6" => emissions.esp_buses.push(resolve_bus_esp32c6(set, resolved, binding)?),
                    "stm32l476" | "stm32f091" | "stm32f7" | "stm32f42x" => {
                        emissions.st_spis.push(resolve_spi_stm32(set, resolved, binding)?);
                    }
                    "nrf52833" | "nrf51" => emissions.nrf_spis.push(resolve_spi_nrf(set, resolved, binding)?),
                    other => {
                        return Err(format!(
                            "{}: no spi emission shape for family '{other}' -- add its derivation path first",
                            resolved.board.board
                        ));
                    }
                }
                emissions.chip_selects.push(resolve_chip_selects(set, resolved, binding)?);
            }
            "i2c" => match set.family.as_str() {
                "samd21" => emissions.sercom_i2cs.push(resolve_i2c_samd21(set, resolved, binding)?),
                "same54" => emissions.same54_i2cs.push(resolve_i2c_same54(set, resolved, binding)?),
                "nrf52833" | "nrf51" => {
                    emissions.nrf_twis.push(resolve_i2c_nrf(set, resolved, binding)?)
                }
                "rp2350" => emissions.dw_i2cs.push(resolve_i2c_dw(set, resolved, binding)?),
                "esp32c6" => emissions.esp_buses.push(resolve_bus_esp32c6(set, resolved, binding)?),
                "stm32l476" | "stm32f091" | "stm32f7" => {
                    emissions.st_i2cs.push(resolve_i2c_stm32(set, resolved, binding)?);
                }
                other => {
                    return Err(format!(
                        "{}: no i2c emission shape for family '{other}' -- add its derivation path first",
                        resolved.board.board
                    ));
                }
            },
            "interrupt" => match set.family.as_str() {
                "stm32l053" | "stm32l073" => {
                    emissions.st_interrupts.push(resolve_interrupt_stm32(set, resolved, binding)?);
                }
                other => {
                    return Err(format!(
                        "{}: no interrupt emission shape for family '{other}' -- add its derivation path first",
                        resolved.board.board
                    ));
                }
            },
            "adc" => match set.family.as_str() {
                "rp2350" => emissions.rp_adcs.push(resolve_adc_rp(set, resolved, binding)?),
                "same54" => emissions.same54_adcs.push(resolve_adc_same54(set, resolved, binding)?),
                "samd21" => emissions.samd21_adcs.push(resolve_adc_samd21(set, resolved, binding)?),
                other => {
                    return Err(format!(
                        "{}: no adc emission shape for family '{other}' -- add its derivation path first",
                        resolved.board.board
                    ));
                }
            },
            "pwm" => match set.family.as_str() {
                "samd21" => emissions.samd21_pwms.push(resolve_pwm_samd21(set, resolved, binding)?),
                "rp2350" => emissions.rp2350_pwms.push(resolve_pwm_rp2350(set, resolved, binding)?),
                other => {
                    return Err(format!(
                        "{}: no pwm emission shape for family '{other}' -- add its derivation path first",
                        resolved.board.board
                    ));
                }
            },
            other => emissions.skipped.push(format!("{} ({other})", binding.role)),
        }
        if emissions.skipped.len() == emitted_before {
            emissions.driver_families.push((binding.role.clone(), driver_family(set, binding)?));
        }
    }
    emissions.supplies = resolve_supplies(set, resolved)?;
    refuse_colliding_interrupts(&resolved.board.board, &emissions.st_interrupts)?;
    refuse_shared_timer_clocks(&resolved.board.board, &set.instances, &resolved.bindings, &emissions.samd21_pwms)?;
    refuse_shared_slices(&resolved.board.board, &emissions.rp2350_pwms)?;
    if set.family == "rp2350" {
        emissions.rp2350_pwm_chips = rp2350_pwm_chips(set, resolved)?;
    }
    Ok(emissions)
}

/// Refuses a board whose interrupt bindings collide on a LINE or on a TOKEN.
///
/// Both collisions are silent in every direction that matters, which is the whole reason this is a
/// refusal rather than a note. Neither one produces a bad address, a failed build or a fault: each
/// produces a board that runs and answers the wrong pad.
///
/// A line collision is a property of the vendor's encoding. Here a line is the PIN INDEX and the
/// port is a separate choice, so PA13 and PC13 raise the same line and only whichever one SYSCFG
/// was programmed for last is live. The chip reports nothing -- the other pad simply never fires,
/// which looks exactly like a broken solder joint when the board is tested. Downstream it is worse
/// than dead: the generated handler body would carry an `if` per binding, both testing the same bit,
/// and the second could never be reached.
///
/// A token collision is a property of ours. The token is opaque to the runtime and is what a driver
/// maps back to a pin, so two pads minted with one token are two pads the managed side cannot tell
/// apart -- and it would hand both edges to whichever pin registered first.
///
/// It compares this board's bindings against each other and nothing else. A pad the carrier has
/// wired to something that is not a binding at all remains unguarded here.
fn refuse_colliding_interrupts(board: &str, interrupts: &[StInterruptEmission]) -> Result<(), String> {
    for (index, irq) in interrupts.iter().enumerate() {
        for other in &interrupts[index + 1..] {
            if irq.line == other.line {
                return Err(format!(
                    "{board}: interrupt bindings '{}' and '{}' both claim line {} -- a line is the \
                     pin INDEX and the port is a separate choice, so these two pads compete for one \
                     line and only the one SYSCFG selects can ever fire. Nothing in the chip \
                     reports the loser; bind one of them",
                    irq.role, other.role, irq.line
                ));
            }
            if irq.token == other.token {
                return Err(format!(
                    "{board}: interrupt bindings '{}' and '{}' are both minted token {} -- the \
                     runtime never decodes a token and hands it back to the driver as the identity \
                     of a pad, so two pads sharing one cannot be told apart on the managed side",
                    irq.role, other.role, irq.token
                ));
            }
        }
    }
    Ok(())
}

/// Emits a board's C# bindings class: per uart role the resolved descriptor values, control
/// pins for module lines and devices, and the carrier identity. Binding kinds without an
/// emitter yet are SKIPPED with a named note in the header (loud, forward-compatible).
pub fn emit_board_csharp(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    sources: &[String],
    regen: &str,
) -> Result<String, String> {
    let class = bindings_class(&resolved.board.board);
    let BoardEmissions {
        skipped,
        driver_families,
        chip_selects,
        sercom_uarts: uarts,
        rp_uarts,
        esp_uarts,
        esp_buses,
        sam3x_uarts,
        st_uarts,
        st_interrupts,
        st_i2cs,
        sercom_spis,
        sercom_i2cs,
        pchctrl_uarts,
        same54_i2cs,
        same54_adcs,
        samd21_adcs,
        samd21_pwms,
        rp2350_pwms,
        rp2350_pwm_chips,
        supplies,
        pl022_spis,
        st_spis,
        nrf_twis,
        nrf_spis,
        nrf_uarts,
        dw_i2cs,
        rp_adcs,
        rp_clocks,
    } = resolve_board_emissions(set, resolved)?;

    let mut out = String::new();
    let mut what = format!(
        "The {} board bindings (resolved against the {} chip strata): every value below is a\n// generation-time literal derived from the strata -- role descriptors, module control\n// lines, and the carrier identity. The board's facts are stated in board.toml.",
        resolved.board.board, set.family
    );
    if !skipped.is_empty() {
        what.push_str(&format!(
            "\n// Not emitted (no emitter exists for these binding kinds): {}.",
            skipped.join(", ")
        ));
    }
    emit_header(&mut out, &class, &what, sources, regen);

    out.push_str("\n        // -- identity --\n");
    push_const(&mut out, "int", "BOARD_MODEL", &resolved.board.product_model.to_string());
    push_const(&mut out, "string", "BOARD_VENDOR", &format!("\"{}\"", vendor_segment(&resolved.board.vendor)));
    if resolved.board.carrier.usb_vid > 0 {
        push_const(&mut out, "uint", "CARRIER_USB_VID", &format!("0x{:04X}", resolved.board.carrier.usb_vid));
    }
    if resolved.board.carrier.usb_pid > 0 {
        push_const(&mut out, "uint", "CARRIER_USB_PID", &format!("0x{:04X}", resolved.board.carrier.usb_pid));
    }

    if !driver_families.is_empty() {
        out.push_str(&driver_family_note("        "));
        for (role, family) in &driver_families {
            push_const(
                &mut out,
                "string",
                &format!("{}_DRIVER_FAMILY", upper_snake(role)),
                &format!("\"{family}\""),
            );
        }
    }
    if !chip_selects.is_empty() {
        out.push_str(&chip_select_note("        "));
        for row in chip_selects.iter().flat_map(chip_select_rows) {
            match row {
                Row::Uint(name, value) => push_const(&mut out, "uint", &name, &value),
                _ => unreachable!("a select table is integer rows"),
            }
        }
    }

    for uart in &uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n        // -- {p}: a sercom-usart binding descriptor --\n"));
        push_const(&mut out, "uint", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", uart.sercom_base));
        if uart.irq >= 0 {
            push_const(&mut out, "uint", &format!("{p}_IRQ"), &uart.irq.to_string());
        }
        push_const(&mut out, "uint", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", uart.gclk_clkctrl_value));
        push_const(&mut out, "uint", &format!("{p}_APBC_MASK"), &format!("0x{:X}", uart.apbc_mask));
        if let Some((reg, pair)) = uart.pmux_pair {
            push_const(&mut out, "uint", &format!("{p}_PMUX_REG"), &format!("0x{reg:X}"));
            push_const(&mut out, "uint", &format!("{p}_PMUX_PAIR"), &format!("0x{pair:X}"));
        }
        for (sig, (reg, mask, value)) in [("TX", uart.pmux_tx), ("RX", uart.pmux_rx)] {
            push_const(&mut out, "uint", &format!("{p}_PMUX_{sig}_REG"), &format!("0x{reg:X}"));
            push_const(&mut out, "uint", &format!("{p}_PMUX_{sig}_MASK"), &format!("0x{mask:X}"));
            push_const(&mut out, "uint", &format!("{p}_PMUX_{sig}_VALUE"), &format!("0x{value:X}"));
        }
        push_const(&mut out, "uint", &format!("{p}_PINCFG_TX_REG"), &format!("0x{:X}", uart.pincfg_tx_reg));
        push_const(&mut out, "uint", &format!("{p}_PINCFG_RX_REG"), &format!("0x{:X}", uart.pincfg_rx_reg));
        push_const(&mut out, "uint", &format!("{p}_TXPO"), &uart.txpo.to_string());
        push_const(&mut out, "uint", &format!("{p}_RXPO"), &uart.rxpo.to_string());
        for (suffix, divisor) in &uart.bauds {
            push_const(&mut out, "uint", &format!("{p}_{suffix}"), &format!("0x{divisor:X}"));
        }
    }

    for uart in &pchctrl_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("
        // -- {p}: a sercom-usart binding descriptor on the PCHCTRL clock architecture.
        // The peripheral channel is an ADDRESS here rather than a field -- PCHCTRL[m] --
        // and WHICH APB mask register gates the instance is per-instance --
"));
        push_const(&mut out, "uint", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", uart.sercom_base));
        if uart.irq >= 0 {
            push_const(&mut out, "uint", &format!("{p}_IRQ"), &uart.irq.to_string());
        }
        push_const(&mut out, "uint", &format!("{p}_GCLK_PCHCTRL_REG"), &format!("0x{:X}", uart.gclk_pchctrl_reg));
        push_const(&mut out, "uint", &format!("{p}_GCLK_PCHCTRL_VALUE"), &format!("0x{:X}", uart.gclk_pchctrl_value));
        push_const(&mut out, "uint", &format!("{p}_APB_MASK_REG"), &format!("0x{:X}", uart.apb_mask_reg));
        push_const(&mut out, "uint", &format!("{p}_APB_MASK"), &format!("0x{:X}", uart.apb_mask));
        if let Some((reg, pair)) = uart.pmux_pair {
            push_const(&mut out, "uint", &format!("{p}_PMUX_REG"), &format!("0x{reg:X}"));
            push_const(&mut out, "uint", &format!("{p}_PMUX_PAIR"), &format!("0x{pair:X}"));
        }
        for (sig, (reg, mask, value)) in [("TX", uart.pmux_tx), ("RX", uart.pmux_rx)] {
            push_const(&mut out, "uint", &format!("{p}_PMUX_{sig}_REG"), &format!("0x{reg:X}"));
            push_const(&mut out, "uint", &format!("{p}_PMUX_{sig}_MASK"), &format!("0x{mask:X}"));
            push_const(&mut out, "uint", &format!("{p}_PMUX_{sig}_VALUE"), &format!("0x{value:X}"));
        }
        push_const(&mut out, "uint", &format!("{p}_PINCFG_TX_REG"), &format!("0x{:X}", uart.pincfg_tx_reg));
        push_const(&mut out, "uint", &format!("{p}_PINCFG_RX_REG"), &format!("0x{:X}", uart.pincfg_rx_reg));
        push_const(&mut out, "uint", &format!("{p}_TXPO"), &uart.txpo.to_string());
        push_const(&mut out, "uint", &format!("{p}_RXPO"), &uart.rxpo.to_string());
        for (suffix, divisor) in &uart.bauds {
            push_const(&mut out, "uint", &format!("{p}_{suffix}"), &format!("0x{divisor:X}"));
        }
    }

    for uart in &rp_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n        // -- {p}: a pl011 uart binding descriptor --\n"));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_const(&mut out, "uint", &format!("{p}_RESET_MASK"), &format!("0x{:X}", uart.reset_mask));
        push_const(&mut out, "uint", &format!("{p}_IO_TX_CTRL"), &format!("0x{:X}", uart.io_tx_ctrl));
        push_const(&mut out, "uint", &format!("{p}_IO_RX_CTRL"), &format!("0x{:X}", uart.io_rx_ctrl));
        if let Some((pads_tx, pads_rx)) = &uart.pads {
            push_const(&mut out, "uint", &format!("{p}_PADS_TX"), &format!("0x{pads_tx:X}"));
            push_const(&mut out, "uint", &format!("{p}_PADS_RX"), &format!("0x{pads_rx:X}"));
        }
        push_const(&mut out, "uint", &format!("{p}_FUNCSEL"), &uart.funcsel.to_string());
        push_const(&mut out, "uint", &format!("{p}_CLK_PERI_HZ"), &uart.clk_peri_hz.to_string());
        for (suffix, ibrd, fbrd) in &uart.bauds {
            push_const(&mut out, "uint", &format!("{p}_IBRD_{suffix}"), &ibrd.to_string());
            push_const(&mut out, "uint", &format!("{p}_FBRD_{suffix}"), &fbrd.to_string());
        }
    }

    for uart in &esp_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n        // -- {p}: an esp32c6 hp-uart binding descriptor --\n"));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_const(&mut out, "uint", &format!("{p}_PCR_CONF"), &format!("0x{:X}", uart.pcr_conf));
        push_const(&mut out, "uint", &format!("{p}_PCR_SCLK_CONF"), &format!("0x{:X}", uart.pcr_sclk_conf));
        push_const(&mut out, "uint", &format!("{p}_IO_MUX_TX"), &format!("0x{:X}", uart.io_mux_tx));
        push_const(&mut out, "uint", &format!("{p}_IO_MUX_RX"), &format!("0x{:X}", uart.io_mux_rx));
        push_const(&mut out, "uint", &format!("{p}_MCU_SEL"), &uart.mcu_sel.to_string());
        push_const(&mut out, "uint", &format!("{p}_SCLK_HZ"), &uart.sclk_hz.to_string());
    }

    for bus in &esp_buses {
        let p = &bus.prefix;
        out.push_str(&format!("\n        // -- {p}: an esp32c6 {} binding descriptor, its lines as GPIO numbers --\n", bus.kind));
        for (name, value) in bus.constants() {
            push_const(&mut out, "uint", &format!("{p}_{name}"), &value);
        }
    }

    for uart in &sam3x_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n        // -- {p}: a sam3x uart binding descriptor --\n"));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_const(&mut out, "uint", &format!("{p}_PID"), &uart.pid.to_string());
        push_const(&mut out, "uint", &format!("{p}_PMC_PCER_REG"), &format!("0x{:X}", uart.pmc_pcer_reg));
        push_const(&mut out, "uint", &format!("{p}_PMC_PCER_MASK"), &format!("0x{:X}", uart.pmc_pcer_mask));
        push_const(&mut out, "uint", &format!("{p}_PIO_PDR_REG"), &format!("0x{:X}", uart.pio_pdr_reg));
        push_const(&mut out, "uint", &format!("{p}_PIO_ABSR_REG"), &format!("0x{:X}", uart.pio_absr_reg));
        push_const(&mut out, "uint", &format!("{p}_PIO_MASK"), &format!("0x{:X}", uart.pio_mask));
        push_const(&mut out, "uint", &format!("{p}_PIO_FUNC"), &uart.pio_func.to_string());
        push_const(&mut out, "uint", &format!("{p}_MCK_HZ"), &uart.mck_hz.to_string());
        for (suffix, cd) in &uart.bauds {
            push_const(&mut out, "uint", &format!("{p}_BRGR_CD_{suffix}"), &cd.to_string());
        }
    }

    for irq in &st_interrupts {
        let p = &irq.prefix;
        out.push_str(&format!("\n        // -- {p}: an st-exti binding descriptor. TOKEN is opaque: the runtime carries it\n        // from the ISR to the managed side and never decodes it. Clear EXTI_PR, then read the\n        // pad's level from PORT_IDR_REG; without the clear the interrupt re-enters. --\n"));
        push_const(&mut out, "uint", &format!("{p}_TOKEN"), &irq.token.to_string());
        push_const(&mut out, "uint", &format!("{p}_EXTI_LINE"), &irq.line.to_string());
        push_const(&mut out, "uint", &format!("{p}_EXTI_LINE_MASK"), &format!("0x{:X}", irq.line_mask));
        push_const(&mut out, "uint", &format!("{p}_NVIC_POSITION"), &irq.nvic_position.to_string());
        push_const(&mut out, "uint", &format!("{p}_EXTI_BASE"), &format!("0x{:X}", irq.exti_base));
        push_const(&mut out, "uint", &format!("{p}_EXTI_PR_REG"), &format!("0x{:X}", irq.pr_reg));
        push_const(&mut out, "uint", &format!("{p}_EXTI_IMR_REG"), &format!("0x{:X}", irq.imr_reg));
        push_const(&mut out, "uint", &format!("{p}_EXTI_RTSR_REG"), &format!("0x{:X}", irq.rtsr_reg));
        push_const(&mut out, "uint", &format!("{p}_EXTI_FTSR_REG"), &format!("0x{:X}", irq.ftsr_reg));
        push_const(&mut out, "uint", &format!("{p}_PORT_IDR_REG"), &format!("0x{:X}", irq.port_idr_reg));
        push_const(&mut out, "uint", &format!("{p}_PIN_MASK"), &format!("0x{:X}", irq.pin_mask));
        push_const(&mut out, "uint", &format!("{p}_PORT_RCC_EN_REG"), &format!("0x{:X}", irq.port_rcc_en_reg));
        push_const(&mut out, "uint", &format!("{p}_PORT_RCC_EN_MASK"), &format!("0x{:X}", irq.port_rcc_en_mask));
        push_const(&mut out, "uint", &format!("{p}_SYSCFG_RCC_EN_REG"), &format!("0x{:X}", irq.syscfg_rcc_en_reg));
        push_const(&mut out, "uint", &format!("{p}_SYSCFG_RCC_EN_MASK"), &format!("0x{:X}", irq.syscfg_rcc_en_mask));
        push_const(&mut out, "uint", &format!("{p}_EXTICR_REG"), &format!("0x{:X}", irq.exticr_reg));
        push_const(&mut out, "uint", &format!("{p}_EXTICR_MASK"), &format!("0x{:X}", irq.exticr_mask));
        push_const(&mut out, "uint", &format!("{p}_EXTICR_VALUE"), &format!("0x{:X}", irq.exticr_value));
    }
    for uart in &st_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n        // -- {p}: an st-{} binding descriptor --\n", uart.block));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_const(&mut out, "uint", &format!("{p}_RCC_EN_REG"), &format!("0x{:X}", uart.rcc_en_reg));
        push_const(&mut out, "uint", &format!("{p}_RCC_EN_MASK"), &format!("0x{:X}", uart.rcc_en_mask));
        for (side, pin) in [("TX", &uart.tx), ("RX", &uart.rx)] {
            push_const(&mut out, "uint", &format!("{p}_{side}_PORT_RCC_EN_REG"), &format!("0x{:X}", pin.port_rcc_en_reg));
            push_const(&mut out, "uint", &format!("{p}_{side}_PORT_RCC_EN_MASK"), &format!("0x{:X}", pin.port_rcc_en_mask));
            push_const(&mut out, "uint", &format!("{p}_{side}_MODER_REG"), &format!("0x{:X}", pin.moder_reg));
            push_const(&mut out, "uint", &format!("{p}_{side}_MODER_MASK"), &format!("0x{:X}", pin.moder_mask));
            push_const(&mut out, "uint", &format!("{p}_{side}_MODER_VALUE"), &format!("0x{:X}", pin.moder_value));
            push_const(&mut out, "uint", &format!("{p}_{side}_AFR_REG"), &format!("0x{:X}", pin.afr_reg));
            push_const(&mut out, "uint", &format!("{p}_{side}_AFR_MASK"), &format!("0x{:X}", pin.afr_mask));
            push_const(&mut out, "uint", &format!("{p}_{side}_AFR_VALUE"), &format!("0x{:X}", pin.afr_value));
        }
        push_const(&mut out, "uint", &format!("{p}_PCLK_HZ"), &uart.pclk_hz.to_string());
        for (suffix, divisor) in &uart.bauds {
            push_const(&mut out, "uint", &format!("{p}_{suffix}"), &format!("0x{divisor:X}"));
        }
    }

    for spi in &sercom_spis {
        let p = &spi.prefix;
        if spi.plan_clock.is_some() {
            out.push_str(&format!("\n        // -- {p}: a sercom-spi binding descriptor (ONE plan: the composed clock word\n        // and the core-clock RATE, from which the driver derives BAUD) --\n"));
        } else {
            out.push_str(&format!("\n        // -- {p}: a sercom-spi binding descriptor (core-clock id UNSHIFTED: the\n        // consumer composes ID | GEN | CLKEN per its runtime-selected plan) --\n"));
        }
        push_const(&mut out, "uint", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", spi.sercom_base));
        if spi.irq >= 0 {
            push_const(&mut out, "uint", &format!("{p}_IRQ"), &spi.irq.to_string());
        }
        push_const(&mut out, "uint", &format!("{p}_APBC_MASK"), &format!("0x{:X}", spi.apbc_mask));
        push_const(&mut out, "uint", &format!("{p}_GCLK_CORE_ID"), &spi.gclk_core_id.to_string());
        if let Some((clkctrl, hz)) = spi.plan_clock {
            push_const(&mut out, "uint", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{clkctrl:X}"));
            push_const(&mut out, "uint", &format!("{p}_CORE_CLOCK_HZ"), &hz.to_string());
        }
        for (signal, pmux_reg, pmux_shift, pincfg_reg) in &spi.signals {
            let s = upper_snake(signal);
            push_const(&mut out, "uint", &format!("{p}_PMUX_{s}_REG"), &format!("0x{pmux_reg:X}"));
            push_const(&mut out, "uint", &format!("{p}_PMUX_{s}_SHIFT"), &pmux_shift.to_string());
            push_const(&mut out, "uint", &format!("{p}_PINCFG_{s}_REG"), &format!("0x{pincfg_reg:X}"));
        }
        push_const(&mut out, "uint", &format!("{p}_PMUX_FUNC"), &spi.pmux_func.to_string());
        push_const(&mut out, "uint", &format!("{p}_DOPO"), &spi.dopo.to_string());
        push_const(&mut out, "uint", &format!("{p}_DIPO"), &spi.dipo.to_string());
        push_const(&mut out, "uint", &format!("{p}_CS_PORT_BASE"), &format!("0x{:X}", spi.cs_port_base));
        push_const(&mut out, "uint", &format!("{p}_CS_PIN"), &spi.cs_pin.to_string());
        push_const(&mut out, "uint", &format!("{p}_CS_MASK"), &format!("0x{:X}", spi.cs_mask));
    }
    for i2c in &sercom_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("
        // -- {p}: a sercom-i2c binding descriptor (the CORE-CLOCK RATE, not a
        // divisor: an I2C bus speed is a runtime Configure choice) --
"));
        push_const(&mut out, "uint", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", i2c.sercom_base));
        if i2c.irq >= 0 {
            push_const(&mut out, "uint", &format!("{p}_IRQ"), &i2c.irq.to_string());
        }
        push_const(&mut out, "uint", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", i2c.gclk_clkctrl_value));
        push_const(&mut out, "uint", &format!("{p}_APBC_MASK"), &format!("0x{:X}", i2c.apbc_mask));
        push_const(&mut out, "uint", &format!("{p}_PMUX_REG"), &format!("0x{:X}", i2c.pmux_reg));
        push_const(&mut out, "uint", &format!("{p}_PMUX_PAIR"), &format!("0x{:X}", i2c.pmux_pair));
        push_const(&mut out, "uint", &format!("{p}_PINCFG_SDA_REG"), &format!("0x{:X}", i2c.pincfg_sda_reg));
        push_const(&mut out, "uint", &format!("{p}_PINCFG_SCL_REG"), &format!("0x{:X}", i2c.pincfg_scl_reg));
        push_const(&mut out, "uint", &format!("{p}_CORE_CLOCK_HZ"), &i2c.core_clock_hz.to_string());
    }
    for adc in &same54_adcs {
        let p = &adc.prefix;
        out.push_str(&format!("
        // -- {p}: a same54 adc binding descriptor. It carries the PRESCALER its generic
        // clock needs, because the part bounds the converter's clock; a CALIBRATION
        // ADDRESS, because this converter does not convert until three production values
        // are copied out of NVM; and a PMUX MASK, because one pad is muxed without
        // disturbing its neighbour --
"));
        push_const(&mut out, "uint", &format!("{p}_ADC_BASE"), &format!("0x{:X}", adc.adc_base));
        push_const(&mut out, "uint", &format!("{p}_GCLK_PCHCTRL_REG"), &format!("0x{:X}", adc.gclk_pchctrl_reg));
        push_const(&mut out, "uint", &format!("{p}_GCLK_PCHCTRL_VALUE"), &format!("0x{:X}", adc.gclk_pchctrl_value));
        push_const(&mut out, "uint", &format!("{p}_CORE_CLOCK_HZ"), &adc.core_clock_hz.to_string());
        push_const(&mut out, "uint", &format!("{p}_PRESCALER"), &adc.prescaler.to_string());
        push_const(&mut out, "uint", &format!("{p}_APB_MASK_REG"), &format!("0x{:X}", adc.apb_mask_reg));
        push_const(&mut out, "uint", &format!("{p}_APB_MASK"), &format!("0x{:X}", adc.apb_mask));
        push_const(&mut out, "uint", &format!("{p}_CALIB_REG"), &format!("0x{:X}", adc.calib_reg));
        push_const(&mut out, "uint", &format!("{p}_NVM_CALIB_AREA"), &format!("0x{:X}", adc.nvm_calib_area));
        push_const(&mut out, "uint", &format!("{p}_NVM_CALIB_LSB"), &adc.nvm_calib_lsb.to_string());
        push_const(&mut out, "uint", &format!("{p}_PMUX_REG"), &format!("0x{:X}", adc.pmux_reg));
        push_const(&mut out, "uint", &format!("{p}_PMUX_MASK"), &format!("0x{:X}", adc.pmux_mask));
        push_const(&mut out, "uint", &format!("{p}_PMUX_VALUE"), &format!("0x{:X}", adc.pmux_value));
        push_const(&mut out, "uint", &format!("{p}_PINCFG_REG"), &format!("0x{:X}", adc.pincfg_reg));
        push_const(&mut out, "uint", &format!("{p}_MUXPOS"), &adc.muxpos.to_string());
        push_const(&mut out, "uint", &format!("{p}_REFERENCE_UV"), &adc.reference_uv.to_string());
    }
    for adc in &samd21_adcs {
        let p = &adc.prefix;
        out.push_str(&format!("
        // -- {p}: a samd21 adc binding descriptor. The converter's clocks and its
        // prescaler under the default plan, then each analog pad the board wires: the
        // channel it is (its MUXPOS code) and where its PMUX nibble and PINCFG byte sit --
"));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", adc.base));
        if adc.irq >= 0 {
            push_const(&mut out, "uint", &format!("{p}_IRQ"), &adc.irq.to_string());
        }
        push_const(&mut out, "uint", &format!("{p}_APBC_MASK"), &format!("0x{:X}", adc.apbc_mask));
        push_const(&mut out, "uint", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", adc.gclk_clkctrl_value));
        push_const(&mut out, "uint", &format!("{p}_CORE_CLOCK_HZ"), &adc.core_clock_hz.to_string());
        push_const(&mut out, "uint", &format!("{p}_PRESCALER"), &adc.prescaler.to_string());
        push_const(&mut out, "uint", &format!("{p}_PMUX_FUNC"), &adc.pmux_func.to_string());
        push_const(&mut out, "uint", &format!("{p}_REFERENCE_UV"), &adc.reference_uv.to_string());
        for pad in &adc.pads {
            let s = upper_snake(&pad.name);
            push_const(&mut out, "uint", &format!("{p}_MUXPOS_{s}"), &pad.channel.to_string());
            push_const(&mut out, "uint", &format!("{p}_PMUX_{s}_REG"), &format!("0x{:X}", pad.pmux_reg));
            push_const(&mut out, "uint", &format!("{p}_PMUX_{s}_SHIFT"), &pad.pmux_shift.to_string());
            push_const(&mut out, "uint", &format!("{p}_PINCFG_{s}_REG"), &format!("0x{:X}", pad.pincfg_reg));
        }
    }
    for pwm in &samd21_pwms {
        let p = &pwm.prefix;
        out.push_str(&format!("
        // -- {p}: a samd21 pwm binding descriptor. The counter's clocks under the default plan
        // and its size, then each waveform output the board wires: the compare channel that
        // drives it and where its PMUX nibble and PINCFG byte sit --
"));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", pwm.base));
        if pwm.irq >= 0 {
            push_const(&mut out, "uint", &format!("{p}_IRQ"), &pwm.irq.to_string());
        }
        push_const(&mut out, "uint", &format!("{p}_APBC_MASK"), &format!("0x{:X}", pwm.apbc_mask));
        push_const(&mut out, "uint", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", pwm.gclk_clkctrl_value));
        push_const(&mut out, "uint", &format!("{p}_CORE_CLOCK_HZ"), &pwm.core_clock_hz.to_string());
        push_const(&mut out, "uint", &format!("{p}_COUNTER_BITS"), &pwm.counter_bits.to_string());
        push_const(&mut out, "uint", &format!("{p}_PMUX_FUNC"), &pwm.pmux_func.to_string());
        for output in &pwm.outputs {
            let s = upper_snake(&output.name);
            push_const(&mut out, "uint", &format!("{p}_CC_{s}"), &output.cc.to_string());
            push_const(&mut out, "uint", &format!("{p}_PMUX_{s}_REG"), &format!("0x{:X}", output.pmux_reg));
            push_const(&mut out, "uint", &format!("{p}_PMUX_{s}_SHIFT"), &output.pmux_shift.to_string());
            push_const(&mut out, "uint", &format!("{p}_PINCFG_{s}_REG"), &format!("0x{:X}", output.pincfg_reg));
        }
    }
    for i2c in &same54_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("
        // -- {p}: a same54 sercom-i2c binding descriptor. A CHANNEL REGISTER and a
        // MASK REGISTER, not a composed word and a bare mask: this family routes each
        // core clock through its own PCHCTRL and gates its SERCOMs from three
        // different APB masks --
"));
        push_const(&mut out, "uint", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", i2c.sercom_base));
        if i2c.irq >= 0 {
            push_const(&mut out, "uint", &format!("{p}_IRQ"), &i2c.irq.to_string());
        }
        push_const(&mut out, "uint", &format!("{p}_GCLK_PCHCTRL_REG"), &format!("0x{:X}", i2c.gclk_pchctrl_reg));
        push_const(&mut out, "uint", &format!("{p}_GCLK_PCHCTRL_VALUE"), &format!("0x{:X}", i2c.gclk_pchctrl_value));
        push_const(&mut out, "uint", &format!("{p}_APB_MASK_REG"), &format!("0x{:X}", i2c.apb_mask_reg));
        push_const(&mut out, "uint", &format!("{p}_APB_MASK"), &format!("0x{:X}", i2c.apb_mask));
        push_const(&mut out, "uint", &format!("{p}_PMUX_REG"), &format!("0x{:X}", i2c.pmux_reg));
        push_const(&mut out, "uint", &format!("{p}_PMUX_PAIR"), &format!("0x{:X}", i2c.pmux_pair));
        push_const(&mut out, "uint", &format!("{p}_PINCFG_SDA_REG"), &format!("0x{:X}", i2c.pincfg_sda_reg));
        push_const(&mut out, "uint", &format!("{p}_PINCFG_SCL_REG"), &format!("0x{:X}", i2c.pincfg_scl_reg));
        push_const(&mut out, "uint", &format!("{p}_CORE_CLOCK_HZ"), &i2c.core_clock_hz.to_string());
    }

    for spi in &pl022_spis {
        let p = &spi.prefix;
        out.push_str(&format!("\n        // -- {p}: a pl022 spi binding descriptor (rate = a runtime Configure choice\n        // from SSPCLK, like the samd21 spi BAUD -- no divisor emits) --\n"));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", spi.base));
        push_const(&mut out, "uint", &format!("{p}_RESET_MASK"), &format!("0x{:X}", spi.reset_mask));
        for (signal, io_ctrl, pads) in &spi.signals {
            let s = upper_snake(signal);
            push_const(&mut out, "uint", &format!("{p}_IO_{s}_CTRL"), &format!("0x{io_ctrl:X}"));
            push_const(&mut out, "uint", &format!("{p}_PADS_{s}"), &format!("0x{pads:X}"));
        }
        push_const(&mut out, "uint", &format!("{p}_FUNCSEL"), &spi.funcsel.to_string());
        push_const(&mut out, "uint", &format!("{p}_SSPCLK_HZ"), &spi.sspclk_hz.to_string());
    }


    for spi in &st_spis {
        let p = &spi.prefix;
        out.push_str(&format!("
        // -- {p}: an st-spi binding descriptor. NO baud emits: an SPI master's rate is a property of the ATTACHED DEVICE, and a binding names a bus. The APB rate is here and the block table states the eight prescaler codes; the driver picks --
"));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", spi.base));
        push_const(&mut out, "uint", &format!("{p}_RCC_EN_REG"), &format!("0x{:X}", spi.rcc_en_reg));
        push_const(&mut out, "uint", &format!("{p}_RCC_EN_MASK"), &format!("0x{:X}", spi.rcc_en_mask));
        for (side, pin) in [("SCK", &spi.sck), ("MISO", &spi.miso), ("MOSI", &spi.mosi)] {
            push_const(&mut out, "uint", &format!("{p}_{side}_PORT_RCC_EN_REG"), &format!("0x{:X}", pin.port_rcc_en_reg));
            push_const(&mut out, "uint", &format!("{p}_{side}_PORT_RCC_EN_MASK"), &format!("0x{:X}", pin.port_rcc_en_mask));
            push_const(&mut out, "uint", &format!("{p}_{side}_MODER_REG"), &format!("0x{:X}", pin.moder_reg));
            push_const(&mut out, "uint", &format!("{p}_{side}_MODER_MASK"), &format!("0x{:X}", pin.moder_mask));
            push_const(&mut out, "uint", &format!("{p}_{side}_MODER_VALUE"), &format!("0x{:X}", pin.moder_value));
            push_const(&mut out, "uint", &format!("{p}_{side}_AFR_REG"), &format!("0x{:X}", pin.afr_reg));
            push_const(&mut out, "uint", &format!("{p}_{side}_AFR_MASK"), &format!("0x{:X}", pin.afr_mask));
            push_const(&mut out, "uint", &format!("{p}_{side}_AFR_VALUE"), &format!("0x{:X}", pin.afr_value));
        }
        if let Some(cs) = &spi.cs {
            push_const(&mut out, "uint", &format!("{p}_CS_PORT_RCC_EN_REG"), &format!("0x{:X}", cs.port_rcc_en_reg));
            push_const(&mut out, "uint", &format!("{p}_CS_PORT_RCC_EN_MASK"), &format!("0x{:X}", cs.port_rcc_en_mask));
            push_const(&mut out, "uint", &format!("{p}_CS_MODER_REG"), &format!("0x{:X}", cs.moder_reg));
            push_const(&mut out, "uint", &format!("{p}_CS_MODER_MASK"), &format!("0x{:X}", cs.moder_mask));
            push_const(&mut out, "uint", &format!("{p}_CS_MODER_VALUE"), &format!("0x{:X}", cs.moder_value));
            push_const(&mut out, "uint", &format!("{p}_CS_BSRR_REG"), &format!("0x{:X}", cs.bsrr_reg));
            push_const(&mut out, "uint", &format!("{p}_CS_BSRR_SET"), &format!("0x{:X}", cs.bsrr_set));
            push_const(&mut out, "uint", &format!("{p}_CS_BSRR_CLEAR"), &format!("0x{:X}", cs.bsrr_clear));
        }
        push_const(&mut out, "uint", &format!("{p}_PCLK_HZ"), &spi.pclk_hz.to_string());
    }

    for i2c in &st_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("\n        // -- {p}: an st-i2c binding descriptor. Both pins are open drain --\n        // a push-pull output cannot be pulled low by the device at the other end, so an\n        // acknowledge is fought instead of seen and nothing ever answers, with the mux\n        // perfectly correct. The timing words are the manual's own compliant points at\n        // this plan's kernel rate, composed here: five counts, not a divisor --\n"));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", i2c.base));
        push_const(&mut out, "uint", &format!("{p}_RCC_EN_REG"), &format!("0x{:X}", i2c.rcc_en_reg));
        push_const(&mut out, "uint", &format!("{p}_RCC_EN_MASK"), &format!("0x{:X}", i2c.rcc_en_mask));
        for (side, pin) in [("SCL", &i2c.scl), ("SDA", &i2c.sda)] {
            push_const(&mut out, "uint", &format!("{p}_{side}_PORT_RCC_EN_REG"), &format!("0x{:X}", pin.port_rcc_en_reg));
            push_const(&mut out, "uint", &format!("{p}_{side}_PORT_RCC_EN_MASK"), &format!("0x{:X}", pin.port_rcc_en_mask));
            push_const(&mut out, "uint", &format!("{p}_{side}_MODER_REG"), &format!("0x{:X}", pin.moder_reg));
            push_const(&mut out, "uint", &format!("{p}_{side}_MODER_MASK"), &format!("0x{:X}", pin.moder_mask));
            push_const(&mut out, "uint", &format!("{p}_{side}_MODER_VALUE"), &format!("0x{:X}", pin.moder_value));
            push_const(&mut out, "uint", &format!("{p}_{side}_AFR_REG"), &format!("0x{:X}", pin.afr_reg));
            push_const(&mut out, "uint", &format!("{p}_{side}_AFR_MASK"), &format!("0x{:X}", pin.afr_mask));
            push_const(&mut out, "uint", &format!("{p}_{side}_AFR_VALUE"), &format!("0x{:X}", pin.afr_value));
        }
        push_const(&mut out, "uint", &format!("{p}_OTYPER_REG"), &format!("0x{:X}", i2c.otyper.0));
        push_const(&mut out, "uint", &format!("{p}_OTYPER_SCL_MASK"), &format!("0x{:X}", i2c.otyper.1));
        push_const(&mut out, "uint", &format!("{p}_OTYPER_SDA_MASK"), &format!("0x{:X}", i2c.otyper.2));
        push_const(&mut out, "uint", &format!("{p}_KERNEL_HZ"), &i2c.kernel_hz.to_string());
        for (suffix, word) in &i2c.timings {
            push_const(&mut out, "uint", &format!("{p}_{suffix}"), &format!("0x{word:X}"));
        }
    }
    for twi in &nrf_twis {
        let p = &twi.prefix;
        out.push_str(&format!("\n        // -- {p}: an nrf-twi binding descriptor --\n"));
        push_const(&mut out, "uint", &format!("{p}_TWI_BASE"), &format!("0x{:X}", twi.twi_base));
        push_const(&mut out, "uint", &format!("{p}_PSEL_SCL"), &format!("0x{:X}", twi.psel_scl));
        push_const(&mut out, "uint", &format!("{p}_PSEL_SDA"), &format!("0x{:X}", twi.psel_sda));
        push_const(&mut out, "uint", &format!("{p}_PIN_CNF_SCL_REG"), &format!("0x{:X}", twi.pin_cnf_scl_reg));
        push_const(&mut out, "uint", &format!("{p}_PIN_CNF_SDA_REG"), &format!("0x{:X}", twi.pin_cnf_sda_reg));
    }
    for spi in &nrf_spis {
        let p = &spi.prefix;
        out.push_str(&format!("
        // -- {p}: an nrf-spi binding descriptor --
"));
        push_const(&mut out, "uint", &format!("{p}_SPI_BASE"), &format!("0x{:X}", spi.spi_base));
        push_const(&mut out, "uint", &format!("{p}_PSEL_SCK"), &format!("0x{:X}", spi.psel_sck));
        push_const(&mut out, "uint", &format!("{p}_PSEL_MOSI"), &format!("0x{:X}", spi.psel_mosi));
        push_const(&mut out, "uint", &format!("{p}_PSEL_MISO"), &format!("0x{:X}", spi.psel_miso));
        push_const(&mut out, "uint", &format!("{p}_PIN_CNF_SCK_REG"), &format!("0x{:X}", spi.pin_cnf_sck_reg));
        push_const(&mut out, "uint", &format!("{p}_PIN_CNF_MOSI_REG"), &format!("0x{:X}", spi.pin_cnf_mosi_reg));
        push_const(&mut out, "uint", &format!("{p}_PIN_CNF_MISO_REG"), &format!("0x{:X}", spi.pin_cnf_miso_reg));
    }
    for uart in &nrf_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("
        // -- {p}: an nrf-uart binding descriptor --
"));
        push_const(&mut out, "uint", &format!("{p}_UART_BASE"), &format!("0x{:X}", uart.uart_base));
        push_const(&mut out, "uint", &format!("{p}_PSEL_TXD"), &format!("0x{:X}", uart.psel_txd));
        push_const(&mut out, "uint", &format!("{p}_PSEL_RXD"), &format!("0x{:X}", uart.psel_rxd));
        push_const(&mut out, "uint", &format!("{p}_PIN_CNF_TXD_REG"), &format!("0x{:X}", uart.pin_cnf_txd_reg));
        push_const(&mut out, "uint", &format!("{p}_PIN_CNF_RXD_REG"), &format!("0x{:X}", uart.pin_cnf_rxd_reg));
        for (suffix, word) in &uart.bauds {
            push_const(&mut out, "uint", &format!("{p}_{suffix}"), &format!("0x{word:X}"));
        }
    }

    for i2c in &dw_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("\n        // -- {p}: a dw-i2c binding descriptor (ic_clk = clk_sys on this chip; the\n        // SCL count formulas stay driver math per the official pico-sdk driver) --\n"));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", i2c.base));
        push_const(&mut out, "uint", &format!("{p}_RESET_MASK"), &format!("0x{:X}", i2c.reset_mask));
        push_const(&mut out, "uint", &format!("{p}_IO_SDA_CTRL"), &format!("0x{:X}", i2c.io_sda_ctrl));
        push_const(&mut out, "uint", &format!("{p}_IO_SCL_CTRL"), &format!("0x{:X}", i2c.io_scl_ctrl));
        push_const(&mut out, "uint", &format!("{p}_PADS_SDA"), &format!("0x{:X}", i2c.pads_sda));
        push_const(&mut out, "uint", &format!("{p}_PADS_SCL"), &format!("0x{:X}", i2c.pads_scl));
        push_const(&mut out, "uint", &format!("{p}_FUNCSEL"), &i2c.funcsel.to_string());
        push_const(&mut out, "uint", &format!("{p}_IC_CLK_HZ"), &i2c.ic_clk_hz.to_string());
    }

    if rp2350_pwm_chips > 0 {
        out.push_str("\n        // -- the PWM chips: how many the part has, the slices its pins carry, PWM chip n being\n        // slice n --\n");
        push_const(&mut out, "int", "PWM_CHIP_COUNT", &rp2350_pwm_chips.to_string());
    }

    for pwm in &rp2350_pwms {
        let p = &pwm.prefix;
        out.push_str(&format!("\n        // -- {p}: an rp2350 pwm binding descriptor: one slice of the pwm block, counting on\n        // clk_sys, and each output the board routes -- its index in the slice (0 = A, 1 = B)\n        // and its pad --\n"));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", pwm.base));
        push_const(&mut out, "uint", &format!("{p}_RESET_MASK"), &format!("0x{:X}", pwm.reset_mask));
        push_const(&mut out, "uint", &format!("{p}_SLICE"), &pwm.slice.to_string());
        push_const(&mut out, "uint", &format!("{p}_FUNCSEL"), &pwm.funcsel.to_string());
        push_const(&mut out, "uint", &format!("{p}_CLK_SYS_HZ"), &pwm.clk_sys_hz.to_string());
        for output in &pwm.outputs {
            let s = upper_snake(&output.name);
            push_const(&mut out, "uint", &format!("{p}_OUTPUT_{s}"), &output.index.to_string());
            push_const(&mut out, "uint", &format!("{p}_IO_{s}_CTRL"), &format!("0x{:X}", output.io_ctrl));
            push_const(&mut out, "uint", &format!("{p}_PADS_{s}"), &format!("0x{:X}", output.pads));
        }
    }

    for adc in &rp_adcs {
        let p = &adc.prefix;
        out.push_str(&format!("\n        // -- {p}: an rp-adc binding descriptor: the converter, the board's reference rail, and\n        // the channel map of this part's package -- each pin-fed channel's GPIO, the channels\n        // whose pad the board gives to another line or binding (RESERVED_CHANNELS, and what\n        // has each), and the twin: a second pad the board ties to a channel's own net. The\n        // calibration records are chip truth in the adc layout --\n"));
        push_const(&mut out, "uint", &format!("{p}_BASE"), &format!("0x{:X}", adc.base));
        push_const(&mut out, "uint", &format!("{p}_RESET_MASK"), &format!("0x{:X}", adc.reset_mask));
        push_const(&mut out, "uint", &format!("{p}_REFERENCE_UV"), &adc.reference_uv.to_string());
        for row in rp_adc_channel_rows(adc) {
            match row {
                Row::Uint(name, value) => push_const(&mut out, "uint", &name, &value),
                Row::Str(name, value) => push_const(&mut out, "string", &name, &format!("\"{value}\"")),
                _ => unreachable!("an rp adc channel map is integer and string rows"),
            }
        }
    }

    for clock in &rp_clocks {
        let s = &clock.plan;
        out.push_str("\n        // -- the clock plan (state-and-verify: the plan states the chosen PLL\n        // values AND the resulting rates; generation verified hz == xosc * fbdiv /\n        // (postdiv1 * postdiv2) and composed each PRIM word from the pll block fields).\n        // Every const carries the plan name as a suffix, the default plan included, so a\n        // name states which operating point it means -- a board may declare several --\n");
        push_const(&mut out, "uint", &format!("XOSC_HZ_{s}"), &clock.xosc_hz.to_string());
        push_const(&mut out, "uint", &format!("CLK_SYS_HZ_{s}"), &clock.clk_sys_hz.to_string());
        push_const(&mut out, "uint", &format!("CLK_USB_HZ_{s}"), &clock.clk_usb_hz.to_string());
        if clock.clk_adc_hz >= 0 {
            push_const(&mut out, "uint", &format!("CLK_ADC_HZ_{s}"), &clock.clk_adc_hz.to_string());
        }
        push_const(&mut out, "uint", &format!("PLL_SYS_FBDIV_{s}"), &clock.pll_sys_fbdiv.to_string());
        push_const(&mut out, "uint", &format!("PLL_SYS_PRIM_{s}"), &format!("0x{:X}", clock.pll_sys_prim));
        push_const(&mut out, "uint", &format!("PLL_USB_FBDIV_{s}"), &clock.pll_usb_fbdiv.to_string());
        push_const(&mut out, "uint", &format!("PLL_USB_PRIM_{s}"), &format!("0x{:X}", clock.pll_usb_prim));
    }

    for supply in &supplies {
        let p = &supply.prefix;
        out.push_str(&format!(
            "\n        // -- {p}: the part isolates the {} rail at reset, and this board uses it on {}.\n        // Set the gate's mask in its register, then the valid mask, before those pins are used --\n",
            supply.rail,
            supply.pads.join(", ")
        ));
        if let Some((reg, mask)) = supply.gate {
            push_const(&mut out, "uint", &format!("{p}_RCC_EN_REG"), &format!("0x{reg:X}"));
            push_const(&mut out, "uint", &format!("{p}_RCC_EN_MASK"), &format!("0x{mask:X}"));
        }
        push_const(&mut out, "uint", &format!("{p}_VALID_REG"), &format!("0x{:X}", supply.valid_reg));
        push_const(&mut out, "uint", &format!("{p}_VALID_MASK"), &format!("0x{:X}", supply.valid_mask));
    }

    let controls: Vec<(&str, &[ControlPin])> = vec![
        ("module control lines", &resolved.module_pins),
        ("on-board devices", &resolved.board.devices),
    ];
    let device_count = resolved.module_pins.len() + resolved.board.devices.len();
    push_const(&mut out, "uint", "DEVICE_COUNT", &device_count.to_string());
    for (label, pins) in controls {
        if pins.is_empty() {
            continue;
        }
        out.push_str(&format!("\n        // -- {label}: PORT group base + pin index + mask --\n"));
        for control in pins {
            if control.pin.is_empty() {
                let p = upper_snake(&control.name);
                push_const(&mut out, "uint", &format!("{p}_ADDRESS"), &format!("0x{:X}", control.address));
                continue;
            }
            let (group_base, index) = control_pin_group_base(set, &resolved.board.board, &control.pin)?;
            let p = upper_snake(&control.name);
            push_const(&mut out, "uint", &format!("{p}_PORT_BASE"), &format!("0x{group_base:X}"));
            push_const(&mut out, "uint", &format!("{p}_PIN"), &index.to_string());
            let (bank, bit) = pin_bank(index);
            push_const(&mut out, "uint", &format!("{p}_BANK"), &bank.to_string());
            push_const(&mut out, "uint", &mask_const_name(&p, bank), &format!("0x{:X}", 1u32 << bit));
            if let Some(low) = asserts_low(control) {
                push_const(&mut out, "uint", &format!("{p}_ACTIVE_LOW"), if low { "1" } else { "0" });
            }
            if let Some((up, down)) = pull_flags(control) {
                push_const(&mut out, "uint", &format!("{p}_PULL_UP"), if up { "1" } else { "0" });
                push_const(&mut out, "uint", &format!("{p}_PULL_DOWN"), if down { "1" } else { "0" });
            }
        }
    }

    let rows_at = board_fact_rows(set, resolved)?;
    for (at, row) in rows_at.iter().enumerate() {
        let documents = documents_something(&rows_at[at + 1..]);
        match row {
            Row::Blank => out.push('\n'),
            Row::Comment(comment) => push_section_comment(&mut out, "        ", if documents { "///" } else { "//" }, comment),
            Row::Uint(name, value) => push_const(&mut out, "uint", name, value),
            Row::Int(name, value) => push_const(&mut out, "int", name, value),
            Row::Str(name, value) => push_const(&mut out, "string", name, &format!("\"{value}\"")),
        }
    }

    finish_class(&mut out)?;
    Ok(out)
}

/// A control pin's GPIO-group row base + pin index. The rp-family's bank-less GP pins are driven
/// through the SIO block (the vendor's own instance name, base SIO 0xd0000000).
///
/// Every other family resolves a lettered or numbered port by name, and the name is the vendor's.
/// Microchip and Nordic call a GPIO group a PORT (`porta`, `port0`); ST calls it a GPIO (`gpioa`).
/// Both spellings mean the same thing, and an instance row keeps whichever name the part's own
/// manual uses rather than taking one vendor's word across all of them, so both are accepted. The
/// alternative is renaming a family's rows, which moves every emitted `PORTA_BASE` / `GPIOA_BASE`
/// constant and every driver that reads one -- a spelling preference paid for in published names.
///
/// Neither field predicts the other, so a row cannot be found from its block alone: Nordic's ports
/// place a block called `gpio` and are named `port0` and `port1`. A family that spells a group a
/// third way is a row here, and the error below names both spellings it looked for.
/// A GPIO row's BANK and the bit within it, from the pin index its group base is paired with.
///
/// A mask is only meaningful against the register set a consumer writes, and a part whose pins
/// outrun one 32-bit register has more than one such set. On such a part `1 << 45` is not a mask at
/// all: it is a number no register has a bit for. So the index splits, and the bank is emitted
/// beside the mask so a consumer can tell which set the bits belong to.
///
/// What a bank means is the chip family's to say, and two families can answer differently. Where a
/// port's base address already separates the banks -- one address for port A, another for port B --
/// every row is bank 0 and the field carries no information. Where one peripheral block serves
/// every pin and reaches the upper ones through a second set of registers, the bank is what selects
/// that set. Acting on the field needs the family's register map, which is what `csp/` carries.
pub(crate) fn pin_bank(index: u32) -> (u32, u32) {
    (index / 32, index % 32)
}

/// The name a row's mask constant takes: `<NAME>_MASK` in bank 0, and `<NAME>_BANK<n>_MASK` in any
/// other bank.
///
/// The asymmetry is deliberate and is the point. A consumer written for the ordinary case does
/// `write(PORT_BASE + OUTSET, MASK)`. If a row in a second bank also published `<NAME>_MASK`, that
/// code would compile, run, and write the wrong register with a plausible-looking value. Under this
/// rule it fails to COMPILE against such a row instead, which is the loud direction. The bank
/// appears in the name as well as in its own constant, so the two cannot drift apart.
pub(crate) fn mask_const_name(prefix: &str, bank: u32) -> String {
    if bank == 0 { format!("{prefix}_MASK") } else { format!("{prefix}_BANK{bank}_MASK") }
}

fn control_pin_group_base(set: &FamilySet, board: &str, pin: &str) -> Result<(i64, u32), String> {
    let Some((port, index)) = split_pin(pin) else {
        return Err(format!("{board}: bad control pin {pin}"));
    };
    if port == 'g' && set.family.starts_with("rp") {
        let base = set
            .instances
            .value("sio", "base")
            .ok_or_else(|| format!("{board}: no instance row for 'sio'"))?;
        return Ok((base, index));
    }
    if let Some(row) = set.instances.rows.iter().find(|row| row.port_char() == Some(port)) {
        if let Some(base) = set.instances.value(&row.name, "base") {
            return Ok((base, index));
        }
    }
    let spellings = [format!("port{port}"), format!("gpio{port}")];
    for group in &spellings {
        if let Some(base) = set.instances.value(group, "base") {
            return Ok((base, index));
        }
    }
    Err(format!(
        "{board}: no instance row for '{}' or '{}', and no instance declares `port` for the group \
         control pin {pin} needs. A family whose ports are named neither way states which instance \
         is which port as DATA rather than growing this list.",
        spellings[0], spellings[1]
    ))
}


/// Writes a generated Rust module's header as an INNER DOC comment (`//!`), not a plain `//`.
///
/// An inner doc comment binds the banner to the module: the DO-NOT-EDIT notice and the line saying
/// how to regenerate the file are the one thing a reader must see before touching it, and a marker
/// that can be separated from the constants is a warning that can go missing while they stay.
/// The memory-region facts a board emits, as one ordered row list the typed emitters share.
///
/// A board's `[memory]` record is emitted rather than merely validated against the linker
/// scripts. A region has more in it than a size, and every
/// part of it is something firmware would otherwise hand-type: where the region appears, how much
/// of it is reachable, and which controller must be running first.
///
/// An absent `_BASE` means the chip's own fixed window, which is chip truth and not the board's to
/// repeat. An absent `_CONTROLLER` means the chip maps the region with no help.
fn board_fact_rows(set: &FamilySet, resolved: &ResolvedBoard) -> Result<Vec<Row>, String> {
    let mut rows = memory_rows(set, resolved)?;
    rows.extend(discriminator_rows(&resolved.board));
    rows.extend(connector_rows(set, resolved)?);
    Ok(rows)
}

/// The sockets a removable module plugs into: which standard each follows, which buses it brings
/// out whole, and which single lines it brings out by name.
///
/// A bus is emitted as its role and a line as its port wiring, because those are the two different
/// things a program needs. Reaching a module across a bus means opening the role the socket names;
/// driving a socket's chip select or reading its interrupt means writing one bit of one port, and
/// the base, index and mask for that are derived here rather than hand-composed by a driver.
///
/// A pin brought out here is EXPOSED, not owned. The same wire may carry a binding and reach a
/// socket, which is the ordinary case rather than a conflict.
fn connector_rows(set: &FamilySet, resolved: &ResolvedBoard) -> Result<Vec<Row>, String> {
    let mut rows = Vec::new();
    if resolved.board.connectors.is_empty() {
        return Ok(rows);
    }
    section(
        &mut rows,
        "-- connectors: the sockets a removable module plugs into. The socket is board truth --\n\
         it is on the schematic and identical on every unit -- and what is plugged into it is not,\n\
         so no row here names a module. A socket brings out whole BUSES, each named by the binding\n\
         role that serves it, and single LINES, each named by the standard's own name for that\n\
         position and carrying the port wiring a driver needs to drive it. Which of a socket's\n\
         protocols an attached module speaks is a property of the module, so a board that offers\n\
         several states all of them and chooses none --"
            .to_string(),
    );
    uint(&mut rows, "CONNECTOR_COUNT".to_string(), resolved.board.connectors.len().to_string());
    for connector in &resolved.board.connectors {
        let prefix = format!("CONNECTOR_{}", upper_snake(&connector.name));
        text(&mut rows, format!("{prefix}_STANDARD"), &connector.standard);
        for bus in &connector.buses {
            text(&mut rows, format!("{prefix}_{}_ROLE", upper_snake(&bus.signal)), &bus.role);
        }
        for line in &connector.pins {
            let (group_base, index) =
                control_pin_group_base(set, &resolved.board.board, &line.pin)?;
            let at = format!("{prefix}_{}", upper_snake(&line.signal));
            uint(&mut rows, format!("{at}_PORT_BASE"), format!("0x{group_base:X}"));
            uint(&mut rows, format!("{at}_PIN"), index.to_string());
            let (bank, bit) = pin_bank(index);
            uint(&mut rows, format!("{at}_BANK"), bank.to_string());
            uint(&mut rows, mask_const_name(&at, bank), format!("0x{:X}", 1u32 << bit));
        }
    }
    Ok(rows)
}

/// What can be read from an attached board to confirm it is the one an image assumed.
///
/// Emitted as VALUES rather than left in the file, because the program that takes the readings is
/// not the program that holds this table: a discriminator names the claim it reaches, the rung a
/// successful read of its kind can establish, and the answer that confirms.
fn discriminator_rows(board: &BoardTable) -> Vec<Row> {
    let mut rows = Vec::new();
    if board.discriminators.is_empty() {
        return rows;
    }
    section(
        &mut rows,
        "-- discriminators: what an attached board can be asked to confirm it is the board an\n\
         image was built for. A chip identity register cannot answer this on its own, because the\n\
         parts that separate one board from its sibling are soldered outside the die and a bare\n\
         board answers the same identity as a populated one. So each row names the CLAIM it\n\
         reaches -- `part`, or `memory:<region>` -- alongside the rung a successful read of its\n\
         kind establishes: `identified` (it answered its identity register) or `exercised` (it\n\
         produced measurements a driver decoded). A region's ACCESSIBLE size is reachable only at\n\
         `exercised`: an identity read reports the fitted device, and a board may wire less of a\n\
         device than it holds --"
            .to_string(),
    );
    uint(&mut rows, "DISCRIMINATOR_COUNT".to_string(), board.discriminators.len().to_string());
    for row in &board.discriminators {
        let prefix = format!("DISCRIMINATOR_{}", upper_snake(&row.name));
        text(&mut rows, format!("{prefix}_CONFIRMS"), &row.confirms);
        text(&mut rows, format!("{prefix}_VALIDATION"), &row.validation);
        uint(&mut rows, format!("{prefix}_EXPECT"), format!("0x{:X}", row.expect));
        text(&mut rows, format!("{prefix}_READS"), &row.reads);
    }
    rows
}

fn memory_rows(set: &FamilySet, resolved: &ResolvedBoard) -> Result<Vec<Row>, String> {
    let board = &resolved.board;
    let mut rows = Vec::new();
    if board.memory.is_empty() {
        return Ok(rows);
    }
    section(
        &mut rows,
        "-- memory regions the board fits: SIZE is what a program may reach, which a device's own\nsize may exceed; a region with a CONTROLLER does not exist until that instance is brought\nup, and touching it first is a bus fault rather than a wrong value --".to_string(),
    );
    uint(&mut rows, "MEMORY_REGION_COUNT".to_string(), board.memory.len().to_string());
    for region in &board.memory {
        let prefix = format!("MEMORY_{}", upper_snake(&region.name));
        text(&mut rows, format!("{prefix}_KIND"), &region.kind);
        if region.base >= 0 {
            uint(&mut rows, format!("{prefix}_BASE"), format!("0x{:X}", region.base));
        }
        uint(&mut rows, format!("{prefix}_SIZE"), format!("0x{:X}", region.size));
        if region.device_size >= 0 && region.device_size != region.size {
            uint(&mut rows, format!("{prefix}_DEVICE_SIZE"), format!("0x{:X}", region.device_size));
        }
        if !region.controller.is_empty() {
            text(&mut rows, format!("{prefix}_CONTROLLER"), &region.controller);
        }
        if !region.part.is_empty() {
            text(&mut rows, format!("{prefix}_PART"), &region.part);
        }
        uint(&mut rows, format!("{prefix}_OPTIONAL"), u32::from(region.optional).to_string());
    }
    for region in &board.memory {
        rows.extend(memory_device_rows(set, resolved, region)?);
    }
    Ok(rows)
}

/// The block a region's controller instance places, when the region names one AND the family has
/// a table for it. A region may legally name a controller the family places without a block table
/// -- that is the state this family's two memory controllers were in until a driver needed them
/// -- so an absent table is "nothing to derive", never an error.
fn region_block<'a>(set: &'a FamilySet, region: &MemoryRegion) -> Option<&'a BlockTable> {
    let row = set.instances.row(&region.controller)?;
    set.block(&row.block, "")
}

/// One region's FITTED-DEVICE emission: the configuration words its controller has to be told,
/// derived here rather than written down.
///
/// This is where the third stratum shows itself. A bring-up has three kinds of fact in it and
/// only two of them have a home in the file that states them:
///
/// * the ORDER is chip truth and rides the controller's block table;
/// * the DEVICE SHAPE is board truth and rides the region below;
/// * and some of the numbers are neither -- they are properties of a device AT A CLOCK, wrong at
///   every other operating point, so neither may be a bare constant. A baud
///   divisor is derived from a (carrier, plan) pair and never stated; a refresh count is derived
///   from a (device, plan) pair for exactly the same reason.
///
/// One of them cannot even be derived. A quad-SPI read's dummy-cycle count covers the device's
/// internal latency in TIME, so no formula over the chip's facts and the board's facts produces
/// it -- and a wrong count does not fail, it shifts every byte and returns plausible garbage. So
/// the emission carries the range a driver walks and the count that was MEASURED, named for the
/// plan it was measured under, and the driver asks the part.
fn memory_device_rows(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    region: &MemoryRegion,
) -> Result<Vec<Row>, String> {
    let board = &resolved.board.board;
    let mut rows = Vec::new();
    if region.device.is_empty() && region.reads.is_empty() && region.window.is_empty() {
        return Ok(rows);
    }
    let prefix = format!("MEMORY_{}", upper_snake(&region.name));
    let Some(block) = region_block(set, region) else {
        return Err(format!(
            "{board}: region '{}' states a fitted device, but its controller '{}' has no block table to configure -- the shape has nowhere to be written",
            region.name, region.controller
        ));
    };

    if !region.window.is_empty() {
        let Some(window) = block.constant(&region.window) else {
            return Err(format!(
                "{board}: region '{}' names window constant '{}', which block '{}' does not declare",
                region.name, region.window, block.block
            ));
        };
        if window != region.base {
            return Err(format!(
                "{board}: region '{}' states base 0x{:X} but block '{}' puts {} at 0x{:X} -- one number, two statements, and they disagree",
                region.name, region.base, block.block, region.window, window
            ));
        }
    }

    match block.block.as_str() {
        "quadspi" => quadspi_device_rows(resolved, region, block, &prefix, &mut rows)?,
        "fmc" => fmc_device_rows(resolved, region, block, &prefix, &mut rows)?,
        other => {
            return Err(format!(
                "{board}: region '{}' is brought up by a '{other}' controller, which has no device-shape derivation yet -- add its path before a board states one",
                region.name
            ));
        }
    }
    Ok(rows)
}

/// A region's required device facts, refused by NAME when one is missing. The set is per
/// controller because what an SDRAM is and what a NOR flash is are different questions, and
/// stating that in the reader would put the knowledge two files away from the arithmetic.
fn require_facts(
    board: &str,
    region: &MemoryRegion,
    required: &[&str],
) -> Result<(), String> {
    for key in required {
        if region.fact(key).is_none() {
            return Err(format!(
                "{board}: region '{}' states no '{key}' -- its controller cannot be configured without it",
                region.name
            ));
        }
    }
    for (key, _) in &region.device {
        if !required.contains(&key.as_str()) {
            return Err(format!(
                "{board}: region '{}' states device fact '{key}', which its controller does not take",
                region.name
            ));
        }
    }
    Ok(())
}

/// The AHB rate the default plan runs at -- what both memory controllers divide down from.
fn hclk_hz(resolved: &ResolvedBoard, plan: &Plan) -> Result<i64, String> {
    plan.rate("hclk_hz").ok_or_else(|| {
        format!(
            "{}: plan '{}' states no hclk_hz -- a memory controller's own clock is derived from the bus clock, so the point has to state it",
            resolved.board.board, plan.name
        )
    })
}

fn quadspi_device_rows(
    resolved: &ResolvedBoard,
    region: &MemoryRegion,
    block: &BlockTable,
    prefix: &str,
    rows: &mut Vec<Row>,
) -> Result<(), String> {
    let board = &resolved.board.board;
    require_facts(board, region, &["identity", "address_bits", "chip_select_high_cycles", "clock_idle"])?;
    let fact = |key: &str| region.fact(key).expect("required above");

    let fitted = region.fitted_size();
    if fitted <= 0 || fitted & (fitted - 1) != 0 {
        return Err(format!(
            "{board}: region '{}' is 0x{fitted:X} bytes, which is not a power of two -- the controller states a device's size as an exponent and cannot express this",
            region.name
        ));
    }
    let fsize = i64::from(fitted.trailing_zeros()) - 1;
    let dcr = block.place("DCR", "FSIZE", fsize)?
        | block.place("DCR", "CSHT", fact("chip_select_high_cycles") - 1)?
        | block.place("DCR", "CKMODE", fact("clock_idle"))?;

    section(rows, format!(
        "-- the flash fitted to '{}': what the controller must be told about the DEVICE, as\nopposed to how the controller itself is brought up (which is chip truth and lives in the\nblock layout). FSIZE is derived from the size above rather than stated beside it --\n2^(FSIZE+1) bytes -- so a size and an exponent cannot drift apart --",
        region.name
    ));
    uint(rows, format!("{prefix}_DEVICE_ID"), format!("0x{:X}", fact("identity")));
    uint(rows, format!("{prefix}_ADDRESS_BITS"), fact("address_bits").to_string());
    uint(rows, format!("{prefix}_FSIZE"), fsize.to_string());
    uint(rows, format!("{prefix}_DCR"), format!("0x{dcr:X}"));

    if region.reads.is_empty() {
        return Ok(());
    }
    section(rows, format!(
        "-- read configurations. Each word below is a complete command except two fields, and\nwhich two is the point: the functional mode is the driver's choice (indirect or\nmemory-mapped, both in the block layout), and the dummy count is the part's answer.\nA dummy phase covers the device's internal latency in time, so the cycles that cover it\nfall with the interface clock -- and a wrong count does not fail, it shifts every byte\nand returns plausible garbage. Walk the range and keep the first count that reads back a\npayload you already know; the anchors below say what this board answered, and at what --"
    ));
    uint(rows, format!("{prefix}_READ_CONFIGURATIONS"), region.reads.len().to_string());
    uint(rows, format!("{prefix}_DUMMY_MIN"), block.constant("CCR_DCYC_MIN").unwrap_or(0).to_string());
    uint(rows, format!("{prefix}_DUMMY_MAX"), block.constant("CCR_DCYC_MAX").unwrap_or(0).to_string());

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let hclk = hclk_hz(resolved, plan)?;
    let lines = |what: &str, count: i64| -> Result<i64, String> {
        match count {
            1 => block.constant("CCR_MODE_SINGLE"),
            2 => block.constant("CCR_MODE_DUAL"),
            4 => block.constant("CCR_MODE_QUAD"),
            _ => None,
        }
        .ok_or_else(|| format!("{board}: region '{}' states {what} on {count} lines, which the controller has no encoding for", region.name))
    };
    for read in &region.reads {
        if read.name.is_empty() {
            return Err(format!("{board}: region '{}' has a read configuration with no name", region.name));
        }
        for (what, value) in [
            ("instruction", read.instruction),
            ("instruction_lines", read.instruction_lines),
            ("address_lines", read.address_lines),
            ("data_lines", read.data_lines),
            ("clock_hz", read.clock_hz),
            ("dummy", read.dummy),
        ] {
            if value < 0 {
                return Err(format!(
                    "{board}: region '{}' read '{}' states no {what}",
                    region.name, read.name
                ));
            }
        }
        let read_prefix = format!("{prefix}_{}", upper_snake(&read.name));
        let address_size = (read.address_lines > 0).then_some(()).and(match region.fact("address_bits") {
            Some(24) => block.constant("CCR_ADSIZE_24"),
            Some(32) => block.constant("CCR_ADSIZE_32"),
            Some(16) => block.constant("CCR_ADSIZE_16"),
            Some(8) => block.constant("CCR_ADSIZE_8"),
            _ => None,
        }).ok_or_else(|| format!(
            "{board}: region '{}' states {} address bits, which the controller has no size encoding for",
            region.name, region.fact("address_bits").unwrap_or(-1)
        ))?;
        let phases = block.place("CCR", "INSTRUCTION", read.instruction)?
            | block.place("CCR", "IMODE", lines("its instruction", read.instruction_lines)?)?
            | block.place("CCR", "ADMODE", lines("an address", read.address_lines)?)?
            | block.place("CCR", "ADSIZE", address_size)?
            | block.place("CCR", "DMODE", lines("its data", read.data_lines)?)?;
        if read.clock_hz <= 0 || hclk % read.clock_hz != 0 {
            return Err(format!(
                "{board}: region '{}' read '{}' is qualified at {} Hz, which {hclk} Hz does not divide exactly -- the controller can only halve, third, quarter (and so on) the bus clock",
                region.name, read.name, read.clock_hz
            ));
        }
        uint(rows, format!("{read_prefix}_INSTRUCTION"), format!("0x{:X}", read.instruction));
        uint(rows, format!("{read_prefix}_CCR_PHASES"), format!("0x{phases:X}"));
        uint(rows, format!("{read_prefix}_PRESCALER_{}", upper_snake(&plan.name)), (hclk / read.clock_hz - 1).to_string());
        uint(rows, format!("{read_prefix}_CLOCK_HZ_{}", upper_snake(&plan.name)), read.clock_hz.to_string());
        uint(rows, format!("{read_prefix}_DUMMY_{}", upper_snake(&plan.name)), read.dummy.to_string());
        if read.dummy_datasheet >= 0 {
            uint(rows, format!("{read_prefix}_DUMMY_DATASHEET"), read.dummy_datasheet.to_string());
        }
    }
    Ok(())
}

fn fmc_device_rows(
    resolved: &ResolvedBoard,
    region: &MemoryRegion,
    block: &BlockTable,
    prefix: &str,
    rows: &mut Vec<Row>,
) -> Result<(), String> {
    let board = &resolved.board.board;
    require_facts(board, region, &[
        "bank", "column_bits", "row_bits", "banks", "data_bits", "device_data_bits", "cas_latency",
        "sdclk_hclk_periods", "read_burst", "mode_register", "refresh_period_ns", "refresh_rows",
        "refresh_burst", "settle_us",
        "tmrd_ns", "txsr_ns", "tras_ns", "trc_ns", "twr_ns", "trp_ns", "trcd_ns",
    ])?;
    let fact = |key: &str| region.fact(key).expect("required above");

    let cells = 1i64 << (fact("row_bits") + fact("column_bits"));
    let accessible = cells * fact("banks") * fact("data_bits") / 8;
    if accessible != region.size {
        return Err(format!(
            "{board}: region '{}' is {} rows x {} columns x {} banks x {} bits = 0x{accessible:X} bytes, but states size 0x{:X}",
            region.name, 1i64 << fact("row_bits"), 1i64 << fact("column_bits"), fact("banks"), fact("data_bits"), region.size
        ));
    }
    let fitted = cells * fact("banks") * fact("device_data_bits") / 8;
    if fitted != region.fitted_size() {
        return Err(format!(
            "{board}: region '{}' fits a {} bit device = 0x{fitted:X} bytes, but states device_size 0x{:X}",
            region.name, fact("device_data_bits"), region.fitted_size()
        ));
    }

    let encoded = |what: &str, name: String| -> Result<i64, String> {
        block.constant(&name).ok_or_else(|| format!(
            "{board}: region '{}' states {what}, which block '{}' has no '{name}' encoding for",
            region.name, block.block
        ))
    };
    let geometry_register = if fact("bank") == 2 { "SDCR2" } else { "SDCR1" };
    let geometry = block.place(geometry_register, "NC", encoded("its column count", format!("SDCR_NC_{}_COLUMN_BITS", fact("column_bits")))?)?
        | block.place(geometry_register, "NR", encoded("its row count", format!("SDCR_NR_{}_ROW_BITS", fact("row_bits")))?)?
        | block.place(geometry_register, "MWID", encoded("its bus width", format!("SDCR_MWID_{}", fact("data_bits")))?)?
        | block.place(geometry_register, "NB", encoded("its internal bank count", match fact("banks") { 4 => "SDCR_NB_FOUR".to_string(), _ => "SDCR_NB_TWO".to_string() })?)?
        | block.place(geometry_register, "CAS", encoded("its CAS latency", format!("SDCR_CAS_{}", fact("cas_latency")))?)?;
    let controller = block.place("SDCR1", "SDCLK", encoded("its clock period", format!("SDCR_SDCLK_HCLK_PERIODS_{}", fact("sdclk_hclk_periods")))?)?
        | block.place("SDCR1", "RBURST", fact("read_burst"))?;
    let sdcr1 = if fact("bank") == 2 { controller } else { geometry | controller };

    let target = match fact("bank") {
        1 => block.place("SDCMR", "CTB1", 1)?,
        2 => block.place("SDCMR", "CTB2", 1)?,
        other => return Err(format!("{board}: region '{}' names SDRAM bank {other}; the controller has two", region.name)),
    };
    let command = |mode: &str, extra: i64| -> Result<i64, String> {
        let value = block.constant(mode).ok_or_else(|| format!("{board}: block '{}' has no '{mode}'", block.block))?;
        Ok(block.place("SDCMR", "MODE", value)? | target | extra)
    };

    let plan = resolved.board.default_plan().expect("validated: exactly one default plan");
    let hclk = hclk_hz(resolved, plan)?;
    let sdclk = hclk / fact("sdclk_hclk_periods");
    let margin = block.constant("SDRTR_COUNT_MARGIN").unwrap_or(0);
    let floor = block.constant("SDRTR_COUNT_MIN").unwrap_or(0);
    let period_cycles = fact("refresh_period_ns") * sdclk / (fact("refresh_rows") * 1_000_000_000);
    let count = period_cycles - margin;
    if count < floor {
        return Err(format!(
            "{board}: region '{}' refreshes every {period_cycles} cycles at {sdclk} Hz, which leaves {count} after the controller's {margin}-cycle margin -- below the {floor} it requires. The clock is too slow for this device's retention time",
            region.name
        ));
    }
    let cycles = |key: &str| -> Result<i64, String> {
        let ns = fact(key);
        if ns <= 0 {
            return Err(format!("{board}: region '{}' states {key} = {ns}; a timing is a positive minimum", region.name));
        }
        Ok((ns * sdclk + 999_999_999) / 1_000_000_000)
    };
    let timing_register = if fact("bank") == 2 { "SDTR2" } else { "SDTR1" };
    let timing = |register: &str, field: &str, key: &str| -> Result<i64, String> {
        block.place(register, field, cycles(key)? - 1)
    };
    let bank_timings = timing(timing_register, "TMRD", "tmrd_ns")?
        | timing(timing_register, "TXSR", "txsr_ns")?
        | timing(timing_register, "TRAS", "tras_ns")?
        | timing(timing_register, "TWR", "twr_ns")?
        | timing(timing_register, "TRCD", "trcd_ns")?;
    let controller_timings = timing("SDTR1", "TRC", "trc_ns")? | timing("SDTR1", "TRP", "trp_ns")?;
    let sdtr1 = if fact("bank") == 2 { controller_timings } else { bank_timings | controller_timings };

    let (twr, tras, trc, trcd, trp) =
        (cycles("twr_ns")?, cycles("tras_ns")?, cycles("trc_ns")?, cycles("trcd_ns")?, cycles("trp_ns")?);
    for (floor, how) in [(tras - trcd, "TRAS - TRCD"), (trc - trcd - trp, "TRC - TRCD - TRP")] {
        if twr < floor {
            return Err(format!(
                "{board}: region '{}' derives TWR {twr} cycles, below the {floor} the manual requires ({how}) at this plan's {sdclk} Hz memory clock -- raise twr_ns to at least {} ns",
                region.name,
                (floor - 1) * 1_000_000_000 / sdclk + 1
            ));
        }
    }

    let forbidden = cycles("twr_ns")? + cycles("trp_ns")? + cycles("trc_ns")? + cycles("trcd_ns")? + 4;
    if count == forbidden {
        return Err(format!(
            "{board}: region '{}' derives refresh count {count}, which is exactly TWR + TRP + TRC + TRCD + 4 at this plan's {sdclk} Hz memory clock -- the one value the manual forbids",
            region.name
        ));
    }

    section(rows, format!(
        "-- the SDRAM fitted to '{}': the shape its controller has to be told. The geometry and\nthe two sizes above are one fact stated twice and are checked against each other --\nrows x columns x banks x width IS the size, and a column count off by one halves the\nmemory, aliases every address above the first row, and passes a write-then-read --",
        region.name
    ));
    uint(rows, format!("{prefix}_BANK"), fact("bank").to_string());
    uint(rows, format!("{prefix}_SDCR1"), format!("0x{sdcr1:X}"));
    if fact("bank") == 2 {
        uint(rows, format!("{prefix}_SDCR2"), format!("0x{geometry:X}"));
    }
    uint(rows, format!("{prefix}_SDCMR_CLOCK_ENABLE"), format!("0x{:X}", command("SDCMR_MODE_CLOCK_ENABLE", 0)?));
    uint(rows, format!("{prefix}_SDCMR_PRECHARGE_ALL"), format!("0x{:X}", command("SDCMR_MODE_PRECHARGE_ALL", 0)?));
    uint(rows, format!("{prefix}_SDCMR_AUTO_REFRESH"), format!("0x{:X}", command("SDCMR_MODE_AUTO_REFRESH", block.place("SDCMR", "NRFS", fact("refresh_burst") - 1)?)?));
    uint(rows, format!("{prefix}_SDCMR_LOAD_MODE"), format!("0x{:X}", command("SDCMR_MODE_LOAD_MODE", block.place("SDCMR", "MRD", fact("mode_register"))?)?));
    uint(rows, format!("{prefix}_SETTLE_US"), fact("settle_us").to_string());
    section(rows, format!(
        "-- and the numbers that are NOT constants of anything. Each is derived from a formula\nthat is the CHIP's, a specification that is the DEVICE's, and a clock that is this PLAN's\n-- write any one of the three down and it is wrong at the other two's next value. They\ncarry the plan's name for that reason. The timings round UP, because a timing is a floor:\na cycle short is a violation and a cycle long is only throughput --"
    ));
    uint(rows, format!("{prefix}_SDCLK_HZ_{}", upper_snake(&plan.name)), sdclk.to_string());
    uint(rows, format!("{prefix}_REFRESH_COUNT_{}", upper_snake(&plan.name)), count.to_string());
    uint(rows, format!("{prefix}_SDRTR_{}", upper_snake(&plan.name)), format!("0x{:X}", block.place("SDRTR", "COUNT", count)?));
    uint(rows, format!("{prefix}_SDTR1_{}", upper_snake(&plan.name)), format!("0x{sdtr1:X}"));
    if fact("bank") == 2 {
        uint(rows, format!("{prefix}_SDTR2_{}", upper_snake(&plan.name)), format!("0x{bank_timings:X}"));
    }
    Ok(())
}

fn emit_rust_header(out: &mut String, what: &str, sources: &[String], regen: &str) {
    out.push_str(&format!(
        "//! GENERATED by lamella-bsp-gen from {list} -- DO NOT EDIT.\n//! Regenerate: {regen}\n//!\n//! {what}\n",
        list = sources.join(" + "),
        what = what.replace("\n//", "\n//!"),
    ));
}

fn push_rust_const(out: &mut String, kind: &str, name: &str, value: &str) {
    out.push_str(&format!("pub const {name}: {kind} = {value};\n"));
}

/// Emits the interrupt handler BODY for each NVIC vector this board binds a line on.
///
/// Rust only, and that is the point of the split. The constants above go to every language,
/// because a host tool, a driver and a test all describe the same board; a handler runs on the
/// part, in native code, so there is exactly one language it can be written in.
///
/// One function per vector rather than per binding, because the vendor's grouping is data: three
/// vectors cover sixteen lines here, so a single entry can find several of this board's lines
/// pending, and a per-binding function would leave the caller to rediscover which of them share an
/// entry. Grouping here is a lookup over the emission list, not a rule about ranges.
///
/// The body is generated rather than left to each board's firmware for one reason: clearing the
/// pending bit is not optional and the register, the offset and the bit are per-chip facts. A
/// hand-written handler that forgot the write would not fail visibly -- it would re-enter forever.
fn push_rust_isr_bodies(out: &mut String, interrupts: &[StInterruptEmission]) {
    let mut vectors: Vec<i64> = interrupts.iter().map(|irq| irq.nvic_position).collect();
    vectors.sort_unstable();
    vectors.dedup();

    for vector in vectors {
        let bound: Vec<&StInterruptEmission> =
            interrupts.iter().filter(|irq| irq.nvic_position == vector).collect();
        let roles = bound.iter().map(|irq| irq.role.as_str()).collect::<Vec<_>>().join(", ");

        out.push_str(&format!(
            "\n/// Takes one pending interrupt line this board has bound on NVIC position {vector}: clears the\n\
             /// line, reads the pad's level, and answers `(token, level)`, or `None` when no line of this\n\
             /// board's is pending there.\n\
             ///\n\
             /// The line is cleared before the pad is read, which is the order `lamella_isr_notify` asks of\n\
             /// its caller: an edge that lands during the read pends the line again and enters the vector\n\
             /// once more, so the last level reported always matches the pad, at the cost of an occasional\n\
             /// duplicate. Reading first would let the clear erase that edge. The pending register is\n\
             /// write-one-to-clear, so a handler that returns without writing its line's bit is re-entered\n\
             /// immediately.\n\
             ///\n\
             /// Call it in a loop, from the vector for NVIC position {vector}. One entry can find several bound\n\
             /// lines pending, and each carries its own token:\n\
             ///\n\
             /// ```text\n\
             /// #[unsafe(no_mangle)]\n\
             /// pub extern \"C\" fn exti_isr() {{\n\
             ///     while let Some((token, level)) = unsafe {{ board::isr_vector_{vector}_take() }} {{\n\
             ///         unsafe {{ lamella_isr_notify(token, level) }};\n\
             ///     }}\n\
             /// }}\n\
             /// ```\n\
             ///\n\
             /// The token travels whole and is never decoded on the way: the runtime carries it to the\n\
             /// managed side and hands it back to the driver, which is the only place that knows it means\n\
             /// a pin. That is what keeps the pad-to-line-to-vector mapping here and out of the runtime.\n\
             ///\n\
             /// It answers only the lines this board bound -- here, {roles}. A line the firmware enabled for\n\
             /// its own use can share this vector and is neither reported nor cleared, because clearing a\n\
             /// line this board did not bind would swallow that firmware's interrupt in silence. Such a\n\
             /// firmware clears its own line in the same handler.\n\
             ///\n\
             /// # Safety\n\
             /// Reads the pad's input register, and reads and writes the pending register, through raw\n\
             /// MMIO. Call it only from the interrupt vector for NVIC position {vector}.\n\
             pub unsafe fn isr_vector_{vector}_take() -> Option<(u32, u8)> {{\n"
        ));

        for irq in &bound {
            let p = &irq.prefix;
            out.push_str(&format!(
                "    let pending = unsafe {{ core::ptr::read_volatile({p}_EXTI_PR_REG as *const u32) }};\n\
                 \x20   if pending & {p}_EXTI_LINE_MASK != 0 {{\n\
                 \x20       unsafe {{ core::ptr::write_volatile({p}_EXTI_PR_REG as *mut u32, {p}_EXTI_LINE_MASK) }};\n\
                 \x20       let pad = unsafe {{ core::ptr::read_volatile({p}_PORT_IDR_REG as *const u32) }};\n\
                 \x20       let level = u8::from(pad & {p}_PIN_MASK != 0);\n\
                 \x20       return Some(({p}_TOKEN, level));\n\
                 \x20   }}\n"
            ));
        }

        out.push_str("    None\n}\n");
    }
}

fn finish_rust(out: &str) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("pub const ") {
            if let Some(name) = rest.split(':').next() {
                if !seen.insert(name.trim().to_string()) {
                    return Err(format!("duplicate emitted constant '{}'", name.trim()));
                }
            }
        }
    }
    Ok(())
}

/// Emits a block layout as a Rust `pub const` module: the SAME names and value spellings as
/// [`emit_layout_csharp`] (offsets, access widths, shifted field masks + shifts, block constants,
/// the channel map and the calibration records), so a Rust driver composes its words from exactly
/// the constants a C# driver does. C# `uint` and `int` map to `u32` and `i32`.
///
/// One file per block, because in Rust the file IS the namespace. A family's blocks reuse register
/// names freely -- two of them having a `CR` is ordinary -- so one module per family would collide
/// on names that are only unique within a block.
///
/// A float fact is not emitted, and the header names the ones withheld. A facts table carries
/// integers and named dispatch; offering a `f64` to a tier with no floating point would be
/// carrying that debt one language further rather than reporting it.
pub fn emit_layout_rust(block: &BlockTable, source: &str, regen: &str) -> Result<String, String> {
    let mut out = String::new();
    let withheld: Vec<&str> = block
        .facts
        .iter()
        .filter(|(_, fact)| matches!(fact, Fact::Float(_)))
        .map(|(name, _)| name.as_str())
        .collect();
    let mode = if block.mode.is_empty() { String::new() } else { format!(" ({} mode)", block.mode) };
    let what = format!(
        "The {} {}{mode} block layout as Rust consts: offsets are instance-base-relative\n// (`base + *_OFF`) and the instance bases live in {}_instances.rs. Widths are access widths.",
        block.family,
        block.block,
        snake(&block.family),
    );
    let withheld_note = if withheld.is_empty() {
        String::new()
    } else {
        format!(
            "\n/// WITHHELD from this language: the float fact(s) {}. A facts table carries integers\n/// and named dispatch, and this tier has no floating point.",
            withheld.join(", ")
        )
    };
    emit_rust_header(&mut out, &what, &[source.to_string()], regen);

    let header = std::mem::take(&mut out);

    let has_integer_facts = block.facts.iter().any(|(_, fact)| matches!(fact, Fact::Int(_)));
    if !block.registers.is_empty() {
        out.push_str("\n/// -- register offsets (block-relative) + access widths --");
        if !has_integer_facts {
            out.push_str(&withheld_note);
        }
        out.push('\n');
        for register in &block.registers {
            push_rust_const(&mut out, "u32", &format!("{}_OFF", register.name), &format_int(register.offset));
            push_rust_const(&mut out, "i32", &format!("{}_WIDTH", register.name), &register.width.to_string());
        }
    }

    if block.registers.iter().any(|register| !register.fields.is_empty()) {
        out.push_str("\n/// -- fields: <REG>_<FIELD> = the shifted mask; _LSB = the shift --\n");
        for register in &block.registers {
            for field in &register.fields {
                push_rust_const(&mut out, "u32", &format!("{}_{}", register.name, field.name), &format!("0x{:X}", field.mask()));
                push_rust_const(&mut out, "u32", &format!("{}_{}_LSB", register.name, field.name), &field.lsb.to_string());
            }
        }
    }

    if !block.constants.is_empty() {
        out.push_str("\n/// -- block constants --\n");
        for (name, value) in &block.constants {
            let kind = if value.value < 0 { "i32" } else { "u32" };
            push_rust_const(&mut out, kind, name, &format_int(*value));
        }
    }
    let prescaler = prescaler_lookup(block)?;
    if !prescaler.is_empty() {
        let arms: Vec<String> = prescaler.iter().map(|(code, division)| format!("        {code} => {division},
")).collect();
        out.push_str(&format!(
            "
/// The division PRESCALER code `code` selects, from the PRESCALER_DIV constants above, or 0 for a
/// code none of them names.
#[must_use]
pub const fn prescaler_divisor(code: u32) -> u32 {{
    match code {{
{}        _ => 0,
    }}
}}
",
            arms.concat()
        ));
    }

    let integers: Vec<(&String, &Int)> = block
        .facts
        .iter()
        .filter_map(|(name, fact)| match fact {
            Fact::Int(value) => Some((name, value)),
            Fact::Float(_) => None,
        })
        .collect();
    if !integers.is_empty() {
        out.push_str("\n/// -- facts as data (chip/electrical facts conversions read) --");
        out.push_str(&withheld_note);
        out.push('\n');
        for (name, value) in integers {
            let kind = if value.value < 0 { "i32" } else { "u32" };
            push_rust_const(&mut out, kind, &pascal(name), &format_int(*value));
        }
    }

    let channels = family_channels(block)?;
    if !channels.is_empty() {
        out.push_str("\n/// -- channel map: Channel_<source> = the mux/AINSEL index; Channel<i>_Pin = the\n/// GPIO index a pin-fed channel taps; ChannelCount = how many rows the map has;\n/// is_channel = whether an index is one of them --\n");
        for channel in channels {
            push_rust_const(&mut out, "i32", &format!("Channel_{}", pascal(&channel.source)), &channel.index.to_string());
        }
        for channel in channels {
            if let Some(('g', pin_index)) = split_pin(&channel.source) {
                push_rust_const(&mut out, "i32", &format!("Channel{}_Pin", channel.index), &pin_index.to_string());
            }
        }
        push_rust_const(&mut out, "i32", "ChannelCount", &channels.len().to_string());
        let indexes: Vec<String> = channels.iter().map(|c| c.index.to_string()).collect();
        out.push_str(&format!(
            "\n/// Whether `channel` is the index of a row in the channel map above. The indexes need not run\n/// without gaps, so `ChannelCount` alone does not answer this.\n#[must_use]\npub const fn is_channel(channel: i32) -> bool {{\n    matches!(channel, {})\n}}\n",
            indexes.join(" | ")
        ));
    }

    for record in &block.calibrations {
        out.push_str(&format!(
            "\n/// -- calibration '{}' (form: {}); integer coefficients, no hardcoding downstream --\n",
            record.name, record.form
        ));
        for (coefficient, value) in &record.coefficients {
            let kind = if value.value < 0 { "i32" } else { "u32" };
            push_rust_const(&mut out, kind, &format!("{}_{}", pascal(&record.name), pascal(coefficient)), &format_int(*value));
        }
    }

    let mixed_case = out.lines().any(|line| {
        line.strip_prefix("pub const ")
            .and_then(|rest| rest.split(':').next())
            .is_some_and(|name| name.chars().any(|c| c.is_ascii_lowercase()))
    });
    let mut file = header;
    if mixed_case {
        file.push_str("\n#![allow(non_upper_case_globals)]\n");
    }
    file.push_str(&out);
    finish_rust(&file)?;
    Ok(file)
}

/// The generated Rust layout module's file stem for a block: `stm32f7_fmc_layout`.
#[must_use]
pub fn layout_module(block: &BlockTable) -> String {
    if block.mode.is_empty() {
        format!("{}_{}_layout", snake(&block.family), snake(&block.block))
    } else {
        format!("{}_{}_{}_layout", snake(&block.family), snake(&block.block), snake(&block.mode))
    }
}

/// Emits a family's instances as a Rust `pub const` module: the SAME names and value
/// spellings as [`emit_instances_csharp`] (every value a single resolved literal), so a Rust
/// firmware and a C# driver can never disagree on a placed-instance fact.
pub fn emit_instances_rust(
    instances: &InstancesTable,
    source: &str,
    regen: &str,
) -> Result<String, String> {
    let mut out = String::new();
    let what = format!(
        "The {} instance map as Rust consts: where each block copy sits and its per-instance ids.\n// Each block's layout is in its own layout module beside this file.",
        instances.family,
    );
    emit_rust_header(&mut out, &what, &[source.to_string()], regen);
    out.push('\n');
    for row in &instances.rows {
        let prefix = upper_snake(&row.name);
        for (field, value) in instances.record.iter().zip(&row.values) {
            if *value == -1 {
                continue;
            }
            let hex = field == "base";
            let spelled = if hex { format!("0x{value:X}") } else { value.to_string() };
            push_rust_const(&mut out, "u32", &format!("{prefix}_{}", upper_snake(field)), &spelled);
            if let Some(stem) = field.strip_suffix("_bit") {
                push_rust_const(
                    &mut out,
                    "u32",
                    &format!("{prefix}_{}_MASK", upper_snake(stem)),
                    &format!("0x{:X}", 1i64 << value),
                );
            }
        }
    }
    finish_rust(&out)?;
    Ok(out)
}

/// Emits a board's bindings as a Rust `pub const` module: the SAME names and value spellings
/// as [`emit_board_csharp`] (BOARD_MODEL and the carrier USB identity ride the wire/USB-natural
/// `u16`; every fact const is `u32`). A firmware's per-board `board` module #[path]-includes
/// this file, which is what makes "board truth lives in one place" true for the firmware tier.
pub fn emit_board_rust(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    sources: &[String],
    regen: &str,
) -> Result<String, String> {
    let BoardEmissions {
        skipped,
        driver_families,
        chip_selects: _,
        sercom_uarts: uarts,
        rp_uarts,
        esp_uarts,
        esp_buses,
        sam3x_uarts,
        st_uarts,
        st_interrupts,
        st_i2cs,
        sercom_spis,
        sercom_i2cs,
        pchctrl_uarts,
        same54_i2cs,
        same54_adcs,
        samd21_adcs,
        samd21_pwms,
        rp2350_pwms,
        rp2350_pwm_chips,
        supplies,
        pl022_spis,
        st_spis,
        nrf_twis,
        nrf_spis,
        nrf_uarts,
        dw_i2cs,
        rp_adcs,
        rp_clocks,
    } = resolve_board_emissions(set, resolved)?;

    let mut out = String::new();
    let mut what = format!(
        "The {} board bindings as Rust consts: every value below is a generation-time literal\n// derived from the strata. The board's facts are stated in board.toml.",
        resolved.board.board,
    );
    if !skipped.is_empty() {
        what.push_str(&format!(
            "\n// Not emitted (no emitter exists for these binding kinds): {}.",
            skipped.join(", ")
        ));
    }
    emit_rust_header(&mut out, &what, sources, regen);

    out.push_str("\n// -- identity --\n");
    push_rust_const(&mut out, "u16", "BOARD_MODEL", &resolved.board.product_model.to_string());
    push_rust_const(&mut out, "&str", "BOARD_VENDOR", &format!("\"{}\"", vendor_segment(&resolved.board.vendor)));
    if resolved.board.carrier.usb_vid > 0 {
        push_rust_const(&mut out, "u16", "CARRIER_USB_VID", &format!("0x{:04X}", resolved.board.carrier.usb_vid));
    }
    if resolved.board.carrier.usb_pid > 0 {
        push_rust_const(&mut out, "u16", "CARRIER_USB_PID", &format!("0x{:04X}", resolved.board.carrier.usb_pid));
    }

    if !driver_families.is_empty() {
        out.push_str(&driver_family_note(""));
        for (role, family) in &driver_families {
            push_rust_const(
                &mut out,
                "&str",
                &format!("{}_DRIVER_FAMILY", upper_snake(role)),
                &format!("\"{family}\""),
            );
        }
    }

    for uart in &uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n// -- {p}: a sercom-usart binding descriptor --\n"));
        push_rust_const(&mut out, "u32", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", uart.sercom_base));
        if uart.irq >= 0 {
            push_rust_const(&mut out, "u32", &format!("{p}_IRQ"), &uart.irq.to_string());
        }
        push_rust_const(&mut out, "u32", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", uart.gclk_clkctrl_value));
        push_rust_const(&mut out, "u32", &format!("{p}_APBC_MASK"), &format!("0x{:X}", uart.apbc_mask));
        if let Some((reg, pair)) = uart.pmux_pair {
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_REG"), &format!("0x{reg:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_PAIR"), &format!("0x{pair:X}"));
        }
        for (sig, (reg, mask, value)) in [("TX", uart.pmux_tx), ("RX", uart.pmux_rx)] {
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{sig}_REG"), &format!("0x{reg:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{sig}_MASK"), &format!("0x{mask:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{sig}_VALUE"), &format!("0x{value:X}"));
        }
        push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_TX_REG"), &format!("0x{:X}", uart.pincfg_tx_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_RX_REG"), &format!("0x{:X}", uart.pincfg_rx_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_TXPO"), &uart.txpo.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_RXPO"), &uart.rxpo.to_string());
        for (suffix, divisor) in &uart.bauds {
            push_rust_const(&mut out, "u32", &format!("{p}_{suffix}"), &format!("0x{divisor:X}"));
        }
    }

    for uart in &pchctrl_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("
        // -- {p}: a sercom-usart binding descriptor on the PCHCTRL clock architecture.
        // The peripheral channel is an ADDRESS here rather than a field -- PCHCTRL[m] --
        // and WHICH APB mask register gates the instance is per-instance --
"));
        push_rust_const(&mut out, "u32", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", uart.sercom_base));
        if uart.irq >= 0 {
            push_rust_const(&mut out, "u32", &format!("{p}_IRQ"), &uart.irq.to_string());
        }
        push_rust_const(&mut out, "u32", &format!("{p}_GCLK_PCHCTRL_REG"), &format!("0x{:X}", uart.gclk_pchctrl_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_GCLK_PCHCTRL_VALUE"), &format!("0x{:X}", uart.gclk_pchctrl_value));
        push_rust_const(&mut out, "u32", &format!("{p}_APB_MASK_REG"), &format!("0x{:X}", uart.apb_mask_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_APB_MASK"), &format!("0x{:X}", uart.apb_mask));
        if let Some((reg, pair)) = uart.pmux_pair {
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_REG"), &format!("0x{reg:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_PAIR"), &format!("0x{pair:X}"));
        }
        for (sig, (reg, mask, value)) in [("TX", uart.pmux_tx), ("RX", uart.pmux_rx)] {
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{sig}_REG"), &format!("0x{reg:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{sig}_MASK"), &format!("0x{mask:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{sig}_VALUE"), &format!("0x{value:X}"));
        }
        push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_TX_REG"), &format!("0x{:X}", uart.pincfg_tx_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_RX_REG"), &format!("0x{:X}", uart.pincfg_rx_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_TXPO"), &uart.txpo.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_RXPO"), &uart.rxpo.to_string());
        for (suffix, divisor) in &uart.bauds {
            push_rust_const(&mut out, "u32", &format!("{p}_{suffix}"), &format!("0x{divisor:X}"));
        }
    }

    for uart in &rp_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n// -- {p}: a pl011 uart binding descriptor --\n"));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_rust_const(&mut out, "u32", &format!("{p}_RESET_MASK"), &format!("0x{:X}", uart.reset_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_IO_TX_CTRL"), &format!("0x{:X}", uart.io_tx_ctrl));
        push_rust_const(&mut out, "u32", &format!("{p}_IO_RX_CTRL"), &format!("0x{:X}", uart.io_rx_ctrl));
        if let Some((pads_tx, pads_rx)) = &uart.pads {
            push_rust_const(&mut out, "u32", &format!("{p}_PADS_TX"), &format!("0x{pads_tx:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_PADS_RX"), &format!("0x{pads_rx:X}"));
        }
        push_rust_const(&mut out, "u32", &format!("{p}_FUNCSEL"), &uart.funcsel.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_CLK_PERI_HZ"), &uart.clk_peri_hz.to_string());
        for (suffix, ibrd, fbrd) in &uart.bauds {
            push_rust_const(&mut out, "u32", &format!("{p}_IBRD_{suffix}"), &ibrd.to_string());
            push_rust_const(&mut out, "u32", &format!("{p}_FBRD_{suffix}"), &fbrd.to_string());
        }
    }

    for uart in &esp_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n// -- {p}: an esp32c6 hp-uart binding descriptor --\n"));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_rust_const(&mut out, "u32", &format!("{p}_PCR_CONF"), &format!("0x{:X}", uart.pcr_conf));
        push_rust_const(&mut out, "u32", &format!("{p}_PCR_SCLK_CONF"), &format!("0x{:X}", uart.pcr_sclk_conf));
        push_rust_const(&mut out, "u32", &format!("{p}_IO_MUX_TX"), &format!("0x{:X}", uart.io_mux_tx));
        push_rust_const(&mut out, "u32", &format!("{p}_IO_MUX_RX"), &format!("0x{:X}", uart.io_mux_rx));
        push_rust_const(&mut out, "u32", &format!("{p}_MCU_SEL"), &uart.mcu_sel.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_SCLK_HZ"), &uart.sclk_hz.to_string());
    }

    for bus in &esp_buses {
        let p = &bus.prefix;
        out.push_str(&format!("\n// -- {p}: an esp32c6 {} binding descriptor, its lines as GPIO numbers --\n", bus.kind));
        for (name, value) in bus.constants() {
            push_rust_const(&mut out, "u32", &format!("{p}_{name}"), &value);
        }
    }

    for uart in &sam3x_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n// -- {p}: a sam3x uart binding descriptor --\n"));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_rust_const(&mut out, "u32", &format!("{p}_PID"), &uart.pid.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_PMC_PCER_REG"), &format!("0x{:X}", uart.pmc_pcer_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PMC_PCER_MASK"), &format!("0x{:X}", uart.pmc_pcer_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_PIO_PDR_REG"), &format!("0x{:X}", uart.pio_pdr_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PIO_ABSR_REG"), &format!("0x{:X}", uart.pio_absr_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PIO_MASK"), &format!("0x{:X}", uart.pio_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_PIO_FUNC"), &uart.pio_func.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_MCK_HZ"), &uart.mck_hz.to_string());
        for (suffix, cd) in &uart.bauds {
            push_rust_const(&mut out, "u32", &format!("{p}_BRGR_CD_{suffix}"), &cd.to_string());
        }
    }

    for irq in &st_interrupts {
        let p = &irq.prefix;
        out.push_str(&format!("\n// -- {p}: an st-exti binding descriptor. TOKEN is opaque: the runtime carries it from the\n// ISR to the managed side and never decodes it. Clear EXTI_PR, then read the pad's level from\n// PORT_IDR_REG; without the clear the interrupt re-enters. --\n"));
        push_rust_const(&mut out, "u32", &format!("{p}_TOKEN"), &irq.token.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_EXTI_LINE"), &irq.line.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_EXTI_LINE_MASK"), &format!("0x{:X}", irq.line_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_NVIC_POSITION"), &irq.nvic_position.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_EXTI_BASE"), &format!("0x{:X}", irq.exti_base));
        push_rust_const(&mut out, "u32", &format!("{p}_EXTI_PR_REG"), &format!("0x{:X}", irq.pr_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_EXTI_IMR_REG"), &format!("0x{:X}", irq.imr_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_EXTI_RTSR_REG"), &format!("0x{:X}", irq.rtsr_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_EXTI_FTSR_REG"), &format!("0x{:X}", irq.ftsr_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PORT_IDR_REG"), &format!("0x{:X}", irq.port_idr_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PIN_MASK"), &format!("0x{:X}", irq.pin_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_PORT_RCC_EN_REG"), &format!("0x{:X}", irq.port_rcc_en_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PORT_RCC_EN_MASK"), &format!("0x{:X}", irq.port_rcc_en_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_SYSCFG_RCC_EN_REG"), &format!("0x{:X}", irq.syscfg_rcc_en_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_SYSCFG_RCC_EN_MASK"), &format!("0x{:X}", irq.syscfg_rcc_en_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_EXTICR_REG"), &format!("0x{:X}", irq.exticr_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_EXTICR_MASK"), &format!("0x{:X}", irq.exticr_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_EXTICR_VALUE"), &format!("0x{:X}", irq.exticr_value));
    }
    push_rust_isr_bodies(&mut out, &st_interrupts);
    for uart in &st_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n// -- {p}: an st-{} binding descriptor --\n", uart.block));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_rust_const(&mut out, "u32", &format!("{p}_RCC_EN_REG"), &format!("0x{:X}", uart.rcc_en_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_RCC_EN_MASK"), &format!("0x{:X}", uart.rcc_en_mask));
        for (side, pin) in [("TX", &uart.tx), ("RX", &uart.rx)] {
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_PORT_RCC_EN_REG"), &format!("0x{:X}", pin.port_rcc_en_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_PORT_RCC_EN_MASK"), &format!("0x{:X}", pin.port_rcc_en_mask));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_MODER_REG"), &format!("0x{:X}", pin.moder_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_MODER_MASK"), &format!("0x{:X}", pin.moder_mask));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_MODER_VALUE"), &format!("0x{:X}", pin.moder_value));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_AFR_REG"), &format!("0x{:X}", pin.afr_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_AFR_MASK"), &format!("0x{:X}", pin.afr_mask));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_AFR_VALUE"), &format!("0x{:X}", pin.afr_value));
        }
        push_rust_const(&mut out, "u32", &format!("{p}_PCLK_HZ"), &uart.pclk_hz.to_string());
        for (suffix, divisor) in &uart.bauds {
            push_rust_const(&mut out, "u32", &format!("{p}_{suffix}"), &format!("0x{divisor:X}"));
        }
    }

    for spi in &sercom_spis {
        let p = &spi.prefix;
        if spi.plan_clock.is_some() {
            out.push_str(&format!("\n// -- {p}: a sercom-spi binding descriptor (ONE plan: the composed clock word\n// and the core-clock RATE, from which the driver derives BAUD) --\n"));
        } else {
            out.push_str(&format!("\n// -- {p}: a sercom-spi binding descriptor (core-clock id UNSHIFTED: the\n// consumer composes ID | GEN | CLKEN per its runtime-selected plan) --\n"));
        }
        push_rust_const(&mut out, "u32", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", spi.sercom_base));
        if spi.irq >= 0 {
            push_rust_const(&mut out, "u32", &format!("{p}_IRQ"), &spi.irq.to_string());
        }
        push_rust_const(&mut out, "u32", &format!("{p}_APBC_MASK"), &format!("0x{:X}", spi.apbc_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_GCLK_CORE_ID"), &spi.gclk_core_id.to_string());
        if let Some((clkctrl, hz)) = spi.plan_clock {
            push_rust_const(&mut out, "u32", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{clkctrl:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_CORE_CLOCK_HZ"), &hz.to_string());
        }
        for (signal, pmux_reg, pmux_shift, pincfg_reg) in &spi.signals {
            let s = upper_snake(signal);
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{s}_REG"), &format!("0x{pmux_reg:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{s}_SHIFT"), &pmux_shift.to_string());
            push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_{s}_REG"), &format!("0x{pincfg_reg:X}"));
        }
        push_rust_const(&mut out, "u32", &format!("{p}_PMUX_FUNC"), &spi.pmux_func.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_DOPO"), &spi.dopo.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_DIPO"), &spi.dipo.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_CS_PORT_BASE"), &format!("0x{:X}", spi.cs_port_base));
        push_rust_const(&mut out, "u32", &format!("{p}_CS_PIN"), &spi.cs_pin.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_CS_MASK"), &format!("0x{:X}", spi.cs_mask));
    }
    for i2c in &sercom_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("
//  -- {p}: a sercom-i2c binding descriptor (the CORE-CLOCK RATE, not a
//  divisor: an I2C bus speed is a runtime Configure choice) --
"));
        push_rust_const(&mut out, "u32", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", i2c.sercom_base));
        if i2c.irq >= 0 {
            push_rust_const(&mut out, "u32", &format!("{p}_IRQ"), &i2c.irq.to_string());
        }
        push_rust_const(&mut out, "u32", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", i2c.gclk_clkctrl_value));
        push_rust_const(&mut out, "u32", &format!("{p}_APBC_MASK"), &format!("0x{:X}", i2c.apbc_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_PMUX_REG"), &format!("0x{:X}", i2c.pmux_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PMUX_PAIR"), &format!("0x{:X}", i2c.pmux_pair));
        push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_SDA_REG"), &format!("0x{:X}", i2c.pincfg_sda_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_SCL_REG"), &format!("0x{:X}", i2c.pincfg_scl_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_CORE_CLOCK_HZ"), &i2c.core_clock_hz.to_string());
    }
    for adc in &same54_adcs {
        let p = &adc.prefix;
        out.push_str(&format!("
//  -- {p}: a same54 adc binding descriptor. A prescaler, a calibration address and a PMUX mask --
"));
        push_rust_const(&mut out, "u32", &format!("{p}_ADC_BASE"), &format!("0x{:X}", adc.adc_base));
        push_rust_const(&mut out, "u32", &format!("{p}_GCLK_PCHCTRL_REG"), &format!("0x{:X}", adc.gclk_pchctrl_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_GCLK_PCHCTRL_VALUE"), &format!("0x{:X}", adc.gclk_pchctrl_value));
        push_rust_const(&mut out, "u32", &format!("{p}_CORE_CLOCK_HZ"), &adc.core_clock_hz.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_PRESCALER"), &adc.prescaler.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_APB_MASK_REG"), &format!("0x{:X}", adc.apb_mask_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_APB_MASK"), &format!("0x{:X}", adc.apb_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_CALIB_REG"), &format!("0x{:X}", adc.calib_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_NVM_CALIB_AREA"), &format!("0x{:X}", adc.nvm_calib_area));
        push_rust_const(&mut out, "u32", &format!("{p}_NVM_CALIB_LSB"), &adc.nvm_calib_lsb.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_PMUX_REG"), &format!("0x{:X}", adc.pmux_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PMUX_MASK"), &format!("0x{:X}", adc.pmux_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_PMUX_VALUE"), &format!("0x{:X}", adc.pmux_value));
        push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_REG"), &format!("0x{:X}", adc.pincfg_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_MUXPOS"), &adc.muxpos.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_REFERENCE_UV"), &adc.reference_uv.to_string());
    }
    for adc in &samd21_adcs {
        let p = &adc.prefix;
        out.push_str(&format!("
//  -- {p}: a samd21 adc binding descriptor. The converter's clocks and prescaler, then each
//  analog pad the board wires: its channel (MUXPOS code), PMUX nibble and PINCFG byte --
"));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", adc.base));
        if adc.irq >= 0 {
            push_rust_const(&mut out, "u32", &format!("{p}_IRQ"), &adc.irq.to_string());
        }
        push_rust_const(&mut out, "u32", &format!("{p}_APBC_MASK"), &format!("0x{:X}", adc.apbc_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", adc.gclk_clkctrl_value));
        push_rust_const(&mut out, "u32", &format!("{p}_CORE_CLOCK_HZ"), &adc.core_clock_hz.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_PRESCALER"), &adc.prescaler.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_PMUX_FUNC"), &adc.pmux_func.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_REFERENCE_UV"), &adc.reference_uv.to_string());
        for pad in &adc.pads {
            let s = upper_snake(&pad.name);
            push_rust_const(&mut out, "u32", &format!("{p}_MUXPOS_{s}"), &pad.channel.to_string());
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{s}_REG"), &format!("0x{:X}", pad.pmux_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{s}_SHIFT"), &pad.pmux_shift.to_string());
            push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_{s}_REG"), &format!("0x{:X}", pad.pincfg_reg));
        }
    }
    for pwm in &samd21_pwms {
        let p = &pwm.prefix;
        out.push_str(&format!("
//  -- {p}: a samd21 pwm binding descriptor. The counter's clocks and size, then each waveform
//  output the board wires: its compare channel, PMUX nibble and PINCFG byte --
"));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", pwm.base));
        if pwm.irq >= 0 {
            push_rust_const(&mut out, "u32", &format!("{p}_IRQ"), &pwm.irq.to_string());
        }
        push_rust_const(&mut out, "u32", &format!("{p}_APBC_MASK"), &format!("0x{:X}", pwm.apbc_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", pwm.gclk_clkctrl_value));
        push_rust_const(&mut out, "u32", &format!("{p}_CORE_CLOCK_HZ"), &pwm.core_clock_hz.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_COUNTER_BITS"), &pwm.counter_bits.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_PMUX_FUNC"), &pwm.pmux_func.to_string());
        for output in &pwm.outputs {
            let s = upper_snake(&output.name);
            push_rust_const(&mut out, "u32", &format!("{p}_CC_{s}"), &output.cc.to_string());
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{s}_REG"), &format!("0x{:X}", output.pmux_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_PMUX_{s}_SHIFT"), &output.pmux_shift.to_string());
            push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_{s}_REG"), &format!("0x{:X}", output.pincfg_reg));
        }
    }
    for i2c in &same54_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("
//  -- {p}: a same54 sercom-i2c binding descriptor. A CHANNEL REGISTER and a MASK
//  REGISTER, not a composed word and a bare mask --
"));
        push_rust_const(&mut out, "u32", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", i2c.sercom_base));
        if i2c.irq >= 0 {
            push_rust_const(&mut out, "u32", &format!("{p}_IRQ"), &i2c.irq.to_string());
        }
        push_rust_const(&mut out, "u32", &format!("{p}_GCLK_PCHCTRL_REG"), &format!("0x{:X}", i2c.gclk_pchctrl_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_GCLK_PCHCTRL_VALUE"), &format!("0x{:X}", i2c.gclk_pchctrl_value));
        push_rust_const(&mut out, "u32", &format!("{p}_APB_MASK_REG"), &format!("0x{:X}", i2c.apb_mask_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_APB_MASK"), &format!("0x{:X}", i2c.apb_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_PMUX_REG"), &format!("0x{:X}", i2c.pmux_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PMUX_PAIR"), &format!("0x{:X}", i2c.pmux_pair));
        push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_SDA_REG"), &format!("0x{:X}", i2c.pincfg_sda_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PINCFG_SCL_REG"), &format!("0x{:X}", i2c.pincfg_scl_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_CORE_CLOCK_HZ"), &i2c.core_clock_hz.to_string());
    }

    for spi in &pl022_spis {
        let p = &spi.prefix;
        out.push_str(&format!("\n// -- {p}: a pl022 spi binding descriptor (rate = a runtime Configure choice\n// from SSPCLK, like the samd21 spi BAUD -- no divisor emits) --\n"));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", spi.base));
        push_rust_const(&mut out, "u32", &format!("{p}_RESET_MASK"), &format!("0x{:X}", spi.reset_mask));
        for (signal, io_ctrl, pads) in &spi.signals {
            let s = upper_snake(signal);
            push_rust_const(&mut out, "u32", &format!("{p}_IO_{s}_CTRL"), &format!("0x{io_ctrl:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_PADS_{s}"), &format!("0x{pads:X}"));
        }
        push_rust_const(&mut out, "u32", &format!("{p}_FUNCSEL"), &spi.funcsel.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_SSPCLK_HZ"), &spi.sspclk_hz.to_string());
    }


    for spi in &st_spis {
        let p = &spi.prefix;
        out.push_str(&format!("
// -- {p}: an st-spi binding descriptor. NO baud emits: an SPI master's rate is a property of the ATTACHED DEVICE, and a binding names a bus. The APB rate is here and the block table states the eight prescaler codes; the driver picks --
"));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", spi.base));
        push_rust_const(&mut out, "u32", &format!("{p}_RCC_EN_REG"), &format!("0x{:X}", spi.rcc_en_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_RCC_EN_MASK"), &format!("0x{:X}", spi.rcc_en_mask));
        for (side, pin) in [("SCK", &spi.sck), ("MISO", &spi.miso), ("MOSI", &spi.mosi)] {
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_PORT_RCC_EN_REG"), &format!("0x{:X}", pin.port_rcc_en_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_PORT_RCC_EN_MASK"), &format!("0x{:X}", pin.port_rcc_en_mask));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_MODER_REG"), &format!("0x{:X}", pin.moder_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_MODER_MASK"), &format!("0x{:X}", pin.moder_mask));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_MODER_VALUE"), &format!("0x{:X}", pin.moder_value));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_AFR_REG"), &format!("0x{:X}", pin.afr_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_AFR_MASK"), &format!("0x{:X}", pin.afr_mask));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_AFR_VALUE"), &format!("0x{:X}", pin.afr_value));
        }
        if let Some(cs) = &spi.cs {
            push_rust_const(&mut out, "u32", &format!("{p}_CS_PORT_RCC_EN_REG"), &format!("0x{:X}", cs.port_rcc_en_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_CS_PORT_RCC_EN_MASK"), &format!("0x{:X}", cs.port_rcc_en_mask));
            push_rust_const(&mut out, "u32", &format!("{p}_CS_MODER_REG"), &format!("0x{:X}", cs.moder_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_CS_MODER_MASK"), &format!("0x{:X}", cs.moder_mask));
            push_rust_const(&mut out, "u32", &format!("{p}_CS_MODER_VALUE"), &format!("0x{:X}", cs.moder_value));
            push_rust_const(&mut out, "u32", &format!("{p}_CS_BSRR_REG"), &format!("0x{:X}", cs.bsrr_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_CS_BSRR_SET"), &format!("0x{:X}", cs.bsrr_set));
            push_rust_const(&mut out, "u32", &format!("{p}_CS_BSRR_CLEAR"), &format!("0x{:X}", cs.bsrr_clear));
        }
        push_rust_const(&mut out, "u32", &format!("{p}_PCLK_HZ"), &spi.pclk_hz.to_string());
    }

    for i2c in &st_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("\n// -- {p}: an st-i2c binding descriptor. Both pins are open drain --\n// a push-pull output cannot be pulled low by the device at the other end, so an\n// acknowledge is fought instead of seen and nothing ever answers, with the mux\n// perfectly correct. The timing words are the manual's own compliant points at\n// this plan's kernel rate, composed here: five counts, not a divisor --\n"));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", i2c.base));
        push_rust_const(&mut out, "u32", &format!("{p}_RCC_EN_REG"), &format!("0x{:X}", i2c.rcc_en_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_RCC_EN_MASK"), &format!("0x{:X}", i2c.rcc_en_mask));
        for (side, pin) in [("SCL", &i2c.scl), ("SDA", &i2c.sda)] {
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_PORT_RCC_EN_REG"), &format!("0x{:X}", pin.port_rcc_en_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_PORT_RCC_EN_MASK"), &format!("0x{:X}", pin.port_rcc_en_mask));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_MODER_REG"), &format!("0x{:X}", pin.moder_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_MODER_MASK"), &format!("0x{:X}", pin.moder_mask));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_MODER_VALUE"), &format!("0x{:X}", pin.moder_value));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_AFR_REG"), &format!("0x{:X}", pin.afr_reg));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_AFR_MASK"), &format!("0x{:X}", pin.afr_mask));
            push_rust_const(&mut out, "u32", &format!("{p}_{side}_AFR_VALUE"), &format!("0x{:X}", pin.afr_value));
        }
        push_rust_const(&mut out, "u32", &format!("{p}_OTYPER_REG"), &format!("0x{:X}", i2c.otyper.0));
        push_rust_const(&mut out, "u32", &format!("{p}_OTYPER_SCL_MASK"), &format!("0x{:X}", i2c.otyper.1));
        push_rust_const(&mut out, "u32", &format!("{p}_OTYPER_SDA_MASK"), &format!("0x{:X}", i2c.otyper.2));
        push_rust_const(&mut out, "u32", &format!("{p}_KERNEL_HZ"), &i2c.kernel_hz.to_string());
        for (suffix, word) in &i2c.timings {
            push_rust_const(&mut out, "u32", &format!("{p}_{suffix}"), &format!("0x{word:X}"));
        }
    }
    for twi in &nrf_twis {
        let p = &twi.prefix;
        out.push_str(&format!("\n// -- {p}: an nrf-twi binding descriptor --\n"));
        push_rust_const(&mut out, "u32", &format!("{p}_TWI_BASE"), &format!("0x{:X}", twi.twi_base));
        push_rust_const(&mut out, "u32", &format!("{p}_PSEL_SCL"), &format!("0x{:X}", twi.psel_scl));
        push_rust_const(&mut out, "u32", &format!("{p}_PSEL_SDA"), &format!("0x{:X}", twi.psel_sda));
        push_rust_const(&mut out, "u32", &format!("{p}_PIN_CNF_SCL_REG"), &format!("0x{:X}", twi.pin_cnf_scl_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PIN_CNF_SDA_REG"), &format!("0x{:X}", twi.pin_cnf_sda_reg));
    }
    for spi in &nrf_spis {
        let p = &spi.prefix;
        out.push_str(&format!("
// -- {p}: an nrf-spi binding descriptor --
"));
        push_rust_const(&mut out, "u32", &format!("{p}_SPI_BASE"), &format!("0x{:X}", spi.spi_base));
        push_rust_const(&mut out, "u32", &format!("{p}_PSEL_SCK"), &format!("0x{:X}", spi.psel_sck));
        push_rust_const(&mut out, "u32", &format!("{p}_PSEL_MOSI"), &format!("0x{:X}", spi.psel_mosi));
        push_rust_const(&mut out, "u32", &format!("{p}_PSEL_MISO"), &format!("0x{:X}", spi.psel_miso));
        push_rust_const(&mut out, "u32", &format!("{p}_PIN_CNF_SCK_REG"), &format!("0x{:X}", spi.pin_cnf_sck_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PIN_CNF_MOSI_REG"), &format!("0x{:X}", spi.pin_cnf_mosi_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PIN_CNF_MISO_REG"), &format!("0x{:X}", spi.pin_cnf_miso_reg));
    }
    for uart in &nrf_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("
// -- {p}: an nrf-uart binding descriptor --
"));
        push_rust_const(&mut out, "u32", &format!("{p}_UART_BASE"), &format!("0x{:X}", uart.uart_base));
        push_rust_const(&mut out, "u32", &format!("{p}_PSEL_TXD"), &format!("0x{:X}", uart.psel_txd));
        push_rust_const(&mut out, "u32", &format!("{p}_PSEL_RXD"), &format!("0x{:X}", uart.psel_rxd));
        push_rust_const(&mut out, "u32", &format!("{p}_PIN_CNF_TXD_REG"), &format!("0x{:X}", uart.pin_cnf_txd_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_PIN_CNF_RXD_REG"), &format!("0x{:X}", uart.pin_cnf_rxd_reg));
        for (suffix, word) in &uart.bauds {
            push_rust_const(&mut out, "u32", &format!("{p}_{suffix}"), &format!("0x{word:X}"));
        }
    }

    for i2c in &dw_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("\n// -- {p}: a dw-i2c binding descriptor (ic_clk = clk_sys on this chip; the\n// SCL count formulas stay driver math per the official pico-sdk driver) --\n"));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", i2c.base));
        push_rust_const(&mut out, "u32", &format!("{p}_RESET_MASK"), &format!("0x{:X}", i2c.reset_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_IO_SDA_CTRL"), &format!("0x{:X}", i2c.io_sda_ctrl));
        push_rust_const(&mut out, "u32", &format!("{p}_IO_SCL_CTRL"), &format!("0x{:X}", i2c.io_scl_ctrl));
        push_rust_const(&mut out, "u32", &format!("{p}_PADS_SDA"), &format!("0x{:X}", i2c.pads_sda));
        push_rust_const(&mut out, "u32", &format!("{p}_PADS_SCL"), &format!("0x{:X}", i2c.pads_scl));
        push_rust_const(&mut out, "u32", &format!("{p}_FUNCSEL"), &i2c.funcsel.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_IC_CLK_HZ"), &i2c.ic_clk_hz.to_string());
    }

    if rp2350_pwm_chips > 0 {
        out.push_str("\n// -- the PWM chips: how many the part has, the slices its pins carry, PWM chip n being\n// slice n --\n");
        push_rust_const(&mut out, "u32", "PWM_CHIP_COUNT", &rp2350_pwm_chips.to_string());
    }

    for pwm in &rp2350_pwms {
        let p = &pwm.prefix;
        out.push_str(&format!("\n// -- {p}: an rp2350 pwm binding descriptor: one slice of the pwm block, counting on\n// clk_sys, and each output the board routes -- its index in the slice (0 = A, 1 = B)\n// and its pad --\n"));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", pwm.base));
        push_rust_const(&mut out, "u32", &format!("{p}_RESET_MASK"), &format!("0x{:X}", pwm.reset_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_SLICE"), &pwm.slice.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_FUNCSEL"), &pwm.funcsel.to_string());
        push_rust_const(&mut out, "u32", &format!("{p}_CLK_SYS_HZ"), &pwm.clk_sys_hz.to_string());
        for output in &pwm.outputs {
            let s = upper_snake(&output.name);
            push_rust_const(&mut out, "u32", &format!("{p}_OUTPUT_{s}"), &output.index.to_string());
            push_rust_const(&mut out, "u32", &format!("{p}_IO_{s}_CTRL"), &format!("0x{:X}", output.io_ctrl));
            push_rust_const(&mut out, "u32", &format!("{p}_PADS_{s}"), &format!("0x{:X}", output.pads));
        }
    }

    for adc in &rp_adcs {
        let p = &adc.prefix;
        out.push_str(&format!("\n// -- {p}: an rp-adc binding descriptor: the converter, the board's reference rail, and\n// the channel map of this part's package -- each pin-fed channel's GPIO, the channels\n// whose pad the board gives to another line or binding (RESERVED_CHANNELS, and what\n// has each), and the twin: a second pad the board ties to a channel's own net. The\n// calibration records are chip truth in the adc layout --\n"));
        push_rust_const(&mut out, "u32", &format!("{p}_BASE"), &format!("0x{:X}", adc.base));
        push_rust_const(&mut out, "u32", &format!("{p}_RESET_MASK"), &format!("0x{:X}", adc.reset_mask));
        push_rust_const(&mut out, "u32", &format!("{p}_REFERENCE_UV"), &adc.reference_uv.to_string());
        for row in rp_adc_channel_rows(adc) {
            match row {
                Row::Uint(name, value) => push_rust_const(&mut out, "u32", &name, &value),
                Row::Str(name, value) => push_rust_const(&mut out, "&str", &name, &format!("\"{value}\"")),
                _ => unreachable!("an rp adc channel map is integer and string rows"),
            }
        }
    }

    for clock in &rp_clocks {
        let s = &clock.plan;
        out.push_str("\n// -- the clock plan (state-and-verify: the plan states the chosen PLL\n// values AND the resulting rates; generation verified hz == xosc * fbdiv /\n// (postdiv1 * postdiv2) and composed each PRIM word from the pll block fields).\n// Every const carries the plan name as a suffix, the default plan included, so a\n// name states which operating point it means -- a board may declare several --\n");
        push_rust_const(&mut out, "u32", &format!("XOSC_HZ_{s}"), &clock.xosc_hz.to_string());
        push_rust_const(&mut out, "u32", &format!("CLK_SYS_HZ_{s}"), &clock.clk_sys_hz.to_string());
        push_rust_const(&mut out, "u32", &format!("CLK_USB_HZ_{s}"), &clock.clk_usb_hz.to_string());
        if clock.clk_adc_hz >= 0 {
            push_rust_const(&mut out, "u32", &format!("CLK_ADC_HZ_{s}"), &clock.clk_adc_hz.to_string());
        }
        push_rust_const(&mut out, "u32", &format!("PLL_SYS_FBDIV_{s}"), &clock.pll_sys_fbdiv.to_string());
        push_rust_const(&mut out, "u32", &format!("PLL_SYS_PRIM_{s}"), &format!("0x{:X}", clock.pll_sys_prim));
        push_rust_const(&mut out, "u32", &format!("PLL_USB_FBDIV_{s}"), &clock.pll_usb_fbdiv.to_string());
        push_rust_const(&mut out, "u32", &format!("PLL_USB_PRIM_{s}"), &format!("0x{:X}", clock.pll_usb_prim));
    }

    for supply in &supplies {
        let p = &supply.prefix;
        out.push_str(&format!(
            "\n// -- {p}: the part isolates the {} rail at reset, and this board uses it on {}.\n// Set the gate's mask in its register, then the valid mask, before those pins are used --\n",
            supply.rail,
            supply.pads.join(", ")
        ));
        if let Some((reg, mask)) = supply.gate {
            push_rust_const(&mut out, "u32", &format!("{p}_RCC_EN_REG"), &format!("0x{reg:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_RCC_EN_MASK"), &format!("0x{mask:X}"));
        }
        push_rust_const(&mut out, "u32", &format!("{p}_VALID_REG"), &format!("0x{:X}", supply.valid_reg));
        push_rust_const(&mut out, "u32", &format!("{p}_VALID_MASK"), &format!("0x{:X}", supply.valid_mask));
    }

    let controls: Vec<(&str, &[ControlPin])> = vec![
        ("module control lines", &resolved.module_pins),
        ("on-board devices", &resolved.board.devices),
    ];
    let device_count = resolved.module_pins.len() + resolved.board.devices.len();
    push_rust_const(&mut out, "u32", "DEVICE_COUNT", &device_count.to_string());
    for (label, pins) in controls {
        if pins.is_empty() {
            continue;
        }
        out.push_str(&format!("\n// -- {label}: PORT group base + pin index + mask --\n"));
        for control in pins {
            if control.pin.is_empty() {
                let p = upper_snake(&control.name);
                push_rust_const(&mut out, "u32", &format!("{p}_ADDRESS"), &format!("0x{:X}", control.address));
                continue;
            }
            let (group_base, index) = control_pin_group_base(set, &resolved.board.board, &control.pin)?;
            let p = upper_snake(&control.name);
            push_rust_const(&mut out, "u32", &format!("{p}_PORT_BASE"), &format!("0x{group_base:X}"));
            push_rust_const(&mut out, "u32", &format!("{p}_PIN"), &index.to_string());
            let (bank, bit) = pin_bank(index);
            push_rust_const(&mut out, "u32", &format!("{p}_BANK"), &bank.to_string());
            push_rust_const(&mut out, "u32", &mask_const_name(&p, bank), &format!("0x{:X}", 1u32 << bit));
            if let Some(low) = asserts_low(control) {
                push_rust_const(&mut out, "u32", &format!("{p}_ACTIVE_LOW"), if low { "1" } else { "0" });
            }
            if let Some((up, down)) = pull_flags(control) {
                push_rust_const(&mut out, "u32", &format!("{p}_PULL_UP"), if up { "1" } else { "0" });
                push_rust_const(&mut out, "u32", &format!("{p}_PULL_DOWN"), if down { "1" } else { "0" });
            }
        }
    }

    let rows_at = board_fact_rows(set, resolved)?;
    for (at, row) in rows_at.iter().enumerate() {
        let documents = documents_something(&rows_at[at + 1..]);
        match row {
            Row::Blank => out.push('\n'),
            Row::Comment(comment) => push_section_comment(&mut out, "", if documents { "///" } else { "//" }, comment),
            Row::Uint(name, value) => push_rust_const(&mut out, "u32", name, value),
            Row::Int(name, value) => push_rust_const(&mut out, "i32", name, value),
            Row::Str(name, value) => push_rust_const(&mut out, "&str", name, &format!("\"{value}\"")),
        }
    }

    finish_rust(&out)?;
    Ok(out)
}


/// The families whose strata additionally emit the Swift projection. The emitters are
/// family-generic; each family joins this list deliberately as its Swift consumers arrive.
const SWIFT_FAMILIES: &[&str] = &[
    "ch32v003",
    "nrf51",
    "nrf52833",
    "rp2040",
    "rp2350",
    "samd10",
    "samd11",
    "samd20",
    "samd21",
    "same54",
    "saml21",
    "saml22",
    "samc21",
    "samda1",
    "samha1",
    "samr21",
    "samr30",
    "stm32f7",
    "stm32l0",
    "stm32l053",
    "stm32l073",
    "stm32l476",
];

fn emit_swift_header(out: &mut String, what: &str, sources: &[String], regen: &str) {
    out.push_str(&format!(
        "// GENERATED by lamella-bsp-gen from {list} -- DO NOT EDIT.\n// Regenerate: {regen}\n//\n// {what}\n",
        list = sources.join(" + "),
    ));
}

fn push_swift_const(out: &mut String, kind: &str, name: &str, value: &str) {
    out.push_str(&format!("    public static let {name}: {kind} = {value}\n"));
}

fn finish_swift(out: &str) -> Result<(), String> {
    let mut seen = std::collections::HashSet::new();
    for line in out.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("public static let ") {
            if let Some(name) = rest.split(':').next() {
                if !seen.insert(name.trim().to_string()) {
                    return Err(format!("duplicate emitted constant '{}'", name.trim()));
                }
            }
        }
    }
    Ok(())
}

/// Emits a block layout as a Swift caseless-enum namespace: the SAME names and value
/// spellings as [`emit_layout_csharp`] (offsets, access widths, shifted field masks +
/// shifts, block constants, and the facts/channels/calibration records), so a Swift
/// layer-1 driver composes its words from exactly the constants the C# driver does.
/// C# `uint`/`int`/`double` map to Swift `UInt32`/`Int32`/`Double`.
pub fn emit_layout_swift(block: &BlockTable, source: &str, regen: &str) -> Result<String, String> {
    let mut out = String::new();
    let class = layout_class(block);
    let what = format!(
        "The {} {}{} block layout: offsets are instance-base-relative (`base + *_OFF`);\n// instance bases live in {}Instances. Widths are access widths.",
        block.family,
        block.block,
        if block.mode.is_empty() { String::new() } else { format!("-{}", block.mode) },
        pascal(&block.family),
    );
    emit_swift_header(&mut out, &what, &[source.to_string()], regen);
    out.push_str(&format!("\npublic enum {class} {{\n"));

    out.push_str("    // -- register offsets (block-relative) + access widths --\n");
    for register in &block.registers {
        push_swift_const(&mut out, "UInt32", &format!("{}_OFF", register.name), &format_int(register.offset));
        push_swift_const(&mut out, "Int32", &format!("{}_WIDTH", register.name), &register.width.to_string());
    }

    out.push_str("\n    // -- fields: <REG>_<FIELD> = the shifted mask; _LSB = the shift --\n");
    for register in &block.registers {
        for field in &register.fields {
            push_swift_const(&mut out, "UInt32", &format!("{}_{}", register.name, field.name), &format!("0x{:X}", field.mask()));
            push_swift_const(&mut out, "UInt32", &format!("{}_{}_LSB", register.name, field.name), &field.lsb.to_string());
        }
    }

    if !block.constants.is_empty() {
        out.push_str("\n    // -- block constants --\n");
        for (name, value) in &block.constants {
            let kind = if value.value < 0 { "Int32" } else { "UInt32" };
            push_swift_const(&mut out, kind, name, &format_int(*value));
        }
    }
    let prescaler = prescaler_lookup(block)?;
    if !prescaler.is_empty() {
        let arms: Vec<String> = prescaler.iter().map(|(code, division)| format!("        case {code}: return {division}
")).collect();
        out.push_str(&format!(
            "
    /// The division PRESCALER code `code` selects, from the PRESCALER_DIV constants above, or 0
    /// for a code none of them names.
    public static func prescalerDivisor(_ code: UInt32) -> UInt32 {{
        switch code {{
{}        default: return 0
        }}
    }}
",
            arms.concat()
        ));
    }

    if !block.facts.is_empty() {
        out.push_str("\n    // -- facts as data (chip/electrical facts conversions read) --\n");
        for (name, fact) in &block.facts {
            match fact {
                Fact::Int(value) => {
                    let kind = if value.value < 0 { "Int32" } else { "UInt32" };
                    push_swift_const(&mut out, kind, &pascal(name), &format_int(*value));
                }
                Fact::Float(text) => {
                    push_swift_const(&mut out, "Double", &pascal(name), text);
                }
            }
        }
    }
    let channels = family_channels(block)?;
    if !channels.is_empty() {
        out.push_str("\n    // -- channel map: Channel_<source> = the mux/AINSEL index; Channel<i>_Pin = the\n    // GPIO index a pin-fed channel taps; ChannelCount = how many rows the map has;\n    // isChannel = whether an index is one of them --\n");
        for channel in channels {
            push_swift_const(
                &mut out,
                "Int32",
                &format!("Channel_{}", pascal(&channel.source)),
                &channel.index.to_string(),
            );
        }
        for channel in channels {
            if let Some(('g', pin_index)) = split_pin(&channel.source) {
                push_swift_const(
                    &mut out,
                    "Int32",
                    &format!("Channel{}_Pin", channel.index),
                    &pin_index.to_string(),
                );
            }
        }
        push_swift_const(&mut out, "Int32", "ChannelCount", &channels.len().to_string());
        let indexes: Vec<String> = channels.iter().map(|c| c.index.to_string()).collect();
        out.push_str(&format!(
            "\n    /// Whether `channel` is the index of a row in the channel map above. The indexes need\n    /// not run without gaps, so `ChannelCount` alone does not answer this.\n    public static func isChannel(_ channel: Int32) -> Bool {{\n        switch channel {{\n        case {}: return true\n        default: return false\n        }}\n    }}\n",
            indexes.join(", ")
        ));
    }
    for record in &block.calibrations {
        out.push_str(&format!(
            "\n    // -- calibration '{}' (form: {}); integer coefficients, no hardcoding downstream --\n",
            record.name, record.form
        ));
        for (coefficient, value) in &record.coefficients {
            let kind = if value.value < 0 { "Int32" } else { "UInt32" };
            push_swift_const(
                &mut out,
                kind,
                &format!("{}_{}", pascal(&record.name), pascal(coefficient)),
                &format_int(*value),
            );
        }
    }

    out.push_str("}\n");
    finish_swift(&out)?;
    Ok(out)
}

/// Emits a family's instances as a Swift caseless-enum namespace of `static let` constants:
/// the SAME names and value spellings as [`emit_instances_csharp`], so Swift firmware and
/// every other language skin can never disagree on a placed-instance fact.
pub fn emit_instances_swift(
    instances: &InstancesTable,
    source: &str,
    regen: &str,
) -> Result<String, String> {
    let mut out = String::new();
    let class = instances_class(&instances.family);
    let what = format!(
        "The {} instance map as Swift constants: where each block copy sits and its per-instance ids.",
        instances.family,
    );
    emit_swift_header(&mut out, &what, &[source.to_string()], regen);
    out.push_str(&format!("\npublic enum {class} {{\n"));
    for row in &instances.rows {
        let prefix = upper_snake(&row.name);
        for (field, value) in instances.record.iter().zip(&row.values) {
            if *value == -1 {
                continue;
            }
            let hex = field == "base";
            let spelled = if hex { format!("0x{value:X}") } else { value.to_string() };
            push_swift_const(&mut out, "UInt32", &format!("{prefix}_{}", upper_snake(field)), &spelled);
            if let Some(stem) = field.strip_suffix("_bit") {
                push_swift_const(
                    &mut out,
                    "UInt32",
                    &format!("{prefix}_{}_MASK", upper_snake(stem)),
                    &format!("0x{:X}", 1i64 << value),
                );
            }
        }
    }
    out.push_str("}\n");
    finish_swift(&out)?;
    Ok(out)
}

/// Emits a board's bindings as a Swift caseless-enum namespace: the SAME names and value
/// spellings as [`emit_board_csharp`] (BOARD_MODEL and the carrier USB identity ride the
/// wire/USB-natural `UInt16`; every fact constant is `UInt32`). A Swift firmware project
/// adds this one generated file and reads its board truth from it alone.
pub fn emit_board_swift(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    sources: &[String],
    regen: &str,
) -> Result<String, String> {
    let BoardEmissions {
        skipped,
        driver_families,
        chip_selects: _,
        sercom_uarts: uarts,
        rp_uarts,
        esp_uarts,
        esp_buses,
        sam3x_uarts,
        st_uarts,
        st_interrupts,
        st_i2cs,
        sercom_spis,
        sercom_i2cs,
        pchctrl_uarts,
        same54_i2cs,
        same54_adcs,
        samd21_adcs,
        samd21_pwms,
        rp2350_pwms,
        rp2350_pwm_chips,
        supplies,
        pl022_spis,
        st_spis,
        nrf_twis,
        nrf_spis,
        nrf_uarts,
        dw_i2cs,
        rp_adcs,
        rp_clocks,
    } = resolve_board_emissions(set, resolved)?;

    let mut out = String::new();
    let class = bindings_class(&resolved.board.board);
    let mut what = format!(
        "The {} board bindings as Swift constants: every value below is a generation-time literal\n// derived from the strata. The board's facts are stated in board.toml.",
        resolved.board.board,
    );
    if !skipped.is_empty() {
        what.push_str(&format!(
            "\n// Not emitted (no Swift emitter exists for these binding kinds): {}.",
            skipped.join(", ")
        ));
    }
    emit_swift_header(&mut out, &what, sources, regen);
    out.push_str(&format!("\npublic enum {class} {{\n"));

    out.push_str("    // -- identity --\n");
    push_swift_const(&mut out, "UInt16", "BOARD_MODEL", &resolved.board.product_model.to_string());
    push_swift_const(&mut out, "String", "BOARD_VENDOR", &format!("\"{}\"", vendor_segment(&resolved.board.vendor)));
    if resolved.board.carrier.usb_vid > 0 {
        push_swift_const(&mut out, "UInt16", "CARRIER_USB_VID", &format!("0x{:04X}", resolved.board.carrier.usb_vid));
    }
    if resolved.board.carrier.usb_pid > 0 {
        push_swift_const(&mut out, "UInt16", "CARRIER_USB_PID", &format!("0x{:04X}", resolved.board.carrier.usb_pid));
    }

    if !driver_families.is_empty() {
        out.push_str(&driver_family_note("    "));
        for (role, family) in &driver_families {
            push_swift_const(
                &mut out,
                "String",
                &format!("{}_DRIVER_FAMILY", upper_snake(role)),
                &format!("\"{family}\""),
            );
        }
    }

    for uart in &uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n    // -- {p}: a sercom-usart binding descriptor --\n"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", uart.sercom_base));
        if uart.irq >= 0 {
            push_swift_const(&mut out, "UInt32", &format!("{p}_IRQ"), &uart.irq.to_string());
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", uart.gclk_clkctrl_value));
        push_swift_const(&mut out, "UInt32", &format!("{p}_APBC_MASK"), &format!("0x{:X}", uart.apbc_mask));
        if let Some((reg, pair)) = uart.pmux_pair {
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_REG"), &format!("0x{reg:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_PAIR"), &format!("0x{pair:X}"));
        }
        for (sig, (reg, mask, value)) in [("TX", uart.pmux_tx), ("RX", uart.pmux_rx)] {
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{sig}_REG"), &format!("0x{reg:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{sig}_MASK"), &format!("0x{mask:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{sig}_VALUE"), &format!("0x{value:X}"));
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_TX_REG"), &format!("0x{:X}", uart.pincfg_tx_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_RX_REG"), &format!("0x{:X}", uart.pincfg_rx_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_TXPO"), &uart.txpo.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_RXPO"), &uart.rxpo.to_string());
        for (suffix, divisor) in &uart.bauds {
            push_swift_const(&mut out, "UInt32", &format!("{p}_{suffix}"), &format!("0x{divisor:X}"));
        }
    }

    for uart in &pchctrl_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("
    // -- {p}: a sercom-usart binding descriptor on the PCHCTRL clock architecture.
    // The peripheral channel is an ADDRESS here rather than a field -- PCHCTRL[m] --
    // and WHICH APB mask register gates the instance is per-instance --
"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", uart.sercom_base));
        if uart.irq >= 0 {
            push_swift_const(&mut out, "UInt32", &format!("{p}_IRQ"), &uart.irq.to_string());
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_PCHCTRL_REG"), &format!("0x{:X}", uart.gclk_pchctrl_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_PCHCTRL_VALUE"), &format!("0x{:X}", uart.gclk_pchctrl_value));
        push_swift_const(&mut out, "UInt32", &format!("{p}_APB_MASK_REG"), &format!("0x{:X}", uart.apb_mask_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_APB_MASK"), &format!("0x{:X}", uart.apb_mask));
        if let Some((reg, pair)) = uart.pmux_pair {
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_REG"), &format!("0x{reg:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_PAIR"), &format!("0x{pair:X}"));
        }
        for (sig, (reg, mask, value)) in [("TX", uart.pmux_tx), ("RX", uart.pmux_rx)] {
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{sig}_REG"), &format!("0x{reg:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{sig}_MASK"), &format!("0x{mask:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{sig}_VALUE"), &format!("0x{value:X}"));
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_TX_REG"), &format!("0x{:X}", uart.pincfg_tx_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_RX_REG"), &format!("0x{:X}", uart.pincfg_rx_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_TXPO"), &uart.txpo.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_RXPO"), &uart.rxpo.to_string());
        for (suffix, divisor) in &uart.bauds {
            push_swift_const(&mut out, "UInt32", &format!("{p}_{suffix}"), &format!("0x{divisor:X}"));
        }
    }

    for uart in &rp_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n    // -- {p}: a pl011 uart binding descriptor --\n"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_RESET_MASK"), &format!("0x{:X}", uart.reset_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_IO_TX_CTRL"), &format!("0x{:X}", uart.io_tx_ctrl));
        push_swift_const(&mut out, "UInt32", &format!("{p}_IO_RX_CTRL"), &format!("0x{:X}", uart.io_rx_ctrl));
        if let Some((pads_tx, pads_rx)) = &uart.pads {
            push_swift_const(&mut out, "UInt32", &format!("{p}_PADS_TX"), &format!("0x{pads_tx:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PADS_RX"), &format!("0x{pads_rx:X}"));
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_FUNCSEL"), &uart.funcsel.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_CLK_PERI_HZ"), &uart.clk_peri_hz.to_string());
        for (suffix, ibrd, fbrd) in &uart.bauds {
            push_swift_const(&mut out, "UInt32", &format!("{p}_IBRD_{suffix}"), &ibrd.to_string());
            push_swift_const(&mut out, "UInt32", &format!("{p}_FBRD_{suffix}"), &fbrd.to_string());
        }
    }

    for uart in &esp_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n    // -- {p}: an esp32c6 hp-uart binding descriptor --\n"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PCR_CONF"), &format!("0x{:X}", uart.pcr_conf));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PCR_SCLK_CONF"), &format!("0x{:X}", uart.pcr_sclk_conf));
        push_swift_const(&mut out, "UInt32", &format!("{p}_IO_MUX_TX"), &format!("0x{:X}", uart.io_mux_tx));
        push_swift_const(&mut out, "UInt32", &format!("{p}_IO_MUX_RX"), &format!("0x{:X}", uart.io_mux_rx));
        push_swift_const(&mut out, "UInt32", &format!("{p}_MCU_SEL"), &uart.mcu_sel.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_SCLK_HZ"), &uart.sclk_hz.to_string());
    }

    for bus in &esp_buses {
        let p = &bus.prefix;
        out.push_str(&format!("\n    // -- {p}: an esp32c6 {} binding descriptor, its lines as GPIO numbers --\n", bus.kind));
        for (name, value) in bus.constants() {
            push_swift_const(&mut out, "UInt32", &format!("{p}_{name}"), &value);
        }
    }

    for uart in &sam3x_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n    // -- {p}: a sam3x uart binding descriptor --\n"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PID"), &uart.pid.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMC_PCER_REG"), &format!("0x{:X}", uart.pmc_pcer_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMC_PCER_MASK"), &format!("0x{:X}", uart.pmc_pcer_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIO_PDR_REG"), &format!("0x{:X}", uart.pio_pdr_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIO_ABSR_REG"), &format!("0x{:X}", uart.pio_absr_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIO_MASK"), &format!("0x{:X}", uart.pio_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIO_FUNC"), &uart.pio_func.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_MCK_HZ"), &uart.mck_hz.to_string());
        for (suffix, cd) in &uart.bauds {
            push_swift_const(&mut out, "UInt32", &format!("{p}_BRGR_CD_{suffix}"), &cd.to_string());
        }
    }

    for irq in &st_interrupts {
        let p = &irq.prefix;
        out.push_str(&format!("\n    // -- {p}: an st-exti binding descriptor. TOKEN is opaque: the runtime carries it from\n    // the ISR to the managed side and never decodes it. Clear EXTI_PR, then read the pad's\n    // level from PORT_IDR_REG. --\n"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_TOKEN"), &irq.token.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_EXTI_LINE"), &irq.line.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_EXTI_LINE_MASK"), &format!("0x{:X}", irq.line_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_NVIC_POSITION"), &irq.nvic_position.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_EXTI_BASE"), &format!("0x{:X}", irq.exti_base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_EXTI_PR_REG"), &format!("0x{:X}", irq.pr_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_EXTI_IMR_REG"), &format!("0x{:X}", irq.imr_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_EXTI_RTSR_REG"), &format!("0x{:X}", irq.rtsr_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_EXTI_FTSR_REG"), &format!("0x{:X}", irq.ftsr_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PORT_IDR_REG"), &format!("0x{:X}", irq.port_idr_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIN_MASK"), &format!("0x{:X}", irq.pin_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PORT_RCC_EN_REG"), &format!("0x{:X}", irq.port_rcc_en_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PORT_RCC_EN_MASK"), &format!("0x{:X}", irq.port_rcc_en_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_SYSCFG_RCC_EN_REG"), &format!("0x{:X}", irq.syscfg_rcc_en_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_SYSCFG_RCC_EN_MASK"), &format!("0x{:X}", irq.syscfg_rcc_en_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_EXTICR_REG"), &format!("0x{:X}", irq.exticr_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_EXTICR_MASK"), &format!("0x{:X}", irq.exticr_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_EXTICR_VALUE"), &format!("0x{:X}", irq.exticr_value));
    }
    for uart in &st_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("\n    // -- {p}: an st-{} binding descriptor --\n", uart.block));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", uart.base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_RCC_EN_REG"), &format!("0x{:X}", uart.rcc_en_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_RCC_EN_MASK"), &format!("0x{:X}", uart.rcc_en_mask));
        for (side, pin) in [("TX", &uart.tx), ("RX", &uart.rx)] {
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_PORT_RCC_EN_REG"), &format!("0x{:X}", pin.port_rcc_en_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_PORT_RCC_EN_MASK"), &format!("0x{:X}", pin.port_rcc_en_mask));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_MODER_REG"), &format!("0x{:X}", pin.moder_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_MODER_MASK"), &format!("0x{:X}", pin.moder_mask));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_MODER_VALUE"), &format!("0x{:X}", pin.moder_value));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_AFR_REG"), &format!("0x{:X}", pin.afr_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_AFR_MASK"), &format!("0x{:X}", pin.afr_mask));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_AFR_VALUE"), &format!("0x{:X}", pin.afr_value));
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_PCLK_HZ"), &uart.pclk_hz.to_string());
        for (suffix, divisor) in &uart.bauds {
            push_swift_const(&mut out, "UInt32", &format!("{p}_{suffix}"), &format!("0x{divisor:X}"));
        }
    }

    for spi in &sercom_spis {
        let p = &spi.prefix;
        if spi.plan_clock.is_some() {
            out.push_str(&format!("\n    // -- {p}: a sercom-spi binding descriptor (ONE plan: the composed clock word\n    // and the core-clock RATE, from which the driver derives BAUD) --\n"));
        } else {
            out.push_str(&format!("\n    // -- {p}: a sercom-spi binding descriptor (core-clock id UNSHIFTED: the\n    // consumer composes ID | GEN | CLKEN per its runtime-selected plan) --\n"));
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", spi.sercom_base));
        if spi.irq >= 0 {
            push_swift_const(&mut out, "UInt32", &format!("{p}_IRQ"), &spi.irq.to_string());
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_APBC_MASK"), &format!("0x{:X}", spi.apbc_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_CORE_ID"), &spi.gclk_core_id.to_string());
        if let Some((clkctrl, hz)) = spi.plan_clock {
            push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{clkctrl:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_CORE_CLOCK_HZ"), &hz.to_string());
        }
        for (signal, pmux_reg, pmux_shift, pincfg_reg) in &spi.signals {
            let s = upper_snake(signal);
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{s}_REG"), &format!("0x{pmux_reg:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{s}_SHIFT"), &pmux_shift.to_string());
            push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_{s}_REG"), &format!("0x{pincfg_reg:X}"));
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_FUNC"), &spi.pmux_func.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_DOPO"), &spi.dopo.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_DIPO"), &spi.dipo.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_CS_PORT_BASE"), &format!("0x{:X}", spi.cs_port_base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_CS_PIN"), &spi.cs_pin.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_CS_MASK"), &format!("0x{:X}", spi.cs_mask));
    }
    for i2c in &sercom_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("
    // -- {p}: a sercom-i2c binding descriptor (the CORE-CLOCK RATE, not a
    // divisor: an I2C bus speed is a runtime Configure choice) --
"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", i2c.sercom_base));
        if i2c.irq >= 0 {
            push_swift_const(&mut out, "UInt32", &format!("{p}_IRQ"), &i2c.irq.to_string());
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", i2c.gclk_clkctrl_value));
        push_swift_const(&mut out, "UInt32", &format!("{p}_APBC_MASK"), &format!("0x{:X}", i2c.apbc_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_REG"), &format!("0x{:X}", i2c.pmux_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_PAIR"), &format!("0x{:X}", i2c.pmux_pair));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_SDA_REG"), &format!("0x{:X}", i2c.pincfg_sda_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_SCL_REG"), &format!("0x{:X}", i2c.pincfg_scl_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_CORE_CLOCK_HZ"), &i2c.core_clock_hz.to_string());
    }
    for adc in &same54_adcs {
        let p = &adc.prefix;
        out.push_str(&format!("
    // -- {p}: a same54 adc binding descriptor. A prescaler, a calibration address and a PMUX mask --
"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_ADC_BASE"), &format!("0x{:X}", adc.adc_base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_PCHCTRL_REG"), &format!("0x{:X}", adc.gclk_pchctrl_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_PCHCTRL_VALUE"), &format!("0x{:X}", adc.gclk_pchctrl_value));
        push_swift_const(&mut out, "UInt32", &format!("{p}_CORE_CLOCK_HZ"), &adc.core_clock_hz.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_PRESCALER"), &adc.prescaler.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_APB_MASK_REG"), &format!("0x{:X}", adc.apb_mask_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_APB_MASK"), &format!("0x{:X}", adc.apb_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_CALIB_REG"), &format!("0x{:X}", adc.calib_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_NVM_CALIB_AREA"), &format!("0x{:X}", adc.nvm_calib_area));
        push_swift_const(&mut out, "UInt32", &format!("{p}_NVM_CALIB_LSB"), &adc.nvm_calib_lsb.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_REG"), &format!("0x{:X}", adc.pmux_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_MASK"), &format!("0x{:X}", adc.pmux_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_VALUE"), &format!("0x{:X}", adc.pmux_value));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_REG"), &format!("0x{:X}", adc.pincfg_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_MUXPOS"), &adc.muxpos.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_REFERENCE_UV"), &adc.reference_uv.to_string());
    }
    for adc in &samd21_adcs {
        let p = &adc.prefix;
        out.push_str(&format!("
    // -- {p}: a samd21 adc binding descriptor. The converter's clocks and prescaler, then
    // each analog pad the board wires: its channel (MUXPOS code), PMUX nibble and PINCFG byte --
"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", adc.base));
        if adc.irq >= 0 {
            push_swift_const(&mut out, "UInt32", &format!("{p}_IRQ"), &adc.irq.to_string());
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_APBC_MASK"), &format!("0x{:X}", adc.apbc_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", adc.gclk_clkctrl_value));
        push_swift_const(&mut out, "UInt32", &format!("{p}_CORE_CLOCK_HZ"), &adc.core_clock_hz.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_PRESCALER"), &adc.prescaler.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_FUNC"), &adc.pmux_func.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_REFERENCE_UV"), &adc.reference_uv.to_string());
        for pad in &adc.pads {
            let s = upper_snake(&pad.name);
            push_swift_const(&mut out, "UInt32", &format!("{p}_MUXPOS_{s}"), &pad.channel.to_string());
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{s}_REG"), &format!("0x{:X}", pad.pmux_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{s}_SHIFT"), &pad.pmux_shift.to_string());
            push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_{s}_REG"), &format!("0x{:X}", pad.pincfg_reg));
        }
    }
    for pwm in &samd21_pwms {
        let p = &pwm.prefix;
        out.push_str(&format!("
    // -- {p}: a samd21 pwm binding descriptor. The counter's clocks and size, then each
    // waveform output the board wires: its compare channel, PMUX nibble and PINCFG byte --
"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", pwm.base));
        if pwm.irq >= 0 {
            push_swift_const(&mut out, "UInt32", &format!("{p}_IRQ"), &pwm.irq.to_string());
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_APBC_MASK"), &format!("0x{:X}", pwm.apbc_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_CLKCTRL_VALUE"), &format!("0x{:X}", pwm.gclk_clkctrl_value));
        push_swift_const(&mut out, "UInt32", &format!("{p}_CORE_CLOCK_HZ"), &pwm.core_clock_hz.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_COUNTER_BITS"), &pwm.counter_bits.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_FUNC"), &pwm.pmux_func.to_string());
        for output in &pwm.outputs {
            let s = upper_snake(&output.name);
            push_swift_const(&mut out, "UInt32", &format!("{p}_CC_{s}"), &output.cc.to_string());
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{s}_REG"), &format!("0x{:X}", output.pmux_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_{s}_SHIFT"), &output.pmux_shift.to_string());
            push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_{s}_REG"), &format!("0x{:X}", output.pincfg_reg));
        }
    }
    for i2c in &same54_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("
    // -- {p}: a same54 sercom-i2c binding descriptor. A CHANNEL REGISTER and a
    // MASK REGISTER, not a composed word and a bare mask --
"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_SERCOM_BASE"), &format!("0x{:X}", i2c.sercom_base));
        if i2c.irq >= 0 {
            push_swift_const(&mut out, "UInt32", &format!("{p}_IRQ"), &i2c.irq.to_string());
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_PCHCTRL_REG"), &format!("0x{:X}", i2c.gclk_pchctrl_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_GCLK_PCHCTRL_VALUE"), &format!("0x{:X}", i2c.gclk_pchctrl_value));
        push_swift_const(&mut out, "UInt32", &format!("{p}_APB_MASK_REG"), &format!("0x{:X}", i2c.apb_mask_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_APB_MASK"), &format!("0x{:X}", i2c.apb_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_REG"), &format!("0x{:X}", i2c.pmux_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PMUX_PAIR"), &format!("0x{:X}", i2c.pmux_pair));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_SDA_REG"), &format!("0x{:X}", i2c.pincfg_sda_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PINCFG_SCL_REG"), &format!("0x{:X}", i2c.pincfg_scl_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_CORE_CLOCK_HZ"), &i2c.core_clock_hz.to_string());
    }

    for spi in &pl022_spis {
        let p = &spi.prefix;
        out.push_str(&format!("\n    // -- {p}: a pl022 spi binding descriptor (rate = a runtime configuration\n    // choice from SSPCLK -- no divisor emits) --\n"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", spi.base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_RESET_MASK"), &format!("0x{:X}", spi.reset_mask));
        for (signal, io_ctrl, pads) in &spi.signals {
            let s = upper_snake(signal);
            push_swift_const(&mut out, "UInt32", &format!("{p}_IO_{s}_CTRL"), &format!("0x{io_ctrl:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PADS_{s}"), &format!("0x{pads:X}"));
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_FUNCSEL"), &spi.funcsel.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_SSPCLK_HZ"), &spi.sspclk_hz.to_string());
    }


    for spi in &st_spis {
        let p = &spi.prefix;
        out.push_str(&format!("
    // -- {p}: an st-spi binding descriptor. NO baud emits: an SPI master's rate is a property of the ATTACHED DEVICE, and a binding names a bus. The APB rate is here and the block table states the eight prescaler codes; the driver picks --
"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", spi.base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_RCC_EN_REG"), &format!("0x{:X}", spi.rcc_en_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_RCC_EN_MASK"), &format!("0x{:X}", spi.rcc_en_mask));
        for (side, pin) in [("SCK", &spi.sck), ("MISO", &spi.miso), ("MOSI", &spi.mosi)] {
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_PORT_RCC_EN_REG"), &format!("0x{:X}", pin.port_rcc_en_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_PORT_RCC_EN_MASK"), &format!("0x{:X}", pin.port_rcc_en_mask));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_MODER_REG"), &format!("0x{:X}", pin.moder_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_MODER_MASK"), &format!("0x{:X}", pin.moder_mask));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_MODER_VALUE"), &format!("0x{:X}", pin.moder_value));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_AFR_REG"), &format!("0x{:X}", pin.afr_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_AFR_MASK"), &format!("0x{:X}", pin.afr_mask));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_AFR_VALUE"), &format!("0x{:X}", pin.afr_value));
        }
        if let Some(cs) = &spi.cs {
            push_swift_const(&mut out, "UInt32", &format!("{p}_CS_PORT_RCC_EN_REG"), &format!("0x{:X}", cs.port_rcc_en_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_CS_PORT_RCC_EN_MASK"), &format!("0x{:X}", cs.port_rcc_en_mask));
            push_swift_const(&mut out, "UInt32", &format!("{p}_CS_MODER_REG"), &format!("0x{:X}", cs.moder_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_CS_MODER_MASK"), &format!("0x{:X}", cs.moder_mask));
            push_swift_const(&mut out, "UInt32", &format!("{p}_CS_MODER_VALUE"), &format!("0x{:X}", cs.moder_value));
            push_swift_const(&mut out, "UInt32", &format!("{p}_CS_BSRR_REG"), &format!("0x{:X}", cs.bsrr_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_CS_BSRR_SET"), &format!("0x{:X}", cs.bsrr_set));
            push_swift_const(&mut out, "UInt32", &format!("{p}_CS_BSRR_CLEAR"), &format!("0x{:X}", cs.bsrr_clear));
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_PCLK_HZ"), &spi.pclk_hz.to_string());
    }

    for i2c in &st_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("\n    // -- {p}: an st-i2c binding descriptor. Both pins are open drain --\n    // a push-pull output cannot be pulled low by the device at the other end, so an\n    // acknowledge is fought instead of seen and nothing ever answers, with the mux\n    // perfectly correct. The timing words are the manual's own compliant points at\n    // this plan's kernel rate, composed here: five counts, not a divisor --\n"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", i2c.base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_RCC_EN_REG"), &format!("0x{:X}", i2c.rcc_en_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_RCC_EN_MASK"), &format!("0x{:X}", i2c.rcc_en_mask));
        for (side, pin) in [("SCL", &i2c.scl), ("SDA", &i2c.sda)] {
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_PORT_RCC_EN_REG"), &format!("0x{:X}", pin.port_rcc_en_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_PORT_RCC_EN_MASK"), &format!("0x{:X}", pin.port_rcc_en_mask));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_MODER_REG"), &format!("0x{:X}", pin.moder_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_MODER_MASK"), &format!("0x{:X}", pin.moder_mask));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_MODER_VALUE"), &format!("0x{:X}", pin.moder_value));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_AFR_REG"), &format!("0x{:X}", pin.afr_reg));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_AFR_MASK"), &format!("0x{:X}", pin.afr_mask));
            push_swift_const(&mut out, "UInt32", &format!("{p}_{side}_AFR_VALUE"), &format!("0x{:X}", pin.afr_value));
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_OTYPER_REG"), &format!("0x{:X}", i2c.otyper.0));
        push_swift_const(&mut out, "UInt32", &format!("{p}_OTYPER_SCL_MASK"), &format!("0x{:X}", i2c.otyper.1));
        push_swift_const(&mut out, "UInt32", &format!("{p}_OTYPER_SDA_MASK"), &format!("0x{:X}", i2c.otyper.2));
        push_swift_const(&mut out, "UInt32", &format!("{p}_KERNEL_HZ"), &i2c.kernel_hz.to_string());
        for (suffix, word) in &i2c.timings {
            push_swift_const(&mut out, "UInt32", &format!("{p}_{suffix}"), &format!("0x{word:X}"));
        }
    }
    for twi in &nrf_twis {
        let p = &twi.prefix;
        out.push_str(&format!("\n    // -- {p}: an nrf-twi binding descriptor --\n"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_TWI_BASE"), &format!("0x{:X}", twi.twi_base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PSEL_SCL"), &format!("0x{:X}", twi.psel_scl));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PSEL_SDA"), &format!("0x{:X}", twi.psel_sda));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIN_CNF_SCL_REG"), &format!("0x{:X}", twi.pin_cnf_scl_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIN_CNF_SDA_REG"), &format!("0x{:X}", twi.pin_cnf_sda_reg));
    }
    for spi in &nrf_spis {
        let p = &spi.prefix;
        out.push_str(&format!("
    // -- {p}: an nrf-spi binding descriptor --
"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_SPI_BASE"), &format!("0x{:X}", spi.spi_base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PSEL_SCK"), &format!("0x{:X}", spi.psel_sck));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PSEL_MOSI"), &format!("0x{:X}", spi.psel_mosi));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PSEL_MISO"), &format!("0x{:X}", spi.psel_miso));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIN_CNF_SCK_REG"), &format!("0x{:X}", spi.pin_cnf_sck_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIN_CNF_MOSI_REG"), &format!("0x{:X}", spi.pin_cnf_mosi_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIN_CNF_MISO_REG"), &format!("0x{:X}", spi.pin_cnf_miso_reg));
    }
    for uart in &nrf_uarts {
        let p = &uart.prefix;
        out.push_str(&format!("
    // -- {p}: an nrf-uart binding descriptor --
"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_UART_BASE"), &format!("0x{:X}", uart.uart_base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PSEL_TXD"), &format!("0x{:X}", uart.psel_txd));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PSEL_RXD"), &format!("0x{:X}", uart.psel_rxd));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIN_CNF_TXD_REG"), &format!("0x{:X}", uart.pin_cnf_txd_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PIN_CNF_RXD_REG"), &format!("0x{:X}", uart.pin_cnf_rxd_reg));
        for (suffix, word) in &uart.bauds {
            push_swift_const(&mut out, "UInt32", &format!("{p}_{suffix}"), &format!("0x{word:X}"));
        }
    }

    for i2c in &dw_i2cs {
        let p = &i2c.prefix;
        out.push_str(&format!("\n    // -- {p}: a dw-i2c binding descriptor (ic_clk = clk_sys on this chip; the\n    // SCL count formulas stay driver math per the official pico-sdk driver) --\n"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", i2c.base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_RESET_MASK"), &format!("0x{:X}", i2c.reset_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_IO_SDA_CTRL"), &format!("0x{:X}", i2c.io_sda_ctrl));
        push_swift_const(&mut out, "UInt32", &format!("{p}_IO_SCL_CTRL"), &format!("0x{:X}", i2c.io_scl_ctrl));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PADS_SDA"), &format!("0x{:X}", i2c.pads_sda));
        push_swift_const(&mut out, "UInt32", &format!("{p}_PADS_SCL"), &format!("0x{:X}", i2c.pads_scl));
        push_swift_const(&mut out, "UInt32", &format!("{p}_FUNCSEL"), &i2c.funcsel.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_IC_CLK_HZ"), &i2c.ic_clk_hz.to_string());
    }

    if rp2350_pwm_chips > 0 {
        out.push_str("\n    // -- the PWM chips: how many the part has, the slices its pins carry, PWM chip n being\n    // slice n --\n");
        push_swift_const(&mut out, "UInt32", "PWM_CHIP_COUNT", &rp2350_pwm_chips.to_string());
    }

    for pwm in &rp2350_pwms {
        let p = &pwm.prefix;
        out.push_str(&format!("\n    // -- {p}: an rp2350 pwm binding descriptor: one slice of the pwm block, counting on\n    // clk_sys, and each output the board routes -- its index in the slice (0 = A, 1 = B)\n    // and its pad --\n"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", pwm.base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_RESET_MASK"), &format!("0x{:X}", pwm.reset_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_SLICE"), &pwm.slice.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_FUNCSEL"), &pwm.funcsel.to_string());
        push_swift_const(&mut out, "UInt32", &format!("{p}_CLK_SYS_HZ"), &pwm.clk_sys_hz.to_string());
        for output in &pwm.outputs {
            let s = upper_snake(&output.name);
            push_swift_const(&mut out, "UInt32", &format!("{p}_OUTPUT_{s}"), &output.index.to_string());
            push_swift_const(&mut out, "UInt32", &format!("{p}_IO_{s}_CTRL"), &format!("0x{:X}", output.io_ctrl));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PADS_{s}"), &format!("0x{:X}", output.pads));
        }
    }

    for adc in &rp_adcs {
        let p = &adc.prefix;
        out.push_str(&format!("\n    // -- {p}: an rp-adc binding descriptor: the converter, the board's reference rail, and\n    // the channel map of this part's package -- each pin-fed channel's GPIO, the channels\n    // whose pad the board gives to another line or binding (RESERVED_CHANNELS, and what\n    // has each), and the twin: a second pad the board ties to a channel's own net. The\n    // calibration records are chip truth in the adc layout --\n"));
        push_swift_const(&mut out, "UInt32", &format!("{p}_BASE"), &format!("0x{:X}", adc.base));
        push_swift_const(&mut out, "UInt32", &format!("{p}_RESET_MASK"), &format!("0x{:X}", adc.reset_mask));
        push_swift_const(&mut out, "UInt32", &format!("{p}_REFERENCE_UV"), &adc.reference_uv.to_string());
        for row in rp_adc_channel_rows(adc) {
            match row {
                Row::Uint(name, value) => push_swift_const(&mut out, "UInt32", &name, &value),
                Row::Str(name, value) => push_swift_const(&mut out, "StaticString", &name, &format!("\"{value}\"")),
                _ => unreachable!("an rp adc channel map is integer and string rows"),
            }
        }
    }

    for clock in &rp_clocks {
        let s = &clock.plan;
        out.push_str("\n    // -- the clock plan (state-and-verify: the plan states the chosen PLL\n    // values AND the resulting rates; generation verified hz == xosc * fbdiv /\n    // (postdiv1 * postdiv2) and composed each PRIM word from the pll block fields).\n    // Every const carries the plan name as a suffix, the default plan included, so a\n    // name states which operating point it means -- a board may declare several --\n");
        push_swift_const(&mut out, "UInt32", &format!("XOSC_HZ_{s}"), &clock.xosc_hz.to_string());
        push_swift_const(&mut out, "UInt32", &format!("CLK_SYS_HZ_{s}"), &clock.clk_sys_hz.to_string());
        push_swift_const(&mut out, "UInt32", &format!("CLK_USB_HZ_{s}"), &clock.clk_usb_hz.to_string());
        if clock.clk_adc_hz >= 0 {
            push_swift_const(&mut out, "UInt32", &format!("CLK_ADC_HZ_{s}"), &clock.clk_adc_hz.to_string());
        }
        push_swift_const(&mut out, "UInt32", &format!("PLL_SYS_FBDIV_{s}"), &clock.pll_sys_fbdiv.to_string());
        push_swift_const(&mut out, "UInt32", &format!("PLL_SYS_PRIM_{s}"), &format!("0x{:X}", clock.pll_sys_prim));
        push_swift_const(&mut out, "UInt32", &format!("PLL_USB_FBDIV_{s}"), &clock.pll_usb_fbdiv.to_string());
        push_swift_const(&mut out, "UInt32", &format!("PLL_USB_PRIM_{s}"), &format!("0x{:X}", clock.pll_usb_prim));
    }

    for supply in &supplies {
        let p = &supply.prefix;
        out.push_str(&format!(
            "\n    // -- {p}: the part isolates the {} rail at reset, and this board uses it on {}.\n    // Set the gate's mask in its register, then the valid mask, before those pins are used --\n",
            supply.rail,
            supply.pads.join(", ")
        ));
        if let Some((reg, mask)) = supply.gate {
            push_swift_const(&mut out, "UInt32", &format!("{p}_RCC_EN_REG"), &format!("0x{reg:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_RCC_EN_MASK"), &format!("0x{mask:X}"));
        }
        push_swift_const(&mut out, "UInt32", &format!("{p}_VALID_REG"), &format!("0x{:X}", supply.valid_reg));
        push_swift_const(&mut out, "UInt32", &format!("{p}_VALID_MASK"), &format!("0x{:X}", supply.valid_mask));
    }

    let controls: Vec<(&str, &[ControlPin])> = vec![
        ("module control lines", &resolved.module_pins),
        ("on-board devices", &resolved.board.devices),
    ];
    let device_count = resolved.module_pins.len() + resolved.board.devices.len();
    push_swift_const(&mut out, "UInt32", "DEVICE_COUNT", &device_count.to_string());
    for (label, pins) in controls {
        if pins.is_empty() {
            continue;
        }
        out.push_str(&format!("\n    // -- {label}: PORT group base + pin index + mask --\n"));
        for control in pins {
            if control.pin.is_empty() {
                let p = upper_snake(&control.name);
                push_swift_const(&mut out, "UInt32", &format!("{p}_ADDRESS"), &format!("0x{:X}", control.address));
                continue;
            }
            let (group_base, index) = control_pin_group_base(set, &resolved.board.board, &control.pin)?;
            let p = upper_snake(&control.name);
            push_swift_const(&mut out, "UInt32", &format!("{p}_PORT_BASE"), &format!("0x{group_base:X}"));
            push_swift_const(&mut out, "UInt32", &format!("{p}_PIN"), &index.to_string());
            let (bank, bit) = pin_bank(index);
            push_swift_const(&mut out, "UInt32", &format!("{p}_BANK"), &bank.to_string());
            push_swift_const(&mut out, "UInt32", &mask_const_name(&p, bank), &format!("0x{:X}", 1u32 << bit));
            if let Some(low) = asserts_low(control) {
                push_swift_const(&mut out, "UInt32", &format!("{p}_ACTIVE_LOW"), if low { "1" } else { "0" });
            }
            if let Some((up, down)) = pull_flags(control) {
                push_swift_const(&mut out, "UInt32", &format!("{p}_PULL_UP"), if up { "1" } else { "0" });
                push_swift_const(&mut out, "UInt32", &format!("{p}_PULL_DOWN"), if down { "1" } else { "0" });
            }
        }
    }

    let rows_at = board_fact_rows(set, resolved)?;
    for row in rows_at.iter() {
        match row {
            Row::Blank => out.push('\n'),
            Row::Comment(comment) => push_section_comment(&mut out, "    ", "//", comment),
            Row::Uint(name, value) => push_swift_const(&mut out, "UInt32", name, value),
            Row::Int(name, value) => push_swift_const(&mut out, "Int32", name, value),
            Row::Str(name, value) => push_swift_const(&mut out, "StaticString", name, &format!("\"{value}\"")),
        }
    }

    out.push_str("}\n");
    finish_swift(&out)?;
    Ok(out)
}


/// Emits a board's bindings as the generated Python `board` module,
/// `bsp/boards/<board>/python/board.py`:
/// role handles whose values are the role-id strings, per-role FACTS dicts carrying
/// the SAME resolved values as the C# bindings class under ONE mechanical renaming rule
/// (`VCP_SERCOM_BASE` -> `FACTS["vcp"]["sercom_base"]`; the anchors stay string-greppable
/// in every emission), plus CARRIER/PLANS/DEVICES. Every value is a single resolved literal
/// with its hex spelling preserved; no imports, no arithmetic, no name references -- nothing
/// for a consumer tier to mis-fold, nothing to import-fail on a sim.
pub fn emit_board_python(
    set: &FamilySet,
    resolved: &ResolvedBoard,
    sources: &[String],
    regen: &str,
) -> Result<String, String> {
    let BoardEmissions {
        skipped,
        driver_families,
        chip_selects: _,
        sercom_uarts,
        rp_uarts,
        esp_uarts,
        esp_buses,
        sam3x_uarts,
        st_uarts,
        st_interrupts,
        st_i2cs,
        sercom_spis,
        sercom_i2cs,
        pchctrl_uarts,
        same54_i2cs,
        same54_adcs,
        samd21_adcs,
        samd21_pwms,
        rp2350_pwms,
        rp2350_pwm_chips,
        supplies,
        pl022_spis,
        st_spis,
        nrf_twis,
        nrf_spis,
        nrf_uarts,
        dw_i2cs,
        rp_adcs,
        rp_clocks: _,
    } = resolve_board_emissions(set, resolved)?;

    let mut out = String::new();
    out.push_str(&format!(
        "# GENERATED by lamella-bsp-gen from {list} -- DO NOT EDIT.\n# Regenerate: {regen}\n",
        list = sources.join(" + "),
    ));
    if !skipped.is_empty() {
        out.push_str(&format!(
            "# Not emitted (no emitter exists for these binding kinds): {}.\n",
            skipped.join(", ")
        ));
    }
    out.push('\n');
    out.push_str(&format!("BOARD = \"{}\"\n", resolved.board.board));
    out.push_str(&format!("BOARD_MODEL = {}\n", resolved.board.product_model));
    out.push_str(&format!("BOARD_VENDOR = \"{}\"\n", vendor_segment(&resolved.board.vendor)));
    if rp2350_pwm_chips > 0 {
        out.push_str(&format!("PWM_CHIP_COUNT = {rp2350_pwm_chips}\n"));
    }

    let mut roles: Vec<(&str, Vec<(String, String)>)> = Vec::new();
    for uart in &sercom_uarts {
        let mut rows = vec![
            ("kind".to_string(), "\"uart\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", uart.instance)),
            ("sercom_base".to_string(), format!("0x{:X}", uart.sercom_base)),
        ];
        if uart.irq >= 0 {
            rows.push(("irq".to_string(), uart.irq.to_string()));
        }
        rows.push(("gclk_clkctrl_value".to_string(), format!("0x{:X}", uart.gclk_clkctrl_value)));
        rows.push(("apbc_mask".to_string(), format!("0x{:X}", uart.apbc_mask)));
        if let Some((reg, pair)) = uart.pmux_pair {
            rows.push(("pmux_reg".to_string(), format!("0x{reg:X}")));
            rows.push(("pmux_pair".to_string(), format!("0x{pair:X}")));
        }
        for (sig, (reg, mask, value)) in [("tx", uart.pmux_tx), ("rx", uart.pmux_rx)] {
            rows.push((format!("pmux_{sig}_reg"), format!("0x{reg:X}")));
            rows.push((format!("pmux_{sig}_mask"), format!("0x{mask:X}")));
            rows.push((format!("pmux_{sig}_value"), format!("0x{value:X}")));
        }
        rows.push(("pincfg_tx_reg".to_string(), format!("0x{:X}", uart.pincfg_tx_reg)));
        rows.push(("pincfg_rx_reg".to_string(), format!("0x{:X}", uart.pincfg_rx_reg)));
        rows.push(("txpo".to_string(), uart.txpo.to_string()));
        rows.push(("rxpo".to_string(), uart.rxpo.to_string()));
        for (suffix, divisor) in &uart.bauds {
            rows.push((suffix.to_ascii_lowercase(), format!("0x{divisor:X}")));
        }
        roles.push((&uart.role, rows));
    }

    for uart in &pchctrl_uarts {
        let mut rows: Vec<(String, String)> = Vec::new();
        rows.push(("instance".to_string(), uart.instance.clone()));
        rows.push(("sercom_base".to_string(), format!("0x{:X}", uart.sercom_base)));
        if uart.irq >= 0 {
            rows.push(("irq".to_string(), uart.irq.to_string()));
        }
        rows.push(("gclk_pchctrl_reg".to_string(), format!("0x{:X}", uart.gclk_pchctrl_reg)));
        rows.push(("gclk_pchctrl_value".to_string(), format!("0x{:X}", uart.gclk_pchctrl_value)));
        rows.push(("apb_mask_reg".to_string(), format!("0x{:X}", uart.apb_mask_reg)));
        rows.push(("apb_mask".to_string(), format!("0x{:X}", uart.apb_mask)));
        if let Some((reg, pair)) = uart.pmux_pair {
            rows.push(("pmux_reg".to_string(), format!("0x{reg:X}")));
            rows.push(("pmux_pair".to_string(), format!("0x{pair:X}")));
        }
        for (sig, (reg, mask, value)) in [("tx", uart.pmux_tx), ("rx", uart.pmux_rx)] {
            rows.push((format!("pmux_{sig}_reg"), format!("0x{reg:X}")));
            rows.push((format!("pmux_{sig}_mask"), format!("0x{mask:X}")));
            rows.push((format!("pmux_{sig}_value"), format!("0x{value:X}")));
        }
        rows.push(("pincfg_tx_reg".to_string(), format!("0x{:X}", uart.pincfg_tx_reg)));
        rows.push(("pincfg_rx_reg".to_string(), format!("0x{:X}", uart.pincfg_rx_reg)));
        rows.push(("txpo".to_string(), uart.txpo.to_string()));
        rows.push(("rxpo".to_string(), uart.rxpo.to_string()));
        for (suffix, divisor) in &uart.bauds {
            rows.push((suffix.to_ascii_lowercase(), format!("0x{divisor:X}")));
        }
        roles.push((&uart.role, rows));
    }
    for uart in &rp_uarts {
        let mut rows = vec![
            ("kind".to_string(), "\"uart\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", uart.instance)),
            ("base".to_string(), format!("0x{:X}", uart.base)),
            ("reset_mask".to_string(), format!("0x{:X}", uart.reset_mask)),
            ("io_tx_ctrl".to_string(), format!("0x{:X}", uart.io_tx_ctrl)),
            ("io_rx_ctrl".to_string(), format!("0x{:X}", uart.io_rx_ctrl)),
        ];
        if let Some((pads_tx, pads_rx)) = &uart.pads {
            rows.push(("pads_tx".to_string(), format!("0x{pads_tx:X}")));
            rows.push(("pads_rx".to_string(), format!("0x{pads_rx:X}")));
        }
        rows.push(("funcsel".to_string(), uart.funcsel.to_string()));
        rows.push(("clk_peri_hz".to_string(), uart.clk_peri_hz.to_string()));
        for (suffix, ibrd, fbrd) in &uart.bauds {
            rows.push((format!("ibrd_{}", suffix.to_ascii_lowercase()), ibrd.to_string()));
            rows.push((format!("fbrd_{}", suffix.to_ascii_lowercase()), fbrd.to_string()));
        }
        roles.push((&uart.role, rows));
    }
    for uart in &esp_uarts {
        roles.push((
            &uart.role,
            vec![
                ("kind".to_string(), "\"uart\"".to_string()),
                ("instance".to_string(), format!("\"{}\"", uart.instance)),
                ("base".to_string(), format!("0x{:X}", uart.base)),
                ("pcr_conf".to_string(), format!("0x{:X}", uart.pcr_conf)),
                ("pcr_sclk_conf".to_string(), format!("0x{:X}", uart.pcr_sclk_conf)),
                ("io_mux_tx".to_string(), format!("0x{:X}", uart.io_mux_tx)),
                ("io_mux_rx".to_string(), format!("0x{:X}", uart.io_mux_rx)),
                ("mcu_sel".to_string(), uart.mcu_sel.to_string()),
                ("sclk_hz".to_string(), uart.sclk_hz.to_string()),
            ],
        ));
    }
    for bus in &esp_buses {
        let mut rows = vec![
            ("kind".to_string(), format!("\"{}\"", bus.kind)),
            ("instance".to_string(), format!("\"{}\"", bus.instance)),
        ];
        rows.extend(bus.constants().map(|(name, value)| (name.to_lowercase(), value)));
        roles.push((&bus.role, rows));
    }
    for uart in &sam3x_uarts {
        let mut rows = vec![
            ("kind".to_string(), "\"uart\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", uart.instance)),
            ("base".to_string(), format!("0x{:X}", uart.base)),
            ("pid".to_string(), uart.pid.to_string()),
            ("pmc_pcer_reg".to_string(), format!("0x{:X}", uart.pmc_pcer_reg)),
            ("pmc_pcer_mask".to_string(), format!("0x{:X}", uart.pmc_pcer_mask)),
            ("pio_pdr_reg".to_string(), format!("0x{:X}", uart.pio_pdr_reg)),
            ("pio_absr_reg".to_string(), format!("0x{:X}", uart.pio_absr_reg)),
            ("pio_mask".to_string(), format!("0x{:X}", uart.pio_mask)),
            ("pio_func".to_string(), uart.pio_func.to_string()),
            ("mck_hz".to_string(), uart.mck_hz.to_string()),
        ];
        for (suffix, cd) in &uart.bauds {
            rows.push((format!("brgr_cd_{}", suffix.to_ascii_lowercase()), cd.to_string()));
        }
        roles.push((&uart.role, rows));
    }
    for i2c in &st_i2cs {
        let mut rows = vec![
            ("kind".to_string(), "\"i2c\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", i2c.instance)),
            ("base".to_string(), format!("0x{:X}", i2c.base)),
            ("rcc_en_reg".to_string(), format!("0x{:X}", i2c.rcc_en_reg)),
            ("rcc_en_mask".to_string(), format!("0x{:X}", i2c.rcc_en_mask)),
            ("kernel_hz".to_string(), i2c.kernel_hz.to_string()),
        ];
        for (side, pin) in [("scl", &i2c.scl), ("sda", &i2c.sda)] {
            rows.push((format!("{side}_port_rcc_en_reg"), format!("0x{:X}", pin.port_rcc_en_reg)));
            rows.push((format!("{side}_port_rcc_en_mask"), format!("0x{:X}", pin.port_rcc_en_mask)));
            rows.push((format!("{side}_moder_reg"), format!("0x{:X}", pin.moder_reg)));
            rows.push((format!("{side}_moder_mask"), format!("0x{:X}", pin.moder_mask)));
            rows.push((format!("{side}_moder_value"), format!("0x{:X}", pin.moder_value)));
            rows.push((format!("{side}_afr_reg"), format!("0x{:X}", pin.afr_reg)));
            rows.push((format!("{side}_afr_mask"), format!("0x{:X}", pin.afr_mask)));
            rows.push((format!("{side}_afr_value"), format!("0x{:X}", pin.afr_value)));
        }
        rows.push(("otyper_reg".to_string(), format!("0x{:X}", i2c.otyper.0)));
        rows.push(("otyper_scl_mask".to_string(), format!("0x{:X}", i2c.otyper.1)));
        rows.push(("otyper_sda_mask".to_string(), format!("0x{:X}", i2c.otyper.2)));
        for (suffix, word) in &i2c.timings {
            rows.push((suffix.to_ascii_lowercase(), format!("0x{word:X}")));
        }
        roles.push((&i2c.role, rows));
    }
    for irq in &st_interrupts {
        let rows = vec![
            ("kind".to_string(), "\"interrupt\"".to_string()),
            ("token".to_string(), irq.token.to_string()),
            ("line".to_string(), irq.line.to_string()),
            ("line_mask".to_string(), format!("0x{:X}", irq.line_mask)),
            ("nvic_position".to_string(), irq.nvic_position.to_string()),
            ("exti_base".to_string(), format!("0x{:X}", irq.exti_base)),
            ("exti_pr_reg".to_string(), format!("0x{:X}", irq.pr_reg)),
            ("exti_imr_reg".to_string(), format!("0x{:X}", irq.imr_reg)),
            ("exti_rtsr_reg".to_string(), format!("0x{:X}", irq.rtsr_reg)),
            ("exti_ftsr_reg".to_string(), format!("0x{:X}", irq.ftsr_reg)),
            ("port_idr_reg".to_string(), format!("0x{:X}", irq.port_idr_reg)),
            ("pin_mask".to_string(), format!("0x{:X}", irq.pin_mask)),
            ("port_rcc_en_reg".to_string(), format!("0x{:X}", irq.port_rcc_en_reg)),
            ("port_rcc_en_mask".to_string(), format!("0x{:X}", irq.port_rcc_en_mask)),
            ("syscfg_rcc_en_reg".to_string(), format!("0x{:X}", irq.syscfg_rcc_en_reg)),
            ("syscfg_rcc_en_mask".to_string(), format!("0x{:X}", irq.syscfg_rcc_en_mask)),
            ("exticr_reg".to_string(), format!("0x{:X}", irq.exticr_reg)),
            ("exticr_mask".to_string(), format!("0x{:X}", irq.exticr_mask)),
            ("exticr_value".to_string(), format!("0x{:X}", irq.exticr_value)),
        ];
        roles.push((&irq.role, rows));
    }
    for uart in &st_uarts {
        let mut rows = vec![
            ("kind".to_string(), "\"uart\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", uart.instance)),
            ("base".to_string(), format!("0x{:X}", uart.base)),
            ("rcc_en_reg".to_string(), format!("0x{:X}", uart.rcc_en_reg)),
            ("rcc_en_mask".to_string(), format!("0x{:X}", uart.rcc_en_mask)),
            ("pclk_hz".to_string(), uart.pclk_hz.to_string()),
        ];
        for (side, pin) in [("tx", &uart.tx), ("rx", &uart.rx)] {
            rows.push((format!("{side}_port_rcc_en_reg"), format!("0x{:X}", pin.port_rcc_en_reg)));
            rows.push((format!("{side}_port_rcc_en_mask"), format!("0x{:X}", pin.port_rcc_en_mask)));
            rows.push((format!("{side}_moder_reg"), format!("0x{:X}", pin.moder_reg)));
            rows.push((format!("{side}_moder_mask"), format!("0x{:X}", pin.moder_mask)));
            rows.push((format!("{side}_moder_value"), format!("0x{:X}", pin.moder_value)));
            rows.push((format!("{side}_afr_reg"), format!("0x{:X}", pin.afr_reg)));
            rows.push((format!("{side}_afr_mask"), format!("0x{:X}", pin.afr_mask)));
            rows.push((format!("{side}_afr_value"), format!("0x{:X}", pin.afr_value)));
        }
        for (suffix, divisor) in &uart.bauds {
            rows.push((suffix.to_ascii_lowercase(), format!("0x{divisor:X}")));
        }
        roles.push((&uart.role, rows));
    }
    for spi in &sercom_spis {
        let mut rows = vec![
            ("kind".to_string(), "\"spi\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", spi.instance)),
            ("sercom_base".to_string(), format!("0x{:X}", spi.sercom_base)),
        ];
        if spi.irq >= 0 {
            rows.push(("irq".to_string(), spi.irq.to_string()));
        }
        rows.push(("apbc_mask".to_string(), format!("0x{:X}", spi.apbc_mask)));
        rows.push(("gclk_core_id".to_string(), spi.gclk_core_id.to_string()));
        if let Some((clkctrl, hz)) = spi.plan_clock {
            rows.push(("gclk_clkctrl_value".to_string(), format!("0x{clkctrl:X}")));
            rows.push(("core_clock_hz".to_string(), hz.to_string()));
        }
        for (signal, pmux_reg, pmux_shift, pincfg_reg) in &spi.signals {
            rows.push((format!("pmux_{signal}_reg"), format!("0x{pmux_reg:X}")));
            rows.push((format!("pmux_{signal}_shift"), pmux_shift.to_string()));
            rows.push((format!("pincfg_{signal}_reg"), format!("0x{pincfg_reg:X}")));
        }
        rows.push(("pmux_func".to_string(), spi.pmux_func.to_string()));
        rows.push(("dopo".to_string(), spi.dopo.to_string()));
        rows.push(("dipo".to_string(), spi.dipo.to_string()));
        rows.push(("cs_port_base".to_string(), format!("0x{:X}", spi.cs_port_base)));
        rows.push(("cs_pin".to_string(), spi.cs_pin.to_string()));
        rows.push(("cs_mask".to_string(), format!("0x{:X}", spi.cs_mask)));
        roles.push((&spi.role, rows));
    }
    for i2c in &sercom_i2cs {
        let mut rows = vec![
            ("kind".to_string(), "\"i2c\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", i2c.instance)),
            ("sercom_base".to_string(), format!("0x{:X}", i2c.sercom_base)),
        ];
        if i2c.irq >= 0 {
            rows.push(("irq".to_string(), i2c.irq.to_string()));
        }
        rows.push(("gclk_clkctrl_value".to_string(), format!("0x{:X}", i2c.gclk_clkctrl_value)));
        rows.push(("apbc_mask".to_string(), format!("0x{:X}", i2c.apbc_mask)));
        rows.push(("pmux_reg".to_string(), format!("0x{:X}", i2c.pmux_reg)));
        rows.push(("pmux_pair".to_string(), format!("0x{:X}", i2c.pmux_pair)));
        rows.push(("pincfg_sda_reg".to_string(), format!("0x{:X}", i2c.pincfg_sda_reg)));
        rows.push(("pincfg_scl_reg".to_string(), format!("0x{:X}", i2c.pincfg_scl_reg)));
        rows.push(("core_clock_hz".to_string(), i2c.core_clock_hz.to_string()));
        roles.push((&i2c.role, rows));
    }
    for adc in &same54_adcs {
        let rows = vec![
            ("kind".to_string(), "\"adc\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", adc.instance)),
            ("adc_base".to_string(), format!("0x{:X}", adc.adc_base)),
            ("gclk_pchctrl_reg".to_string(), format!("0x{:X}", adc.gclk_pchctrl_reg)),
            ("gclk_pchctrl_value".to_string(), format!("0x{:X}", adc.gclk_pchctrl_value)),
            ("core_clock_hz".to_string(), adc.core_clock_hz.to_string()),
            ("prescaler".to_string(), adc.prescaler.to_string()),
            ("apb_mask_reg".to_string(), format!("0x{:X}", adc.apb_mask_reg)),
            ("apb_mask".to_string(), format!("0x{:X}", adc.apb_mask)),
            ("calib_reg".to_string(), format!("0x{:X}", adc.calib_reg)),
            ("nvm_calib_area".to_string(), format!("0x{:X}", adc.nvm_calib_area)),
            ("nvm_calib_lsb".to_string(), adc.nvm_calib_lsb.to_string()),
            ("pmux_reg".to_string(), format!("0x{:X}", adc.pmux_reg)),
            ("pmux_mask".to_string(), format!("0x{:X}", adc.pmux_mask)),
            ("pmux_value".to_string(), format!("0x{:X}", adc.pmux_value)),
            ("pincfg_reg".to_string(), format!("0x{:X}", adc.pincfg_reg)),
            ("muxpos".to_string(), adc.muxpos.to_string()),
            ("reference_uv".to_string(), adc.reference_uv.to_string()),
        ];
        roles.push((&adc.role, rows));
    }
    for adc in &samd21_adcs {
        let mut rows = vec![
            ("kind".to_string(), "\"adc\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", adc.instance)),
            ("base".to_string(), format!("0x{:X}", adc.base)),
        ];
        if adc.irq >= 0 {
            rows.push(("irq".to_string(), adc.irq.to_string()));
        }
        rows.push(("apbc_mask".to_string(), format!("0x{:X}", adc.apbc_mask)));
        rows.push(("gclk_clkctrl_value".to_string(), format!("0x{:X}", adc.gclk_clkctrl_value)));
        rows.push(("core_clock_hz".to_string(), adc.core_clock_hz.to_string()));
        rows.push(("prescaler".to_string(), adc.prescaler.to_string()));
        rows.push(("pmux_func".to_string(), adc.pmux_func.to_string()));
        rows.push(("reference_uv".to_string(), adc.reference_uv.to_string()));
        for pad in &adc.pads {
            let s = snake(&pad.name);
            rows.push((format!("muxpos_{s}"), pad.channel.to_string()));
            rows.push((format!("pmux_{s}_reg"), format!("0x{:X}", pad.pmux_reg)));
            rows.push((format!("pmux_{s}_shift"), pad.pmux_shift.to_string()));
            rows.push((format!("pincfg_{s}_reg"), format!("0x{:X}", pad.pincfg_reg)));
        }
        roles.push((&adc.role, rows));
    }
    for pwm in &samd21_pwms {
        let mut rows = vec![
            ("kind".to_string(), "\"pwm\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", pwm.instance)),
            ("base".to_string(), format!("0x{:X}", pwm.base)),
        ];
        if pwm.irq >= 0 {
            rows.push(("irq".to_string(), pwm.irq.to_string()));
        }
        rows.push(("apbc_mask".to_string(), format!("0x{:X}", pwm.apbc_mask)));
        rows.push(("gclk_clkctrl_value".to_string(), format!("0x{:X}", pwm.gclk_clkctrl_value)));
        rows.push(("core_clock_hz".to_string(), pwm.core_clock_hz.to_string()));
        rows.push(("counter_bits".to_string(), pwm.counter_bits.to_string()));
        rows.push(("pmux_func".to_string(), pwm.pmux_func.to_string()));
        for output in &pwm.outputs {
            let s = snake(&output.name);
            rows.push((format!("cc_{s}"), output.cc.to_string()));
            rows.push((format!("pmux_{s}_reg"), format!("0x{:X}", output.pmux_reg)));
            rows.push((format!("pmux_{s}_shift"), output.pmux_shift.to_string()));
            rows.push((format!("pincfg_{s}_reg"), format!("0x{:X}", output.pincfg_reg)));
        }
        roles.push((&pwm.role, rows));
    }
    for i2c in &same54_i2cs {
        let mut rows = vec![
            ("kind".to_string(), "\"i2c\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", i2c.instance)),
            ("sercom_base".to_string(), format!("0x{:X}", i2c.sercom_base)),
        ];
        if i2c.irq >= 0 {
            rows.push(("irq".to_string(), i2c.irq.to_string()));
        }
        rows.push(("gclk_pchctrl_reg".to_string(), format!("0x{:X}", i2c.gclk_pchctrl_reg)));
        rows.push(("gclk_pchctrl_value".to_string(), format!("0x{:X}", i2c.gclk_pchctrl_value)));
        rows.push(("apb_mask_reg".to_string(), format!("0x{:X}", i2c.apb_mask_reg)));
        rows.push(("apb_mask".to_string(), format!("0x{:X}", i2c.apb_mask)));
        rows.push(("pmux_reg".to_string(), format!("0x{:X}", i2c.pmux_reg)));
        rows.push(("pmux_pair".to_string(), format!("0x{:X}", i2c.pmux_pair)));
        rows.push(("pincfg_sda_reg".to_string(), format!("0x{:X}", i2c.pincfg_sda_reg)));
        rows.push(("pincfg_scl_reg".to_string(), format!("0x{:X}", i2c.pincfg_scl_reg)));
        rows.push(("core_clock_hz".to_string(), i2c.core_clock_hz.to_string()));
        roles.push((&i2c.role, rows));
    }
    for spi in &pl022_spis {
        let mut rows = vec![
            ("kind".to_string(), "\"spi\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", spi.instance)),
            ("base".to_string(), format!("0x{:X}", spi.base)),
            ("reset_mask".to_string(), format!("0x{:X}", spi.reset_mask)),
        ];
        for (signal, io_ctrl, pads) in &spi.signals {
            rows.push((format!("io_{signal}_ctrl"), format!("0x{io_ctrl:X}")));
            rows.push((format!("pads_{signal}"), format!("0x{pads:X}")));
        }
        rows.push(("funcsel".to_string(), spi.funcsel.to_string()));
        rows.push(("sspclk_hz".to_string(), spi.sspclk_hz.to_string()));
        roles.push((&spi.role, rows));
    }
    for spi in &st_spis {
        let mut rows = vec![
            ("kind".to_string(), "\"spi\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", spi.instance)),
            ("base".to_string(), format!("0x{:X}", spi.base)),
            ("rcc_en_reg".to_string(), format!("0x{:X}", spi.rcc_en_reg)),
            ("rcc_en_mask".to_string(), format!("0x{:X}", spi.rcc_en_mask)),
        ];
        for (side, pin) in [("sck", &spi.sck), ("miso", &spi.miso), ("mosi", &spi.mosi)] {
            rows.push((format!("{side}_port_rcc_en_reg"), format!("0x{:X}", pin.port_rcc_en_reg)));
            rows.push((format!("{side}_port_rcc_en_mask"), format!("0x{:X}", pin.port_rcc_en_mask)));
            rows.push((format!("{side}_moder_reg"), format!("0x{:X}", pin.moder_reg)));
            rows.push((format!("{side}_moder_mask"), format!("0x{:X}", pin.moder_mask)));
            rows.push((format!("{side}_moder_value"), format!("0x{:X}", pin.moder_value)));
            rows.push((format!("{side}_afr_reg"), format!("0x{:X}", pin.afr_reg)));
            rows.push((format!("{side}_afr_mask"), format!("0x{:X}", pin.afr_mask)));
            rows.push((format!("{side}_afr_value"), format!("0x{:X}", pin.afr_value)));
        }
        if let Some(cs) = &spi.cs {
            rows.push(("cs_port_rcc_en_reg".to_string(), format!("0x{:X}", cs.port_rcc_en_reg)));
            rows.push(("cs_port_rcc_en_mask".to_string(), format!("0x{:X}", cs.port_rcc_en_mask)));
            rows.push(("cs_moder_reg".to_string(), format!("0x{:X}", cs.moder_reg)));
            rows.push(("cs_moder_mask".to_string(), format!("0x{:X}", cs.moder_mask)));
            rows.push(("cs_moder_value".to_string(), format!("0x{:X}", cs.moder_value)));
            rows.push(("cs_bsrr_reg".to_string(), format!("0x{:X}", cs.bsrr_reg)));
            rows.push(("cs_bsrr_set".to_string(), format!("0x{:X}", cs.bsrr_set)));
            rows.push(("cs_bsrr_clear".to_string(), format!("0x{:X}", cs.bsrr_clear)));
        }
        rows.push(("pclk_hz".to_string(), spi.pclk_hz.to_string()));
        roles.push((&spi.role, rows));
    }
    for twi in &nrf_twis {
        roles.push((
            &twi.role,
            vec![
                ("kind".to_string(), "\"i2c\"".to_string()),
                ("instance".to_string(), format!("\"{}\"", twi.instance)),
                ("twi_base".to_string(), format!("0x{:X}", twi.twi_base)),
                ("psel_scl".to_string(), format!("0x{:X}", twi.psel_scl)),
                ("psel_sda".to_string(), format!("0x{:X}", twi.psel_sda)),
                ("pin_cnf_scl_reg".to_string(), format!("0x{:X}", twi.pin_cnf_scl_reg)),
                ("pin_cnf_sda_reg".to_string(), format!("0x{:X}", twi.pin_cnf_sda_reg)),
            ],
        ));
    }
    for spi in &nrf_spis {
        roles.push((
            &spi.role,
            vec![
                ("kind".to_string(), "\"spi\"".to_string()),
                ("instance".to_string(), format!("\"{}\"", spi.instance)),
                ("spi_base".to_string(), format!("0x{:X}", spi.spi_base)),
                ("psel_sck".to_string(), format!("0x{:X}", spi.psel_sck)),
                ("psel_mosi".to_string(), format!("0x{:X}", spi.psel_mosi)),
                ("psel_miso".to_string(), format!("0x{:X}", spi.psel_miso)),
                ("pin_cnf_sck_reg".to_string(), format!("0x{:X}", spi.pin_cnf_sck_reg)),
                ("pin_cnf_mosi_reg".to_string(), format!("0x{:X}", spi.pin_cnf_mosi_reg)),
                ("pin_cnf_miso_reg".to_string(), format!("0x{:X}", spi.pin_cnf_miso_reg)),
            ],
        ));
    }
    for uart in &nrf_uarts {
        let mut rows = vec![
            ("kind".to_string(), "\"uart\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", uart.instance)),
            ("uart_base".to_string(), format!("0x{:X}", uart.uart_base)),
            ("psel_txd".to_string(), format!("0x{:X}", uart.psel_txd)),
            ("psel_rxd".to_string(), format!("0x{:X}", uart.psel_rxd)),
            ("pin_cnf_txd_reg".to_string(), format!("0x{:X}", uart.pin_cnf_txd_reg)),
            ("pin_cnf_rxd_reg".to_string(), format!("0x{:X}", uart.pin_cnf_rxd_reg)),
        ];
        for (suffix, word) in &uart.bauds {
            rows.push((suffix.to_ascii_lowercase(), format!("0x{word:X}")));
        }
        roles.push((&uart.role, rows));
    }
    for i2c in &dw_i2cs {
        roles.push((
            &i2c.role,
            vec![
                ("kind".to_string(), "\"i2c\"".to_string()),
                ("instance".to_string(), format!("\"{}\"", i2c.instance)),
                ("base".to_string(), format!("0x{:X}", i2c.base)),
                ("reset_mask".to_string(), format!("0x{:X}", i2c.reset_mask)),
                ("io_sda_ctrl".to_string(), format!("0x{:X}", i2c.io_sda_ctrl)),
                ("io_scl_ctrl".to_string(), format!("0x{:X}", i2c.io_scl_ctrl)),
                ("pads_sda".to_string(), format!("0x{:X}", i2c.pads_sda)),
                ("pads_scl".to_string(), format!("0x{:X}", i2c.pads_scl)),
                ("funcsel".to_string(), i2c.funcsel.to_string()),
                ("ic_clk_hz".to_string(), i2c.ic_clk_hz.to_string()),
            ],
        ));
    }
    for pwm in &rp2350_pwms {
        let mut rows = vec![
            ("kind".to_string(), "\"pwm\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", pwm.instance)),
            ("base".to_string(), format!("0x{:X}", pwm.base)),
            ("reset_mask".to_string(), format!("0x{:X}", pwm.reset_mask)),
            ("slice".to_string(), pwm.slice.to_string()),
            ("funcsel".to_string(), pwm.funcsel.to_string()),
            ("clk_sys_hz".to_string(), pwm.clk_sys_hz.to_string()),
        ];
        for output in &pwm.outputs {
            let s = snake(&output.name);
            rows.push((format!("output_{s}"), output.index.to_string()));
            rows.push((format!("io_{s}_ctrl"), format!("0x{:X}", output.io_ctrl)));
            rows.push((format!("pads_{s}"), format!("0x{:X}", output.pads)));
        }
        roles.push((&pwm.role, rows));
    }
    for adc in &rp_adcs {
        let mut rows = vec![
            ("kind".to_string(), "\"adc\"".to_string()),
            ("instance".to_string(), format!("\"{}\"", adc.instance)),
            ("base".to_string(), format!("0x{:X}", adc.base)),
            ("reset_mask".to_string(), format!("0x{:X}", adc.reset_mask)),
            ("reference_uv".to_string(), adc.reference_uv.to_string()),
        ];
        let head = format!("{}_", adc.prefix);
        for row in rp_adc_channel_rows(adc) {
            let (name, value) = match row {
                Row::Uint(name, value) => (name, value),
                Row::Str(name, value) => (name, format!("\"{value}\"")),
                _ => unreachable!("an rp adc channel map is integer and string rows"),
            };
            let key = name.strip_prefix(&head).expect("every channel-map row carries the binding's prefix");
            rows.push((key.to_lowercase(), value));
        }
        roles.push((&adc.role, rows));
    }

    for (role, rows) in &mut roles {
        let Some((_, family)) = driver_families.iter().find(|(r, _)| r == role) else {
            return Err(format!(
                "{}: role '{role}' has a descriptor but no driver family -- the two are recorded together, so one without the other is a generator defect",
                resolved.board.board
            ));
        };
        let at = rows.iter().position(|(key, _)| key == "kind").map_or(0, |at| at + 1);
        rows.insert(at, ("driver_family".to_string(), format!("\"{family}\"")));
    }

    out.push_str(
        "\n# Role handles: the ONLY peripheral names an app sees. The value of a\n# role handle is its role-id string; the runtime resolves role -> facts through FACTS\n# below, never through a surface-private enum.\n",
    );
    for (role, _) in &roles {
        out.push_str(&format!("{} = \"{role}\"\n", upper_snake(role)));
    }

    let carrier = &resolved.board.carrier;
    out.push_str("\nCARRIER = {\n");
    out.push_str(&format!("    \"kind\": \"{}\",\n", carrier.kind));
    if carrier.usb_vid > 0 {
        out.push_str(&format!("    \"usb_vid\": 0x{:04X},\n", carrier.usb_vid));
    }
    if carrier.usb_pid > 0 {
        out.push_str(&format!("    \"usb_pid\": 0x{:04X},\n", carrier.usb_pid));
    }
    if !carrier.role.is_empty() {
        out.push_str(&format!("    \"role\": \"{}\",\n", carrier.role));
    }
    out.push_str("}\n");

    out.push_str(
        "\n# Per-role descriptor dicts, grouped by the role each belongs to.\n# Emitted from this board's facts, like every other language's support for it:\n# an UPPER_SNAKE name in the shared facts is a lowercase key here.\n#\n# \"kind\" and \"driver_family\" are read TOGETHER and neither answers alone: kind is what the\n# application asked for -- a uart, an spi -- and driver_family is which REGISTER MAP is behind\n# it, as <chip family>-<block>. One SERCOM block serves uart, spi and i2c, so the block does not\n# name a driver; a uart is a different register map on every family, so the kind does not either.\nFACTS = {\n",
    );
    for (role, rows) in &roles {
        out.push_str(&format!("    \"{role}\": {{\n"));
        for (key, value) in rows {
            out.push_str(&format!("        \"{key}\": {value},\n"));
        }
        out.push_str("    },\n");
    }
    out.push_str("}\n");

    out.push_str(
        "\n# The chip's instance map: every block this family places, with its base address and\n# the block layout it follows. A role descriptor above states a PERIPHERAL; a bring-up also\n# touches blocks that belong to the chip rather than to any one role -- an oscillator, a clock\n# controller, a reset controller -- and those are one per chip, so they are stated once here.\n# Each row carries whatever this family's record declares -- a base always, and per-instance
# facts like a clock channel or a bus-enable bit where the family states them. Register offsets
# and bit encodings belong to the driver that knows the block, not here.\nINSTANCES = {\n",
    );
    for row in &set.instances.rows {
        let mut entry = format!("    \"{}\": {{\"block\": \"{}\"", row.name, row.block);
        for (at, field) in set.instances.record.iter().enumerate() {
            let Some(value) = row.values.get(at) else { continue };
            if *value < 0 {
                continue;
            }
            entry.push_str(&format!(", \"{field}\": 0x{value:X}"));
        }
        out.push_str(&format!("{entry}}},\n"));
    }
    out.push_str("}\n");

    out.push_str("\nPLANS = {\n");
    for plan in &resolved.board.plans {
        let mut entry = format!(
            "    \"{}\": {{\"default\": {}, \"source\": \"{}\"",
            plan.name,
            if plan.default { "True" } else { "False" },
            plan.source
        );
        for (key, value) in &plan.rates {
            entry.push_str(&format!(", \"{key}\": {value}"));
        }
        entry.push_str("},\n");
        out.push_str(&entry);
    }
    out.push_str("}\n");

    if !supplies.is_empty() {
        out.push_str(
            "\n# Supply rails this board's pads ride, which the part isolates at reset. Before any of a\n# rail's pads is touched, set the gate's mask in its register, then the valid mask.\nSUPPLIES = {\n",
        );
        for supply in &supplies {
            let pads: Vec<String> = supply.pads.iter().map(|pad| format!("\"{pad}\"")).collect();
            let mut entry = format!("    \"{}\": {{\"pads\": [{}]", supply.rail, pads.join(", "));
            if let Some((reg, mask)) = supply.gate {
                entry.push_str(&format!(", \"rcc_en_reg\": 0x{reg:X}, \"rcc_en_mask\": 0x{mask:X}"));
            }
            entry.push_str(&format!(
                ", \"valid_reg\": 0x{:X}, \"valid_mask\": 0x{:X}}},\n",
                supply.valid_reg, supply.valid_mask
            ));
            out.push_str(&entry);
        }
        out.push_str("}\n");
    }

    out.push_str(
        "\n# On-board devices + module control lines: PORT group base + pin index + mask + polarity.\n# Emitted from this board's facts; each supported language states the same set in its\n# own idiom.\nDEVICES = {\n",
    );
    for control in resolved.module_pins.iter().chain(resolved.board.devices.iter()) {
        let kind = if control.kind.is_empty() {
            String::new()
        } else {
            format!("\"kind\": \"{}\", ", control.kind)
        };
        if control.pin.is_empty() {
            out.push_str(&format!(
                "    \"{}\": {{{kind}\"role\": \"{}\", \"address\": 0x{:X}}},\n",
                control.name, control.role, control.address
            ));
            continue;
        }
        let (group_base, index) = control_pin_group_base(set, &resolved.board.board, &control.pin)?;
        let polarity = match asserts_low(control) {
            Some(true) => ", \"active_low\": True".to_string(),
            Some(false) => ", \"active_low\": False".to_string(),
            None => String::new(),
        };
        let pull = match pull_flags(control) {
            Some((up, down)) => format!(
                ", \"pull_up\": {}, \"pull_down\": {}",
                if up { "True" } else { "False" },
                if down { "True" } else { "False" }
            ),
            None => String::new(),
        };
        let (bank, bit) = pin_bank(index);
        let mask_key = if bank == 0 { "mask".to_string() } else { format!("bank{bank}_mask") };
        out.push_str(&format!(
            "    \"{}\": {{{kind}\"port_base\": 0x{group_base:X}, \"pin\": {index}, \"bank\": {bank}, \"{mask_key}\": 0x{:X}{polarity}{pull}}},\n",
            control.name,
            1u32 << bit,
        ));
    }
    out.push_str("}\n");

    if !resolved.board.memory.is_empty() {
        out.push_str(
            "\n# Memory regions the board fits. A region with a \"controller\" does not exist until\n# that instance is brought up; touching it first is a bus fault, not a wrong value.\nMEMORY = {\n",
        );
        for region in &resolved.board.memory {
            let mut entry = format!("    \"{}\": {{\"kind\": \"{}\"", region.name, region.kind);
            if region.base >= 0 {
                entry.push_str(&format!(", \"base\": 0x{:X}", region.base));
            }
            entry.push_str(&format!(", \"size\": 0x{:X}", region.size));
            if region.device_size >= 0 && region.device_size != region.size {
                entry.push_str(&format!(", \"device_size\": 0x{:X}", region.device_size));
            }
            if !region.controller.is_empty() {
                entry.push_str(&format!(", \"controller\": \"{}\"", region.controller));
            }
            if !region.part.is_empty() {
                entry.push_str(&format!(", \"part\": \"{}\"", region.part));
            }
            entry.push_str(&format!(
                ", \"optional\": {}",
                if region.optional { "True" } else { "False" }
            ));
            let device: Vec<String> = memory_device_rows(set, resolved, region)?
                .iter()
                .filter_map(|row| {
                    let head = format!("MEMORY_{}_", upper_snake(&region.name));
                    match row {
                        Row::Uint(name, value) | Row::Int(name, value) => {
                            Some(format!("\"{}\": {value}", name.strip_prefix(&head)?.to_lowercase()))
                        }
                        Row::Str(name, value) => {
                            Some(format!("\"{}\": \"{value}\"", name.strip_prefix(&head)?.to_lowercase()))
                        }
                        _ => None,
                    }
                })
                .collect();
            if !device.is_empty() {
                entry.push_str(&format!(", \"device\": {{{}}}", device.join(", ")));
            }
            entry.push_str("},\n");
            out.push_str(&entry);
        }
        out.push_str("}\n");
    }

    if !resolved.board.discriminators.is_empty() {
        out.push_str(
            "\n# What an attached board can be asked, to confirm it is the board an image was built\n# for. A chip identity register cannot answer this alone: the parts that separate one board\n# from its sibling are soldered outside the die, so a bare board answers the same identity as\n# a populated one. Each row names the CLAIM it reaches -- \"part\", or \"memory:<region>\" -- and\n# the rung a successful read of its kind establishes. A region's ACCESSIBLE size is reachable\n# only at \"exercised\": an identity read reports the fitted device, and a board may wire less\n# of a device than it holds.\nDISCRIMINATORS = {\n",
        );
        for row in &resolved.board.discriminators {
            out.push_str(&format!(
                "    \"{}\": {{\"confirms\": \"{}\", \"validation\": \"{}\", \"expect\": 0x{:X}, \"reads\": \"{}\"}},\n",
                row.name, row.confirms, row.validation, row.expect, row.reads
            ));
        }
        out.push_str("}\n");
    }

    if !resolved.board.connectors.is_empty() {
        out.push_str(
            "\n# The sockets a removable module plugs into. The socket is board truth -- it is on the\n# schematic and identical on every unit -- and what is plugged into it is not, so no entry here\n# names a module. \"buses\" holds the roles a socket brings out whole; \"pins\" holds the single\n# lines, each under the standard's own name for that position. Which of a socket's protocols an\n# attached module speaks is a property of the module, so a board that offers several states all\n# of them and chooses none.\nCONNECTORS = {\n",
        );
        for connector in &resolved.board.connectors {
            let buses: Vec<String> = connector
                .buses
                .iter()
                .map(|bus| format!("\"{}\": \"{}\"", bus.signal, bus.role))
                .collect();
            let mut pins: Vec<String> = Vec::new();
            for line in &connector.pins {
                let (group_base, index) =
                    control_pin_group_base(set, &resolved.board.board, &line.pin)?;
                let (bank, bit) = pin_bank(index);
                let mask_key = if bank == 0 { "mask".to_string() } else { format!("bank{bank}_mask") };
                pins.push(format!(
                    "\"{}\": {{\"port_base\": 0x{group_base:X}, \"pin\": {index}, \"bank\": {bank}, \"{mask_key}\": 0x{:X}}}",
                    line.signal,
                    1u32 << bit
                ));
            }
            out.push_str(&format!(
                "    \"{}\": {{\"standard\": \"{}\", \"buses\": {{{}}}, \"pins\": {{{}}}}},\n",
                connector.name,
                connector.standard,
                buses.join(", "),
                pins.join(", ")
            ));
        }
        out.push_str("}\n");
    }
    Ok(out)
}


/// One part family's tables: the optional authoring base plus every part that is emitted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceSet {
    /// The part family id (the `parts/<family>/` directory name).
    pub family: String,
    /// The family's authoring base, when it has one.
    pub base: Option<DeviceTable>,
    /// The emitted parts, sorted by part id.
    pub parts: Vec<DeviceTable>,
}

/// Loads `parts/<family>/*.toml` -- the authoring base (at most one) and every part.
pub fn load_device_family(repo_root: &std::path::Path, family: &str) -> Result<DeviceSet, String> {
    let dir = repo_root.join("parts").join(family);
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .collect();
    paths.sort();

    let mut set = DeviceSet { family: family.to_string(), ..DeviceSet::default() };
    for path in &paths {
        let Strata::Device(table) = parse(&read(path)?)? else {
            return Err(format!("{}: expected kind = \"device\" or \"device-base\"", path.display()));
        };
        if table.family != family {
            return Err(format!("{}: part belongs to family '{}'", path.display(), table.family));
        }
        if table.is_base {
            if set.base.is_some() {
                return Err(format!(
                    "{}: family '{family}' declares a second base -- a member states its deltas against exactly one table",
                    path.display()
                ));
            }
            set.base = Some(table);
        } else {
            set.parts.push(table);
        }
    }
    if set.parts.is_empty() {
        return Err(format!("parts/{family}: no part declares kind = \"device\""));
    }
    set.parts.sort_by(|a, b| a.part.cmp(&b.part));
    Ok(set)
}

/// Merges a named-section list: the base's rows in base order, each REPLACED WHOLE by a
/// member's row of the same name, and the member's new rows appended in member order.
///
/// Whole replacement rather than a per-key merge is the load-bearing choice. Two members of one
/// family can give the same register's codes different meanings -- the BMx280 standby codes
/// '110'/'111' are 2 s / 4 s on one member and 10 ms / 20 ms on the other -- and a half-inherited
/// encoding is silently wrong for one of them.
fn merge_named<T: Clone>(base: &[T], member: &[T], name: impl Fn(&T) -> String) -> Vec<T> {
    let mut out: Vec<T> = base.to_vec();
    for row in member {
        match out.iter().position(|existing| name(existing) == name(row)) {
            Some(at) => out[at] = row.clone(),
            None => out.push(row.clone()),
        }
    }
    out
}

/// Resolves a part against its family base and returns a FULLY FLATTENED table.
///
/// Inheritance is an authoring convenience and stops here: nothing downstream ever reads an
/// inherited value, because a value that is only ever inherited is pinned in no emitted artifact
/// and so cannot be checked for drift between languages.
///
/// Every section merges by whole named row (see [`merge_named`]) -- except `[identity]`, which
/// merges per key, because it is the one section the schema deliberately SPLITS: the base states
/// where to look and each member states what to accept there.
pub fn resolve_device(set: &DeviceSet, part: &DeviceTable) -> Result<DeviceTable, String> {
    if let Some(sourcing) = part.sourcing.as_ref().filter(|s| s.facts == "secondary") {
        if !sourcing.derived_from.is_empty() {
            if sourcing.derived_from == part.part {
                return Err(format!(
                    "part '{}': [sourcing] derived_from names the part itself, which states nothing about where its facts came from",
                    part.part
                ));
            }
            if !set.parts.iter().any(|p| p.part == sourcing.derived_from) {
                return Err(format!(
                    "part '{}': [sourcing] derived_from names '{}', which is not a part of family '{}'",
                    part.part, sourcing.derived_from, set.family
                ));
            }
        }
    }
    let base = match part.base.as_str() {
        "" => None,
        named => {
            let base = set.base.as_ref().filter(|b| b.family == named).ok_or_else(|| {
                format!(
                    "part '{}' names base '{named}', which is not this family's `kind = \"device-base\"` table",
                    part.part
                )
            })?;
            Some(base)
        }
    };
    let Some(base) = base else { return Ok(part.clone()) };

    let mut identity = base.identity.clone().unwrap_or_default();
    if let Some(member) = &part.identity {
        if member.reg.value != 0 || member.width != 0 {
            identity.reg = member.reg;
            identity.width = member.width;
        }
        if !member.values.is_empty() {
            identity.values = member.values.clone();
        }
    }

    Ok(DeviceTable {
        family: part.family.clone(),
        part: part.part.clone(),
        base: part.base.clone(),
        is_base: false,
        buses: merge_named(&base.buses, &part.buses, |b| b.name.clone()),
        address: part.address.clone().or_else(|| base.address.clone()),
        identity: Some(identity),
        sourcing: part.sourcing.clone(),
        registers: merge_named(&base.registers, &part.registers, |r| r.name.clone()),
        enums: merge_named(&base.enums, &part.enums, |e| e.name.clone()),
        burst_length: if part.burst_length >= 0 { part.burst_length } else { base.burst_length },
        calibrations: merge_named(&base.calibrations, &part.calibrations, |c| c.name.clone()),
        sequences: merge_named(&base.sequences, &part.sequences, |(n, _)| n.clone()),
    })
}

/// Checks a FLATTENED part: what a driver would otherwise discover only when the part failed to
/// answer, and what a reference from one section to another would otherwise emit as a dangling
/// name that compiles.
fn validate_device(part: &DeviceTable) -> Result<(), String> {
    let who = format!("part '{}'", part.part);
    let sourcing = part.sourcing.as_ref().ok_or_else(|| {
        format!(
            "{who} states no [sourcing] -- every part declares where its facts came from and how far it has been validated, so a catalog can be ranked rather than trusted whole"
        )
    })?;
    if !SOURCING_FACTS.contains(&sourcing.facts.as_str()) {
        return Err(format!(
            "{who}: [sourcing] facts is '{}', which is not one of {}",
            sourcing.facts,
            SOURCING_FACTS.join(", ")
        ));
    }
    if !SOURCING_VALIDATION.contains(&sourcing.validation.as_str()) {
        return Err(format!(
            "{who}: [sourcing] validation is '{}', which is not one of {}",
            sourcing.validation,
            SOURCING_VALIDATION.join(", ")
        ));
    }
    if sourcing.facts == "secondary" && sourcing.derived_from.is_empty() {
        return Err(format!(
            "{who}: [sourcing] facts is 'secondary' but names no derived_from -- a second-hand fact must name the part whose document carries it"
        ));
    }
    if sourcing.facts == "primary" && !sourcing.derived_from.is_empty() {
        return Err(format!(
            "{who}: [sourcing] facts is 'primary' and also names derived_from '{}' -- a part read from its own datasheet derives from nothing",
            sourcing.derived_from
        ));
    }
    if sourcing.validation != "none" && sourcing.evidence.is_empty() {
        return Err(format!(
            "{who}: [sourcing] validation is '{}' but no evidence is stated -- a validation rank names what the part was observed to do",
            sourcing.validation
        ));
    }
    if sourcing.validation == "none" && !sourcing.evidence.is_empty() {
        return Err(format!(
            "{who}: [sourcing] validation is 'none' but evidence is stated -- evidence that earns no rank reads as a validation the table is not claiming"
        ));
    }
    let identity = part
        .identity
        .as_ref()
        .ok_or_else(|| format!("{who} states no [identity] -- it is what tells two parts sharing a footprint apart"))?;
    if identity.absent.is_empty() {
        if identity.width == 0 {
            return Err(format!("{who}: the identity register declares no width"));
        }
        if identity.values.is_empty() {
            return Err(format!(
                "{who}: the identity accepts no value -- a part states the SET its identity register may answer, and a part rejected for answering an unlisted value reads as no part at all"
            ));
        }
    } else {
        if identity.reg.value != 0 || identity.width != 0 || !identity.values.is_empty() {
            return Err(format!(
                "{who}: [identity] states 'absent' AND a register, width or value -- a part either has an identity or it does not, and stating both leaves a consumer to pick"
            ));
        }
        if sourcing.validation == "identified" {
            return Err(format!(
                "{who}: [sourcing] validation is 'identified' while [identity] states the part has none -- there is no register to answer, so nothing could have earned that rung"
            ));
        }
    }
    if identity.absent.is_empty() {
        if let Some(mapped) = part.registers.iter().find(|r| r.reg.value == identity.reg.value) {
            if mapped.width != identity.width {
                return Err(format!(
                    "{who}: [identity] reads register 0x{:X} as {} bits and [registers.{}] declares it {} bits",
                    identity.reg.value, identity.width, mapped.name, mapped.width
                ));
            }
        }
    }
    if part.buses.is_empty() {
        return Err(format!("{who} declares no bus -- there is no way to reach it"));
    }
    if let Some(address) = &part.address {
        if part.bus(&address.bus).is_none() {
            return Err(format!("{who}: [address] rides bus '{}', which the part does not declare", address.bus));
        }
    }
    for record in &part.calibrations {
        if record.form.is_empty() {
            return Err(format!("{who}: calibration '{}' names no form", record.name));
        }
        for depends in &record.depends_on {
            if !part.calibrations.iter().any(|c| &c.name == depends) {
                return Err(format!(
                    "{who}: calibration '{}' depends on '{depends}', which the part does not describe",
                    record.name
                ));
            }
        }
        for read in &record.reads {
            if read.width == 0 {
                return Err(format!("{who}: calibration read '{}' declares no width", read.name));
            }
        }
    }
    for (sequence, steps) in &part.sequences {
        for (at, step) in steps.iter().enumerate() {
            if step.step.is_empty() {
                return Err(format!("{who}: sequence '{sequence}' step {at} names no step"));
            }
            let target = if step.register.is_empty() { &step.from } else { &step.register };
            if target.is_empty() {
                return Err(format!("{who}: sequence '{sequence}' step {at} names no register"));
            }
            let Some(register) = part.register(target) else {
                return Err(format!(
                    "{who}: sequence '{sequence}' step {at} names register '{target}', which the part does not declare"
                ));
            };
            if !step.field.is_empty() && !register.fields.iter().any(|f| f.name == step.field) {
                return Err(format!(
                    "{who}: sequence '{sequence}' step {at} names field '{}.{}', which the register does not declare",
                    target, step.field
                ));
            }
            if !step.length_from.is_empty() && device_length(part, &step.length_from).is_none() {
                return Err(format!(
                    "{who}: sequence '{sequence}' step {at} takes its length from '{}', which resolves to nothing",
                    step.length_from
                ));
            }
        }
    }
    Ok(())
}

/// Resolves a step's `length_from` reference against the flattened table. The reference exists
/// so a base can state WHERE a burst length comes from while each member states the value; it
/// is resolved here so no emitted artifact carries a name a reader has to chase.
fn device_length(part: &DeviceTable, reference: &str) -> Option<i64> {
    match reference {
        "measurement.burst_length" if part.burst_length >= 0 => Some(part.burst_length),
        _ => None,
    }
}

/// The generated class name for a part: `Bme280Part`. The `Part` suffix names the stratum the
/// way `Layout` / `Instances` / `Bindings` name theirs, and keeps the generated table from ever
/// colliding with a hand-written driver of the part's own name.
#[must_use]
pub fn part_class(part: &str) -> String {
    format!("{}Part", pascal(part))
}

/// One line of a part's emission. The four emitters render this ONE ordered list rather than
/// each composing its own, so a part's names and values are identical across languages by
/// construction and not by four code paths agreeing.
enum Row {
    /// A section comment (each language spells its own marker).
    Comment(String),
    /// A blank separator line.
    Blank,
    /// An unsigned integer constant: name, and the value EXACTLY as spelled.
    Uint(String, String),
    /// A signed integer constant.
    Int(String, String),
    /// A string constant -- a named dispatch, an access, or a provenance name.
    Str(String, String),
}

fn uint(rows: &mut Vec<Row>, name: String, value: String) {
    rows.push(Row::Uint(name, value));
}

fn text(rows: &mut Vec<Row>, name: String, value: &str) {
    rows.push(Row::Str(name, value.to_string()));
}

fn number(rows: &mut Vec<Row>, name: String, value: Int) {
    if value.value < 0 {
        rows.push(Row::Int(name, format_int(value)));
    } else {
        rows.push(Row::Uint(name, format_int(value)));
    }
}

fn section(rows: &mut Vec<Row>, comment: String) {
    rows.push(Row::Blank);
    rows.push(Row::Comment(comment));
}

/// Builds the flattened part's emission rows, in one order every language follows.
fn device_rows(part: &DeviceTable) -> Result<Vec<Row>, String> {
    validate_device(part)?;
    let mut rows = Vec::new();
    text(&mut rows, "PART".to_string(), &part.part);
    text(&mut rows, "FAMILY".to_string(), &part.family);

    let sourcing = part.sourcing.as_ref().expect("validated present");
    section(
        &mut rows,
        "sourcing: how far this part is established, on two INDEPENDENT axes -- a part can be \
         strong on one and absent on the other, which is why they are not one rank. FACTS is \
         `primary` (read from the part's own datasheet) or `secondary` (a primary vendor statement \
         about this part carried by another document, named by DERIVED_FROM). VALIDATION is `none` \
         (no physical part of this type has been made to answer), `identified` (one answered its \
         identity register, against a negative control that tells the part from the wire) or \
         `exercised` (one produced measurements a driver decoded). Anything above `none` states \
         what was observed in EVIDENCE."
            .to_string(),
    );
    text(&mut rows, "SOURCING_FACTS".to_string(), &sourcing.facts);
    if !sourcing.derived_from.is_empty() {
        text(&mut rows, "SOURCING_DERIVED_FROM".to_string(), &sourcing.derived_from);
    }
    text(&mut rows, "SOURCING_VALIDATION".to_string(), &sourcing.validation);
    if !sourcing.evidence.is_empty() {
        text(&mut rows, "SOURCING_EVIDENCE".to_string(), &sourcing.evidence);
    }

    let identity = part.identity.as_ref().expect("validated present");
    if !identity.absent.is_empty() {
        section(
            &mut rows,
            "identity: this part has none, and that is a fact about the part rather than a gap in \
             this table. There is no register to read, so nothing can confirm which part answered \
             an address -- the `identified` validation rung is unreachable for it by construction, \
             and confidence has to be earned by exercising it instead."
                .to_string(),
        );
        text(&mut rows, "IDENTITY_ABSENT".to_string(), &identity.absent);
    } else {
        section(
            &mut rows,
            "identity: the accepted values are a SET. A driver that accepts only one of them rejects a genuine part, and a rejected part reads as no part at all -- so on a mismatch, name the id received AND this set.".to_string(),
        );
        number(&mut rows, "IDENTITY_REG".to_string(), identity.reg);
        uint(&mut rows, "IDENTITY_WIDTH".to_string(), identity.width.to_string());
        uint(&mut rows, "IDENTITY_VALUE_COUNT".to_string(), identity.values.len().to_string());
    }
    for (at, value) in identity.values.iter().enumerate() {
        number(&mut rows, format!("IDENTITY_VALUE_{at}"), *value);
    }

    if let Some(address) = &part.address {
        section(
            &mut rows,
            "address: a base plus which pin contributes which bit. The part states the range; a carrier fixes the straps, so no strap is defaulted here.".to_string(),
        );
        text(&mut rows, "ADDRESS_BUS".to_string(), &address.bus);
        number(&mut rows, "ADDRESS_BASE".to_string(), address.base);
        uint(&mut rows, "ADDRESS_STRAP_COUNT".to_string(), address.straps.len().to_string());
        for strap in &address.straps {
            let prefix = format!("ADDRESS_STRAP_{}", upper_snake(&strap.pin));
            uint(&mut rows, format!("{prefix}_BIT"), strap.bit.to_string());
            number(&mut rows, format!("{prefix}_LOW"), strap.low);
            number(&mut rows, format!("{prefix}_HIGH"), strap.high);
        }
    }

    section(
        &mut rows,
        "buses: the register MAP is shared between a part's buses; the ADDRESS TRANSFORM is not, so each states its own as a named dispatch. A path that took the wrong one is wrong by a fixed bit, and on one direction only.".to_string(),
    );
    uint(&mut rows, "BUS_COUNT".to_string(), part.buses.len().to_string());
    for bus in &part.buses {
        let prefix = format!("BUS_{}", upper_snake(&bus.name));
        text(&mut rows, format!("{prefix}_KIND"), &bus.kind);
        text(&mut rows, format!("{prefix}_REGISTER_READ_TRANSFORM"), &bus.register_read_transform);
        text(&mut rows, format!("{prefix}_REGISTER_WRITE_TRANSFORM"), &bus.register_write_transform);
        text(&mut rows, format!("{prefix}_READ_PROTOCOL"), &bus.read_protocol);
        if !bus.modes.is_empty() {
            uint(&mut rows, format!("{prefix}_MODE_COUNT"), bus.modes.len().to_string());
            for (at, mode) in bus.modes.iter().enumerate() {
                number(&mut rows, format!("{prefix}_MODE_{at}"), *mode);
            }
        }
    }

    if !part.registers.is_empty() {
    section(
        &mut rows,
        "registers: `_REG` is the address written on the wire -- an operand, NOT an offset to add to an instance base. Fields carry the shifted mask and its shift.".to_string(),
    );
    for register in &part.registers {
        let prefix = upper_snake(&register.name);
        number(&mut rows, format!("{prefix}_REG"), register.reg);
        uint(&mut rows, format!("{prefix}_WIDTH"), register.width.to_string());
        if !register.access.is_empty() {
            text(&mut rows, format!("{prefix}_ACCESS"), &register.access);
        }
        for field in &register.fields {
            let name = format!("{prefix}_{}", upper_snake(&field.name));
            uint(&mut rows, name.clone(), format!("0x{:X}", field.mask()));
            uint(&mut rows, format!("{name}_LSB"), field.lsb.to_string());
        }
    }
    }

    if !part.enums.is_empty() {
        section(&mut rows, "encodings: the codes a field takes, as this part reads them.".to_string());
        for encoding in &part.enums {
            let prefix = upper_snake(&encoding.name);
            for (member, code) in &encoding.members {
                number(&mut rows, format!("{prefix}_{}", upper_snake(member)), *code);
            }
        }
    }

    if part.burst_length >= 0 {
        section(
            &mut rows,
            "measurement: the part holds a whole data block steady for the duration of one burst, so a byte-at-a-time read can mix two conversions.".to_string(),
        );
        uint(&mut rows, "BURST_LENGTH".to_string(), part.burst_length.to_string());
    }

    for record in &part.calibrations {
        let prefix = upper_snake(&record.name);
        section(
            &mut rows,
            format!(
                "calibration '{}': these parameters are READ from the part and are per-device -- they are not constants and must not be baked into a driver. `_FORM` selects hand-written per-language arithmetic; signedness is not uniform, and reading it backwards yields a plausible wrong answer rather than an error.",
                record.name
            ),
        );
        text(&mut rows, format!("{prefix}_FORM"), &record.form);
        if !record.byte_order.is_empty() {
            text(&mut rows, format!("{prefix}_BYTE_ORDER"), &record.byte_order);
        }
        if !record.output_scale.is_empty() {
            text(&mut rows, format!("{prefix}_OUTPUT_SCALE"), &record.output_scale);
        }
        if !record.depends_on.is_empty() {
            uint(&mut rows, format!("{prefix}_DEPENDS_ON_COUNT"), record.depends_on.len().to_string());
            for (at, depends) in record.depends_on.iter().enumerate() {
                text(&mut rows, format!("{prefix}_DEPENDS_ON_{at}"), depends);
            }
        }
        uint(&mut rows, format!("{prefix}_READ_COUNT"), record.reads.len().to_string());
        for read in &record.reads {
            let name = format!("{prefix}_{}", upper_snake(&read.name));
            number(&mut rows, format!("{name}_REG"), read.reg);
            uint(&mut rows, format!("{name}_WIDTH"), read.width.to_string());
            uint(&mut rows, format!("{name}_SIGNED"), u32::from(read.signed).to_string());
            if !read.packing.is_empty() {
                text(&mut rows, format!("{name}_PACKING"), &read.packing);
            }
        }
    }

    for (name, steps) in &part.sequences {
        let prefix = upper_snake(name);
        section(
            &mut rows,
            format!(
                "sequence '{name}': declarative steps, resolved here so a step carries its own register and mask. The description is transport agnostic -- one step list describes an I2C transaction, an SPI one, and a call through a host import alike."
            ),
        );
        uint(&mut rows, format!("{prefix}_STEP_COUNT"), steps.len().to_string());
        for (at, step) in steps.iter().enumerate() {
            let name = format!("{prefix}_STEP_{at}");
            text(&mut rows, format!("{name}_OP"), &step.step);
            let target = if step.register.is_empty() { &step.from } else { &step.register };
            let register = part.register(target).expect("validated present");
            if step.field.is_empty() {
                text(&mut rows, format!("{name}_TARGET"), target);
            } else {
                text(&mut rows, format!("{name}_TARGET"), &format!("{target}.{}", step.field));
            }
            number(&mut rows, format!("{name}_REG"), register.reg);
            if let Some(field) = register.fields.iter().find(|f| f.name == step.field) {
                uint(&mut rows, format!("{name}_MASK"), format!("0x{:X}", field.mask()));
                uint(&mut rows, format!("{name}_LSB"), field.lsb.to_string());
            }
            if let Some(value) = step.value {
                number(&mut rows, format!("{name}_VALUE"), value);
            }
            if !step.length_from.is_empty() {
                let length = device_length(part, &step.length_from).expect("validated resolvable");
                uint(&mut rows, format!("{name}_LENGTH"), length.to_string());
            }
            uint(&mut rows, format!("{name}_BOUNDED"), u32::from(step.bounded).to_string());
        }
    }

    let mut seen = std::collections::HashSet::new();
    for row in &rows {
        let name = match row {
            Row::Uint(name, _) | Row::Int(name, _) | Row::Str(name, _) => name,
            _ => continue,
        };
        if !seen.insert(name.clone()) {
            return Err(format!("part '{}': two facts emit the constant '{name}'", part.part));
        }
        if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(format!(
                "part '{}': the fact '{name}' does not spell an identifier -- a part's key becomes a constant name in every emitted language",
                part.part
            ));
        }
    }
    for row in &rows {
        if let Row::Str(name, value) = row {
            if value.contains('"') || value.contains('\\') {
                return Err(format!(
                    "part '{}': the value of '{name}' carries a quote or a backslash, which no emitted string literal can hold",
                    part.part
                ));
            }
        }
    }
    Ok(rows)
}

/// The generated class name for a family's INVARIANT facts: `Bmx280Common`.
#[must_use]
pub fn common_class(family: &str) -> String {
    format!("{}Common", pascal(family))
}

/// The rows every member of a family emits IDENTICALLY -- same name, same kind, same value.
///
/// Why this exists, and why it is an intersection rather than the authoring base emitted. A part
/// FAMILY has a hand-written driver base in every language (the parts share a register map, so
/// their drivers share code), and a per-part-only emission gives that base nothing to reference:
/// it would have to name one member's class arbitrarily, or reach every fact through a dozen
/// virtual properties.
///
/// Emitting the authoring base would be the wrong fix, because a member may OVERRIDE a shared
/// register and a base that carried the pre-override value would be silently wrong for exactly
/// that member. An intersection cannot be: the day a member overrides a fact, that fact LEAVES
/// this class, and the shared driver base that used it stops compiling -- which is the failure
/// that is wanted, at the moment it becomes true.
///
/// The section comments of the first member are carried only where a fact under them survived.
fn common_rows(parts: &[DeviceTable]) -> Result<Vec<Row>, String> {
    let per_part: Vec<Vec<Row>> = parts.iter().map(device_rows).collect::<Result<_, _>>()?;
    let Some((first, rest)) = per_part.split_first() else { return Ok(Vec::new()) };

    let key = |row: &Row| {
        let ranked = |name: &String| !name.starts_with("SOURCING_");
        match row {
            Row::Uint(name, value) if ranked(name) => Some((name.clone(), format!("u{value}"))),
            Row::Int(name, value) if ranked(name) => Some((name.clone(), format!("i{value}"))),
            Row::Str(name, value) if ranked(name) => Some((name.clone(), format!("s{value}"))),
            _ => None,
        }
    };
    let shared: std::collections::HashSet<(String, String)> = rest
        .iter()
        .map(|rows| rows.iter().filter_map(key).collect::<std::collections::HashSet<_>>())
        .fold(first.iter().filter_map(key).collect(), |acc, next| {
            acc.intersection(&next).cloned().collect()
        });

    let mut out: Vec<Row> = Vec::new();
    let mut pending: Vec<Row> = Vec::new();
    for row in first {
        match row {
            Row::Blank | Row::Comment(_) => pending.push(match row {
                Row::Comment(text) => Row::Comment(text.clone()),
                _ => Row::Blank,
            }),
            _ => {
                if key(row).is_some_and(|k| shared.contains(&k)) {
                    out.append(&mut pending);
                    out.push(match row {
                        Row::Uint(n, v) => Row::Uint(n.clone(), v.clone()),
                        Row::Int(n, v) => Row::Int(n.clone(), v.clone()),
                        Row::Str(n, v) => Row::Str(n.clone(), v.clone()),
                        _ => unreachable!("matched a constant row"),
                    });
                } else {
                    pending.clear();
                }
            }
        }
    }
    Ok(out)
}

/// What a family's invariant emission says it is.
fn common_what(family: &str, parts: &[DeviceTable]) -> String {
    let members: Vec<&str> = parts.iter().map(|p| p.part.as_str()).collect();
    format!(
        "The facts every {family} member states identically, computed across {}. Code shared\n\
         // across the family's parts may rely on them. Each member's own table also spells out\n\
         // every one of these facts.",
        members.join(", "),
    )
}

/// What every language's header says a part emission is. Written with the C#/Rust/Swift comment
/// marker; the Python emitter rewrites the continuations to its own.
fn device_what(part: &DeviceTable) -> String {
    format!(
        "The {} part table, flattened: every value it inherits from its family is spelled out here.\n\
         // A part is a device reached over a bus, not the chip the program runs on: a board states\n\
         // which buses exist, this table states the part's identity, and a probe joins the two at\n\
         // run time.",
        part.part,
    )
}

/// Renders a row list as a C# facts class.
fn render_csharp(
    class: &str,
    what: &str,
    rows: &[Row],
    sources: &[String],
    regen: &str,
) -> Result<String, String> {
    let mut out = String::new();
    emit_header(&mut out, class, what, sources, regen);
    let rows_at = rows;
    for (at, row) in rows_at.iter().enumerate() {
        let documents = documents_something(&rows_at[at + 1..]);
        match row {
            Row::Blank => out.push('\n'),
            Row::Comment(comment) => push_section_comment(&mut out, "        ", if documents { "///" } else { "//" }, comment),
            Row::Uint(name, value) => push_const(&mut out, "uint", name, value),
            Row::Int(name, value) => push_const(&mut out, "int", name, value),
            Row::Str(name, value) => push_const(&mut out, "string", name, &format!("\"{value}\"")),
        }
    }
    finish_class(&mut out)?;
    Ok(out)
}

/// Renders a row list as a Rust `pub const` module, name/value-identical to the C#.
fn render_rust(what: &str, rows: &[Row], sources: &[String], regen: &str) -> Result<String, String> {
    let mut out = String::new();
    emit_rust_header(&mut out, what, sources, regen);
    let rows_at = rows;
    for (at, row) in rows_at.iter().enumerate() {
        let documents = documents_something(&rows_at[at + 1..]);
        match row {
            Row::Blank => out.push('\n'),
            Row::Comment(comment) => push_section_comment(&mut out, "", if documents { "///" } else { "//" }, comment),
            Row::Uint(name, value) => push_rust_const(&mut out, "u32", name, value),
            Row::Int(name, value) => push_rust_const(&mut out, "i32", name, value),
            Row::Str(name, value) => push_rust_const(&mut out, "&str", name, &format!("\"{value}\"")),
        }
    }
    finish_rust(&out)?;
    Ok(out)
}

/// Renders a row list as a Swift caseless-enum namespace, name/value-identical to the C#. A
/// named dispatch rides `StaticString`, which a Swift image with no heap can hold.
fn render_swift(
    class: &str,
    what: &str,
    rows: &[Row],
    sources: &[String],
    regen: &str,
) -> Result<String, String> {
    let mut out = String::new();
    emit_swift_header(&mut out, what, sources, regen);
    out.push_str(&format!("\npublic enum {class} {{\n"));
    let rows_at = rows;
    for row in rows_at.iter() {
        match row {
            Row::Blank => out.push('\n'),
            Row::Comment(comment) => push_section_comment(&mut out, "    ", "//", comment),
            Row::Uint(name, value) => push_swift_const(&mut out, "UInt32", name, value),
            Row::Int(name, value) => push_swift_const(&mut out, "Int32", name, value),
            Row::Str(name, value) => push_swift_const(&mut out, "StaticString", name, &format!("\"{value}\"")),
        }
    }
    out.push_str("}\n");
    finish_swift(&out)?;
    Ok(out)
}

/// Renders a row list as a Python module of the SAME names and value spellings. A part has no
/// roles, so unlike a board's `board.py` this is flat -- one truth, one shape.
fn render_python(what: &str, rows: &[Row], sources: &[String], regen: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# GENERATED by lamella-bsp-gen from {list} -- DO NOT EDIT.\n# Regenerate: {regen}\n#\n# {what}\n",
        list = sources.join(" + "),
        what = what.replace("\n//", "\n#"),
    ));
    let rows_at = rows;
    for row in rows_at.iter() {
        match row {
            Row::Blank => out.push('\n'),
            Row::Comment(comment) => push_section_comment(&mut out, "", "#", comment),
            Row::Uint(name, value) | Row::Int(name, value) => {
                out.push_str(&format!("{name} = {value}\n"));
            }
            Row::Str(name, value) => out.push_str(&format!("{name} = \"{value}\"\n")),
        }
    }
    out
}

/// Emits the flattened part table as a C# facts class.
pub fn emit_part_csharp(part: &DeviceTable, sources: &[String], regen: &str) -> Result<String, String> {
    render_csharp(&part_class(&part.part), &device_what(part), &device_rows(part)?, sources, regen)
}

/// Emits the flattened part table as a Rust `pub const` module.
pub fn emit_part_rust(part: &DeviceTable, sources: &[String], regen: &str) -> Result<String, String> {
    render_rust(&device_what(part), &device_rows(part)?, sources, regen)
}

/// Emits the flattened part table as a Swift caseless-enum namespace.
pub fn emit_part_swift(part: &DeviceTable, sources: &[String], regen: &str) -> Result<String, String> {
    render_swift(&part_class(&part.part), &device_what(part), &device_rows(part)?, sources, regen)
}

/// Emits the flattened part table as a Python module.
pub fn emit_part_python(part: &DeviceTable, sources: &[String], regen: &str) -> Result<String, String> {
    Ok(render_python(&device_what(part), &device_rows(part)?, sources, regen))
}

/// Generates every artifact of a part family: per part, the flattened table in all four
/// languages boards emit today. Every part emits every language deliberately -- gate B's whole
/// value is that a concrete value cannot drift between languages, which only holds for a
/// language the value is actually spelled in.
pub fn generate_parts(repo_root: &std::path::Path, family: &str) -> Result<Vec<Generated>, String> {
    let regen = format!("cargo run -p lamella-bsp-gen -- gen-parts . {family}");
    let set = load_device_family(repo_root, family)?;
    let mut out = Vec::new();
    let mut resolved_parts = Vec::new();
    for part in &set.parts {
        let resolved = resolve_device(&set, part)?;
        let mut sources = vec![format!("parts/{family}/{}.toml", part.part)];
        if !part.base.is_empty() {
            sources.push(format!("parts/{family}/{}.toml", part.base));
        }
        let id = &resolved.part;
        out.push(Generated {
            path: format!("parts/{family}/csharp/{}.g.cs", part_class(id)),
            contents: emit_part_csharp(&resolved, &sources, &regen)?,
        });
        out.push(Generated {
            path: format!("parts/{family}/rust/{}_part.rs", snake(id)),
            contents: emit_part_rust(&resolved, &sources, &regen)?,
        });
        out.push(Generated {
            path: format!("parts/{family}/swift/{}.swift", part_class(id)),
            contents: emit_part_swift(&resolved, &sources, &regen)?,
        });
        out.push(Generated {
            path: format!("parts/{family}/python/{}.py", snake(id)),
            contents: emit_part_python(&resolved, &sources, &regen)?,
        });
        resolved_parts.push(resolved);
    }

    if resolved_parts.len() >= 2 {
        let rows = common_rows(&resolved_parts)?;
        let what = common_what(family, &resolved_parts);
        let mut sources: Vec<String> =
            resolved_parts.iter().map(|p| format!("parts/{family}/{}.toml", p.part)).collect();
        if let Some(base) = &set.base {
            sources.push(format!("parts/{family}/{}.toml", base.family));
        }
        let class = common_class(family);
        out.push(Generated {
            path: format!("parts/{family}/csharp/{class}.g.cs"),
            contents: render_csharp(&class, &what, &rows, &sources, &regen)?,
        });
        out.push(Generated {
            path: format!("parts/{family}/rust/{}_common.rs", snake(family)),
            contents: render_rust(&what, &rows, &sources, &regen)?,
        });
        out.push(Generated {
            path: format!("parts/{family}/swift/{class}.swift"),
            contents: render_swift(&class, &what, &rows, &sources, &regen)?,
        });
        out.push(Generated {
            path: format!("parts/{family}/python/{}_common.py", snake(family)),
            contents: render_python(&what, &rows, &sources, &regen),
        });
    }
    Ok(out)
}


/// The C# class name for an extension's emission.
pub fn extension_class(extension: &str) -> String {
    format!("{}Extension", pascal(extension))
}

/// Loads a connector standard from `ext/standards/<standard>.toml`.
pub fn load_standard(
    repo_root: &std::path::Path,
    standard: &str,
) -> Result<HeaderStandardTable, String> {
    let path = repo_root.join(format!("ext/standards/{standard}.toml"));
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("ext/standards/{standard}.toml: {error}"))?;
    match parse(&text).map_err(|error| format!("ext/standards/{standard}.toml: {error}"))? {
        Strata::HeaderStandard(table) => {
            if table.standard != standard {
                return Err(format!(
                    "ext/standards/{standard}.toml declares standard '{}' -- the file name IS the id",
                    table.standard
                ));
            }
            Ok(table)
        }
        _ => Err(format!("ext/standards/{standard}.toml is not a header standard")),
    }
}

/// Loads an extension from `ext/<extension>/extension.toml`, together with the standard it names.
pub fn load_extension(
    repo_root: &std::path::Path,
    extension: &str,
) -> Result<(ExtensionTable, HeaderStandardTable), String> {
    let path = repo_root.join(format!("ext/{extension}/extension.toml"));
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("ext/{extension}/extension.toml: {error}"))?;
    let table = match parse(&text)
        .map_err(|error| format!("ext/{extension}/extension.toml: {error}"))?
    {
        Strata::Extension(table) => table,
        _ => return Err(format!("ext/{extension}/extension.toml is not an extension")),
    };
    if table.extension != extension {
        return Err(format!(
            "ext/{extension}/extension.toml declares extension '{}' -- the directory name IS the id",
            table.extension
        ));
    }
    let standard = load_standard(repo_root, &table.standard)?;

    for position in table.required_positions() {
        match standard.pin(&position) {
            None => {
                let spelling = standard
                    .pins
                    .iter()
                    .find(|row| row.aka == position)
                    .map(|row| format!(" -- the standard spells it '{}'", row.signal))
                    .unwrap_or_default();
                return Err(format!(
                    "extension '{}' uses position '{position}', which the '{}' standard does not define{spelling}. A join key is a name, and a name that matches nothing joins to nothing SILENTLY -- so this refuses rather than resolving to an empty set.",
                    table.extension, table.standard
                ));
            }
            Some(row) if !row.routable => {
                return Err(format!(
                    "extension '{}' uses position '{position}', which the '{}' standard marks unroutable ({}). A host cannot wire it to a pad, so nothing can resolve through it.",
                    table.extension, table.standard, row.description
                ));
            }
            Some(_) => {}
        }
    }

    for socket in &table.sockets {
        let vocabulary = load_standard(repo_root, &socket.standard)?;
        for line in &socket.lines {
            match vocabulary.pin(&line.signal) {
                None => {
                    return Err(format!(
                        "extension '{}': socket '{}' wires position '{}', which the '{}' standard does not define -- a module naming the standard's positions would find nothing behind it",
                        table.extension, socket.name, line.signal, socket.standard
                    ));
                }
                Some(row) if !row.routable => {
                    return Err(format!(
                        "extension '{}': socket '{}' wires position '{}', which the '{}' standard marks unroutable ({})",
                        table.extension, socket.name, line.signal, socket.standard, row.description
                    ));
                }
                Some(_) => {}
            }
        }
    }
    Ok((table, standard))
}

/// Every extension directory under `ext/`, sorted.
///
/// A directory qualifies by holding an `extension.toml`, not by being a directory. `ext/` also
/// holds `standards/`, the connector vocabularies the boards join through, and it may hold other
/// folders that are not extensions later. A walk keyed on "is a
/// directory" adopts each of those as an extension and fails on the file it then cannot open --
/// so the marker file is the test, and a directory that is not an extension is skipped because it
/// does not claim to be one rather than because this list was updated.
pub fn extensions(repo_root: &std::path::Path) -> Result<Vec<String>, String> {
    let mut found: Vec<String> = std::fs::read_dir(repo_root.join("ext"))
        .map_err(|error| format!("ext/: {error}"))?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().join("extension.toml").is_file())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    found.sort();
    Ok(found)
}

/// The positions an extension needs that a socket does NOT bring out, in the extension's order.
///
/// Empty means it fits. This is the whole verdict a host can give about a removable board without
/// anyone declaring that one is plugged in: an extension states what it needs, a socket states what
/// it offers, and the difference is computable. It answers about the WIRING only -- whether a
/// driver exists for what is on the extension is a different question with a different answer.
pub fn extension_gaps(connector: &Connector, extension: &ExtensionTable) -> Vec<String> {
    extension
        .required_positions()
        .into_iter()
        .filter(|position| !connector.pins.iter().any(|line| line.signal == *position))
        .collect()
}

/// Builds an extension's emission rows.
fn extension_rows(table: &ExtensionTable, standard: &HeaderStandardTable) -> Vec<Row> {
    let mut rows = Vec::new();
    text(&mut rows, "EXTENSION".to_string(), &table.extension);
    text(&mut rows, "VENDOR".to_string(), &table.vendor);
    text(&mut rows, "STANDARD".to_string(), &table.standard);
    if table.kit_identifier >= 0 {
        section(
            &mut rows,
            "-- the kit identifier its identification chip carries, as the `nnnn` field of an\n\
             `nnnnrrssssssssss` serial. It is how a FITTED extension can be told from an assumed\n\
             one -- but on a kit with an embedded debugger the identification line reaches the\n\
             DEBUGGER rather than an MCU pad, so this is a host tool's reading and not a\n\
             program's --"
                .to_string(),
        );
        uint(&mut rows, "KIT_IDENTIFIER".to_string(), table.kit_identifier.to_string());
    }

    section(
        &mut rows,
        "-- what this board needs a host socket to bring out. Each POSITION is the connector\n\
         standard's own name for a hole, never a pad: this file cannot name a pad, because it does\n\
         not know which host it is plugged into. A host's `CONNECTOR_<socket>_<POSITION>_*`\n\
         constants carry the pad behind each one, and the two are joined on the position name --"
            .to_string(),
    );
    uint(&mut rows, "POSITION_COUNT".to_string(), table.required_positions().len().to_string());
    for position in table.required_positions() {
        let number = standard.pin(&position).map(|row| row.number).unwrap_or(-1);
        uint(
            &mut rows,
            format!("POSITION_{}_PIN", upper_snake(&position)),
            number.to_string(),
        );
    }

    if !table.buses.is_empty() {
        section(
            &mut rows,
            "-- the buses this board presents, each naming the socket positions it rides. A host\n\
             resolves them through the same socket constants; which of its controllers is behind\n\
             them is the HOST's fact and appears nowhere here --"
                .to_string(),
        );
        uint(&mut rows, "BUS_COUNT".to_string(), table.buses.len().to_string());
        for bus in &table.buses {
            let prefix = format!("BUS_{}", upper_snake(&bus.role));
            text(&mut rows, format!("{prefix}_KIND"), &bus.kind);
            for (line, position) in &bus.lines {
                text(&mut rows, format!("{prefix}_{}", upper_snake(line)), position);
            }
        }
    }

    if table.devices.is_empty() {
        return rows;
    }
    section(
        &mut rows,
        "-- the devices a host reaches. A LINE-wired device names the socket position it sits on\n\
         and its active level; a BUS-wired one names the bus and, where a document states one, its\n\
         address. An active level of `unknown` is a document that does not say, recorded as such:\n\
         no polarity constant is emitted for it, so a program that assumed one fails to compile --"
            .to_string(),
    );
    uint(&mut rows, "DEVICE_COUNT".to_string(), table.devices.len().to_string());
    for device in &table.devices {
        let prefix = format!("DEVICE_{}", upper_snake(&device.name));
        text(&mut rows, format!("{prefix}_KIND"), &device.kind);
        if !device.signal.is_empty() {
            text(&mut rows, format!("{prefix}_POSITION"), &device.signal);
            match device.active.as_str() {
                "low" => uint(&mut rows, format!("{prefix}_ACTIVE_LOW"), "1".to_string()),
                "high" => uint(&mut rows, format!("{prefix}_ACTIVE_LOW"), "0".to_string()),
                _ => {}
            }
        }
        if !device.bus.is_empty() {
            text(&mut rows, format!("{prefix}_BUS"), &device.bus);
        }
        if !device.part.is_empty() {
            text(&mut rows, format!("{prefix}_PART"), &device.part);
        }
        if device.address >= 0 {
            uint(&mut rows, format!("{prefix}_ADDRESS"), format!("0x{:X}", device.address));
        }
    }
    rows
}

/// Generates an extension's emissions: the C# class and its 1:1 Rust twin.
pub fn generate_extension(
    repo_root: &std::path::Path,
    extension: &str,
) -> Result<Vec<Generated>, String> {
    let regen = format!("cargo run -p lamella-bsp-gen -- gen-ext . {extension}");
    let (table, standard) = load_extension(repo_root, extension)?;
    let rows = extension_rows(&table, &standard);
    let sources =
        vec![
            format!("ext/{extension}/extension.toml"),
            format!("ext/standards/{}.toml", table.standard),
        ];
    let what = format!(
        "The {} extension board, resolved against the {} connector standard: what it needs a host\n\
         // socket to bring out, and what a host reaches through it. No host pad appears here: an\n\
         // extension binds to any host that offers a socket of this standard.",
        table.extension, table.standard
    );
    let class = extension_class(extension);
    Ok(vec![
        Generated {
            path: format!("ext/{extension}/csharp/{class}.g.cs"),
            contents: render_csharp(&class, &what, &rows, &sources, &regen)?,
        },
        Generated {
            path: format!("ext/{extension}/rust/{}_extension.rs", snake(extension)),
            contents: render_rust(&what, &rows, &sources, &regen)?,
        },
    ])
}


/// One generated file: its repo-relative path and contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generated {
    /// Repo-relative output path, forward slashes.
    pub path: String,
    /// The emitted file contents.
    pub contents: String,
}

/// The languages a block's layout is emitted in, in the order its family emits them: every one
/// of the family's languages, or the ones its table's `emit` key names.
///
/// The key only narrows, so two lists are refused here, where the family's languages are known.
/// One names a language the family does not emit, which would promise a layout nothing
/// generates. The other names every language the family emits, which restates the default and
/// would make a narrowed block look like any other.
fn layout_languages(block: &BlockTable, source: &str, swift: bool) -> Result<Vec<&'static str>, String> {
    let family: &[&'static str] = if swift { &["csharp", "rust", "swift"] } else { &["csharp", "rust"] };
    let Some(emit) = &block.emit else { return Ok(family.to_vec()) };
    if let Some(stranger) = emit.iter().find(|language| !family.contains(&language.as_str())) {
        return Err(format!(
            "{source}: `emit` names '{stranger}', a language csp/{} does not emit -- the key narrows \
             a family's languages and cannot add one",
            block.family
        ));
    }
    if family.iter().all(|language| emit.iter().any(|named| named == language)) {
        return Err(format!(
            "{source}: `emit` names every language csp/{} emits, which is what leaving the key out \
             means -- the key marks a narrowed block, so leave it out",
            block.family
        ));
    }
    Ok(family.iter().copied().filter(|language| block.emits(language)).collect())
}

/// A bus table's first word, "LBUS" read as a little-endian `u32`.
pub const BUS_TABLE_MAGIC: u32 = 0x5355_424C;
/// The bus table format this generator writes.
pub const BUS_TABLE_VERSION: u32 = 1;
/// A row of the board's GPIO controller, which is always bus 0.
pub const BUS_KIND_GPIO: u32 = 1;
/// A row of an I2C bus.
pub const BUS_KIND_I2C: u32 = 2;
/// A row of an SPI bus.
pub const BUS_KIND_SPI: u32 = 3;

/// The families whose `System.Device.Gpio` build carries their drivers. A row's words are what
/// one of those drivers is constructed from, so a board of any other family has no table, and an
/// image built for it answers that it has none.
pub const BUS_TABLE_FAMILIES: &[&str] = &["esp32c6", "rp2350", "stm32f7", "stm32f769", "stm32u5a5"];

/// The generated file, beside a board's other generated Rust, that holds its bus table.
pub const BUS_TABLE_FILE: &str = "bus_table.rs";

/// The bus table the host writes into an image built for `board`, as little-endian words: the
/// header (magic, version, the board's `product_model`, the row count), then each row as its kind,
/// its bus number, its word count and its words, sorted by kind and then bus. A bus is numbered by
/// its block (I2C0 is bus 0), and a row's words are the family driver's binding, in the order its
/// constructor takes them. A board with no buses gets the header and no rows.
///
/// # Errors
/// When the board's family is not in [`BUS_TABLE_FAMILIES`], when a value does not fit a word,
/// or when the board states a bus or a line the family's row shape cannot carry.
pub fn bus_table(set: &FamilySet, board: &ResolvedBoard) -> Result<Vec<u32>, String> {
    let id = &board.board.board;
    let mut rows = match set.family.as_str() {
        "rp2350" => rp2350_bus_rows(set, board)?,
        "stm32f7" | "stm32f769" | "stm32u5a5" => vec![(BUS_KIND_GPIO, 0, stm32_gpio_words(set, board)?)],
        "esp32c6" => esp32c6_bus_rows(set, board)?,
        other => {
            return Err(format!(
                "{id}: family '{other}' has no bus table, because its System.Device.Gpio build carries no drivers"
            ));
        }
    };
    rows.sort_by_key(|(kind, bus, _)| (*kind, *bus));
    for pair in rows.windows(2) {
        if (pair[0].0, pair[0].1) == (pair[1].0, pair[1].1) {
            return Err(format!(
                "{id}: two rows describe bus {} of kind {}, and a program can open only one of them",
                pair[0].1, pair[0].0
            ));
        }
    }
    let model = u32::try_from(board.board.product_model)
        .map_err(|_| format!("{id}: product_model {} does not fit a word", board.board.product_model))?;
    let count = u32::try_from(rows.len()).map_err(|_| format!("{id}: too many buses for one table"))?;
    let mut words = vec![BUS_TABLE_MAGIC, BUS_TABLE_VERSION, model, count];
    for (kind, bus, row) in rows {
        words.push(kind);
        words.push(bus);
        words.push(u32::try_from(row.len()).map_err(|_| format!("{id}: a row too long for one table"))?);
        words.extend(row);
    }
    Ok(words)
}

/// One row of a bus table before it is laid out: kind, bus number, words.
type BusRow = (u32, u32, Vec<u32>);

/// The RP2350's rows, read from the same emissions every language's constants are rendered from,
/// so a row and the board's constants cannot disagree.
fn rp2350_bus_rows(set: &FamilySet, resolved: &ResolvedBoard) -> Result<Vec<BusRow>, String> {
    let id = &resolved.board.board;
    let emissions = resolve_board_emissions(set, resolved)?;
    let mut rows = vec![(BUS_KIND_GPIO, 0, rp2350_gpio_words(resolved)?)];
    for i2c in &emissions.dw_i2cs {
        // Rp2350I2cBinding's constructor order.
        let values = [
            i2c.base,
            i2c.reset_mask,
            i2c.io_sda_ctrl,
            i2c.pads_sda,
            i2c.io_scl_ctrl,
            i2c.pads_scl,
            i2c.funcsel,
            i2c.ic_clk_hz,
        ];
        rows.push((BUS_KIND_I2C, bus_number(id, &i2c.instance)?, bus_words(id, &i2c.prefix, &values)?));
    }
    for spi in &emissions.pl022_spis {
        let signal = |name: &str| {
            spi.signals
                .iter()
                .find(|(signal, _, _)| signal == name)
                .map(|(_, io_ctrl, pads)| [*io_ctrl, *pads])
                .ok_or_else(|| format!("{id}: {} states no {name} signal, and its bus row needs one", spi.prefix))
        };
        let selects = emissions
            .chip_selects
            .iter()
            .find(|table| table.prefix == spi.prefix)
            .map(|table| table.pins.clone())
            .unwrap_or_default();
        // Rp2350SpiBinding's constructor order, its select array counted and then listed.
        let mut values = vec![spi.base, spi.reset_mask];
        values.extend(signal("miso")?);
        values.extend(signal("sck")?);
        values.extend(signal("mosi")?);
        values.extend([spi.funcsel, spi.sspclk_hz, selects.len() as i64]);
        values.extend(selects);
        rows.push((BUS_KIND_SPI, bus_number(id, &spi.instance)?, bus_words(id, &spi.prefix, &values)?));
    }
    Ok(rows)
}

/// An STM32 board's GPIO row, the words the shared STM32 GPIO driver is constructed from: one word a
/// port, port A first, through the last port the family's instances place. A word's low sixteen bits
/// mark the pads of that port the part's package bonds, from the part's whole pad set; its high
/// sixteen mark the pads the board keeps from a program -- the pins of its default carrier's binding,
/// the link a program is deployed over, and every line that it or its module marks `reserved`, with the
/// second pad that the board wires to such a line. On a board with a line that it or its module marks
/// `input_only`, a second half follows, again one word a port: its low sixteen bits mark the pads a program
/// may open only as inputs. A board without one has no second half.
///
/// # Errors
/// When the family places no port A, when the part does not state its whole pad set, when a pad is
/// on a port the family does not place, when the board keeps a pad, or holds one to input, that the
/// package does not bond, or when it holds to input a pad it keeps.
fn stm32_gpio_words(set: &FamilySet, resolved: &ResolvedBoard) -> Result<Vec<u32>, String> {
    let id = &resolved.board.board;
    let placed = |port: char| {
        set.instances.rows.iter().any(|row| row.port_char() == Some(port))
            || [format!("port{port}"), format!("gpio{port}")].iter().any(|name| set.instances.row(name).is_some())
    };
    let ports = ('a'..='z').take_while(|&port| placed(port)).count();
    if ports == 0 {
        return Err(format!("{id}: family {} places no GPIO port A, and the GPIO row starts there", set.family));
    }
    let part = set
        .parts
        .rows
        .iter()
        .find(|row| row.part == resolved.part)
        .ok_or_else(|| format!("{id}: part '{}' is not in parts.toml", resolved.part))?;
    if !part.pins_complete {
        return Err(format!(
            "{id}: part '{}' does not state its whole pad set, and the GPIO row marks every pad the package bonds",
            resolved.part
        ));
    }
    let place = |pin: &str| -> Result<(usize, u32), String> {
        let (port, index) = split_pin(pin).ok_or_else(|| format!("{id}: '{pin}' is not a GPIO pin"))?;
        let at = (port as usize).wrapping_sub('a' as usize);
        if !port.is_ascii_lowercase() || at >= ports || index > 15 {
            return Err(format!("{id}: {pin} is not on a port family {} places", set.family));
        }
        Ok((at, index))
    };
    let mut words = vec![0u32; ports];
    for pin in expand_part_pins(id, &part.pins)? {
        let (port, index) = place(&pin)?;
        words[port] |= 1 << index;
    }
    let lines = || resolved.board.devices.iter().chain(resolved.module_pins.iter());
    let carrier = resolved.bindings.iter().filter(|binding| binding.role == resolved.board.carrier.role);
    let kept = carrier
        .flat_map(|binding| binding.pins.iter().map(|(_, pin)| pin.pin.as_str()))
        .chain(lines().filter(|line| line.reserved).flat_map(|line| {
            [line.pin.as_str(), line.twin.as_str()].into_iter().filter(|pin| !pin.is_empty())
        }));
    for pin in kept {
        let (port, index) = place(pin)?;
        if words[port] & (1 << index) == 0 {
            return Err(format!("{id}: the board keeps {pin}, which part '{}' does not bond", resolved.part));
        }
        words[port] |= 1 << (16 + index);
    }
    let mut input_only = vec![0u32; ports];
    for device in lines().filter(|line| line.input_only) {
        let (port, index) = place(&device.pin)?;
        if words[port] & (1 << index) == 0 {
            return Err(format!("{id}: the board holds {} to input, which part '{}' does not bond", device.pin, resolved.part));
        }
        if words[port] & (1 << (16 + index)) != 0 {
            return Err(format!("{id}: the board holds {} to input and keeps it, and no program opens a pad the board keeps", device.pin));
        }
        input_only[port] |= 1 << index;
    }
    if input_only.iter().any(|&word| word != 0) {
        words.extend(input_only);
    }
    Ok(words)
}

/// The ESP32-C6's rows: its GPIO controller's, and one for each I2C and each SPI bus, read from the same
/// emissions the board's constants are rendered from. An SPI row ends with the bus's chip selects, counted
/// and then listed.
fn esp32c6_bus_rows(set: &FamilySet, resolved: &ResolvedBoard) -> Result<Vec<BusRow>, String> {
    let id = &resolved.board.board;
    let emissions = resolve_board_emissions(set, resolved)?;
    let mut rows = vec![(BUS_KIND_GPIO, 0, esp32c6_gpio_words(set, resolved)?)];
    for bus in &emissions.esp_buses {
        let mut values: Vec<i64> = bus.values.iter().map(|&(_, value, _)| value).collect();
        let mut kind = BUS_KIND_I2C;
        if bus.kind == "spi" {
            kind = BUS_KIND_SPI;
            let table = emissions.chip_selects.iter().find(|table| table.prefix == bus.prefix);
            let selects = table.map(|table| table.pins.as_slice()).unwrap_or_default();
            values.push(selects.len() as i64);
            values.extend(selects);
        }
        rows.push((kind, bus_number(id, &bus.instance)?, bus_words(id, &bus.prefix, &values)?));
    }
    Ok(rows)
}

/// An ESP32-C6 board's GPIO row, the two words the chip's GPIO driver is constructed from, GPIO0 in
/// bit 0 of each: the pads the part's package bonds, from the part's whole pad set, and the pads the
/// board keeps from a program. It keeps the pads the part reserves (the chip boots from a flash outside
/// it), the pins of its default carrier's binding and every line that it or its module marks `reserved`, the USB
/// pads that carry the link among them, with the second pad that the board wires to such a line.
///
/// # Errors
/// When the part does not state its whole pad set, when a pad is no GPIO line of the chip, or when the
/// board keeps a pad that the package does not bond.
fn esp32c6_gpio_words(set: &FamilySet, resolved: &ResolvedBoard) -> Result<Vec<u32>, String> {
    let id = &resolved.board.board;
    let part = set
        .parts
        .rows
        .iter()
        .find(|row| row.part == resolved.part)
        .ok_or_else(|| format!("{id}: part '{}' is not in parts.toml", resolved.part))?;
    if !part.pins_complete {
        return Err(format!(
            "{id}: part '{}' does not state its whole pad set, and the GPIO row marks every pad the package bonds",
            resolved.part
        ));
    }
    let line = |pin: &str| esp32c6_line(id, pin).map(|index| 1u32 << index);
    let mut bonded = 0u32;
    for pin in expand_part_pins(id, &part.pins)? {
        bonded |= line(&pin)?;
    }
    let carrier = resolved.bindings.iter().filter(|binding| binding.role == resolved.board.carrier.role);
    let lines = resolved.board.devices.iter().chain(resolved.module_pins.iter());
    let pins = part
        .reserved
        .iter()
        .map(|(pin, _)| pin.as_str())
        .chain(carrier.flat_map(|binding| binding.pins.iter().map(|(_, pin)| pin.pin.as_str())))
        .chain(lines.filter(|line| line.reserved).flat_map(|line| {
            let twin = Some(line.twin.as_str()).filter(|twin| !twin.is_empty());
            std::iter::once(line.pin.as_str()).chain(twin)
        }));
    let mut kept = 0u32;
    for pin in pins {
        let pad = line(pin)?;
        if bonded & pad == 0 {
            return Err(format!("{id}: the board keeps {pin}, which part '{}' does not bond", resolved.part));
        }
        kept |= pad;
    }
    Ok(vec![bonded, kept])
}

/// What `TargetBoard` asks of the board's PWM lines: whether the board keeps a line for itself, and a
/// channel on a line. Only the RP2350's pin records carry a PWM line, so on any other board nothing
/// reaches the second, and the first answers no.
fn pwm_line_members(set: &FamilySet, resolved: &ResolvedBoard, facts: &TargetBoardFacts) -> Result<String, String> {
    let (reserved, create) = if set.family == "rp2350" && !facts.pins.is_empty() {
        let (bank0, bank1) = rp2350_reserved_masks(resolved)?;
        let clock = u32::try_from(facts.clock_hz).map_err(|_| format!("{}: a clock that does not fit a word", resolved.board.board))?;
        if clock == 0 {
            return Err(format!(
                "{}: the board states its pins and no clock under its default plan, and a PWM line's rate is a division of that clock",
                resolved.board.board
            ));
        }
        let twin = rp2350_paired_pads(resolved)?.iter().rev().fold(String::from("-1"), |rest, (paired, partner)| {
            format!("pin == {paired} ? {partner} : pin == {partner} ? {paired} : {rest}")
        });
        (
            if bank0 == 0 && bank1 == 0 {
                String::from("return false;")
            } else {
                format!("return ((pin < 32 ? 0x{bank0:X}u : 0x{bank1:X}u) & (1u << (pin & 31))) != 0u;")
            },
            format!("return global::Rp2350PwmSlice.OpenLine(pin, {twin}, {clock}u, frequency, dutyCyclePercentage);"),
        )
    } else {
        (
            String::from("return false;"),
            String::from("throw new global::System.NotSupportedException(\"this board's facts name no PWM line\");"),
        )
    };
    Ok(format!(
        "        /// <summary>Whether the board keeps the GPIO line <paramref name=\"pin\"/> for a part of its own.</summary>\n        \
         internal static bool IsPinReserved(int pin)\n        {{\n            {reserved}\n        }}\n\n\
         #if LAMELLA_SURFACE_FLOAT\n        \
         /// <summary>A PWM channel on the GPIO line <paramref name=\"pin\"/>, not yet started.</summary>\n        \
         internal static global::System.Device.Pwm.PwmChannel CreatePwmOn(int pin, int frequency, double dutyCyclePercentage)\n        {{\n            {create}\n        }}\n\
         #endif\n"
    ))
}

/// The GPIO lines the board reserves, each with the second pad that the board wires to it, as the masks of bank 0 and
/// bank 1.
fn rp2350_reserved_masks(resolved: &ResolvedBoard) -> Result<(u32, u32), String> {
    let id = &resolved.board.board;
    let mut reserved = 0u32;
    let mut reserved_bank1 = 0u32;
    for line in resolved.board.devices.iter().chain(resolved.module_pins.iter()) {
        if !line.reserved {
            continue;
        }
        for pin in [&line.pin, &line.twin].into_iter().filter(|pin| !pin.is_empty()) {
            let index = split_pin(pin)
                .map(|(_, index)| index)
                .ok_or_else(|| format!("{id}: '{pin}' is not a GPIO, and the GPIO row numbers its pins"))?;
            match index {
                0..=31 => reserved |= 1 << index,
                32..=47 => reserved_bank1 |= 1 << (index - 32),
                _ => {
                    return Err(format!("{id}: device '{}' reserves {pin}, and the RP2350 has GP0 to GP47", line.name));
                }
            }
        }
    }
    Ok((reserved, reserved_bank1))
}

/// The GPIO row: the mask of the bank-0 lines the board reserves, the number of paired pins, each pin
/// and the partner pad the board wires to it, and, only where the board reserves one, the mask of the
/// bank-1 lines it reserves.
fn rp2350_gpio_words(resolved: &ResolvedBoard) -> Result<Vec<u32>, String> {
    let id = &resolved.board.board;
    let (reserved, reserved_bank1) = rp2350_reserved_masks(resolved)?;
    let pairs = rp2350_paired_pads(resolved)?;
    let mut words = vec![reserved, u32::try_from(pairs.len()).map_err(|_| format!("{id}: too many paired pins"))?];
    words.extend(pairs.iter().flat_map(|(paired, partner)| [*paired, *partner]));
    if reserved_bank1 != 0 {
        words.push(reserved_bank1);
    }
    Ok(words)
}

/// The two pads of each net the board wires twice, as (the row's twin, the row's own pin).
fn rp2350_paired_pads(resolved: &ResolvedBoard) -> Result<Vec<(u32, u32)>, String> {
    let id = &resolved.board.board;
    let gpio = |pin: &str| {
        split_pin(pin)
            .map(|(_, index)| index)
            .ok_or_else(|| format!("{id}: '{pin}' is not a GPIO, and the GPIO row numbers its pins"))
    };
    let mut pairs = Vec::new();
    for line in resolved.board.devices.iter().chain(resolved.module_pins.iter()) {
        if !line.twin.is_empty() {
            pairs.push((gpio(&line.twin)?, gpio(&line.pin)?));
        }
    }
    Ok(pairs)
}

/// A bus's number: the block number its instance ends in (`i2c0` is bus 0).
fn bus_number(board: &str, instance: &str) -> Result<u32, String> {
    let digits = &instance[instance.trim_end_matches(|c: char| c.is_ascii_digit()).len()..];
    digits.parse::<u32>().map_err(|_| {
        format!("{board}: instance '{instance}' ends in no block number, and a bus is numbered by its block")
    })
}

/// A row's values as words, refusing one a word cannot hold rather than truncating it.
fn bus_words(board: &str, prefix: &str, values: &[i64]) -> Result<Vec<u32>, String> {
    values
        .iter()
        .map(|value| {
            u32::try_from(*value).map_err(|_| format!("{board}: {prefix}'s bus row holds {value}, which does not fit a word"))
        })
        .collect()
}

/// A board's `bus_table.rs`: [`bus_table`]'s words as one constant, a row to a line.
fn emit_bus_table_rust(board: &str, words: &[u32], sources: &[String], regen: &str) -> String {
    let mut out = String::new();
    let what = format!(
        "The bus table the host writes into an image built for {board}: the header, then one row per\n// bus, each its kind (1 GPIO, 2 I2C, 3 SPI), bus number, word count and words."
    );
    emit_rust_header(&mut out, &what, sources, regen);
    let word = |value: &u32| if *value >= 0x100 { format!("0x{value:X}") } else { value.to_string() };
    let line = |row: &[u32], what: String| {
        format!("    {}, // {what}\n", row.iter().map(word).collect::<Vec<_>>().join(", "))
    };
    out.push_str("\n/// The table as little-endian words.\npub const BUS_TABLE: &[u32] = &[\n");
    let (header, mut rest) = words.split_at(4.min(words.len()));
    out.push_str(&line(header, "LBUS, version, product model, rows".to_string()));
    while rest.len() >= 3 {
        let length = rest[2] as usize + 3;
        let (row, tail) = rest.split_at(length.min(rest.len()));
        let kind = match row[0] {
            BUS_KIND_GPIO => "GPIO",
            BUS_KIND_I2C => "I2C",
            BUS_KIND_SPI => "SPI",
            _ => "kind",
        };
        out.push_str(&line(row, format!("{kind} bus {}", row[1])));
        rest = tail;
    }
    out.push_str("];\n");
    out
}

/// Generates every artifact of a family: the C# layout classes, the instances class (C# and its 1:1
/// Rust twin), the pad-to-EXTINT lookup when the pin table states the die's EIC map, and per board
/// under `bsp/boards/*/board.toml` whose family (or module's family) matches, a bindings class (C#)
/// plus its 1:1 Rust twin, the generated half of the board's `Lamella.Hardware.TargetBoard`
/// ([`emit_target_board_facts_csharp`]) and, for a family in [`BUS_TABLE_FAMILIES`], the board's
/// [`bus_table`] -- one strata load, every projection, so gate A freshness and the gate B anchors
/// cover all of them together.
pub fn generate_family(repo_root: &std::path::Path, family: &str) -> Result<Vec<Generated>, String> {
    let regen = format!("cargo run -p lamella-bsp-gen -- gen-family . {family}");
    let set = load_family(repo_root, family)?;
    let mut out = Vec::new();

    let swift = SWIFT_FAMILIES.contains(&family);
    for block in &set.blocks {
        let mode = if block.mode.is_empty() { String::new() } else { format!("-{}", block.mode) };
        let source = format!("csp/{family}/blocks/{}{mode}.toml", block.block);
        let languages = layout_languages(block, &source, swift)?;
        if languages.contains(&"csharp") {
            out.push(Generated {
                path: format!("csp/{family}/csharp/{}.g.cs", layout_class(block)),
                contents: emit_layout_csharp(block, &source, &regen)?,
            });
        }
        if languages.contains(&"rust") {
            out.push(Generated {
                path: format!("csp/{family}/rust/{}.rs", layout_module(block)),
                contents: emit_layout_rust(block, &source, &regen)?,
            });
        }
        if languages.contains(&"swift") {
            out.push(Generated {
                path: format!("csp/{family}/swift/{}.swift", layout_class(block)),
                contents: emit_layout_swift(block, &source, &regen)?,
            });
        }
    }
    out.push(Generated {
        path: format!("csp/{family}/csharp/{}.g.cs", instances_class(family)),
        contents: emit_instances_csharp(&set.instances, &format!("csp/{family}/instances.toml"), &regen)?,
    });
    out.push(Generated {
        path: format!("csp/{family}/rust/{}_instances.rs", snake(family)),
        contents: emit_instances_rust(&set.instances, &format!("csp/{family}/instances.toml"), &regen)?,
    });
    if swift {
        out.push(Generated {
            path: format!("csp/{family}/swift/{}.swift", instances_class(family)),
            contents: emit_instances_swift(&set.instances, &format!("csp/{family}/instances.toml"), &regen)?,
        });
    }

    if let Some(map) = extint_map(&set)? {
        out.push(Generated {
            path: format!("csp/{family}/csharp/{}.g.cs", pins_class(family)),
            contents: emit_pins_csharp(&map, &regen)?,
        });
        out.push(Generated {
            path: format!("csp/{family}/rust/{}_pins.rs", snake(family)),
            contents: emit_pins_rust(&map, &regen)?,
        });
        if swift {
            out.push(Generated {
                path: format!("csp/{family}/swift/{}.swift", pins_class(family)),
                contents: emit_pins_swift(&map, &regen)?,
            });
        }
    }

    for path in board_dirs(repo_root)?.into_iter().map(|dir| dir.join("board.toml")) {
        let Strata::Board(board) = parse(&read(&path)?)? else {
            return Err(format!("{}: expected kind = \"board\"", path.display()));
        };
        let board_family = if board.module.is_empty() {
            board.family.clone()
        } else {
            set.module(&board.module).map(|m| m.family.clone()).unwrap_or_default()
        };
        if board_family != family {
            continue;
        }
        let id = board.board.clone();
        let dir = path
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| format!("{}: has no board directory", path.display()))?;
        if dir != id && !dir.ends_with(&format!("-{id}")) {
            return Err(format!(
                "{BOARDS_DIR}/{dir}/board.toml states board = \"{id}\" -- a board directory is its id, or its id behind a vendor prefix"
            ));
        }
        let resolved = resolve_board(&set, board)?;
        let mut sources = vec![format!("{BOARDS_DIR}/{dir}/board.toml"), format!("csp/{family}/ strata")];
        if !resolved.board.module.is_empty() {
            sources.insert(1, format!("csp/{}/module.toml", resolved.board.module));
        }
        out.push(Generated {
            path: format!("{BOARDS_DIR}/{dir}/csharp/{}.g.cs", bindings_class(&id)),
            contents: emit_board_csharp(&set, &resolved, &sources, &regen)?,
        });
        let class = board_class(&id);
        let declared = repo_root.join(format!("{BOARDS_DIR}/{dir}/csharp/{class}.cs")).is_file();
        let mut facts_sources = vec![format!("{BOARDS_DIR}/{dir}/board.toml")];
        if declared {
            facts_sources.push(format!("{BOARDS_DIR}/{dir}/csharp/{class}.cs"));
        }
        out.push(Generated {
            path: format!("{BOARDS_DIR}/{dir}/csharp/{TARGET_BOARD_FACTS_FILE}"),
            contents: emit_target_board_facts_csharp(
                &set,
                &resolved,
                declared.then_some(class.as_str()),
                &facts_sources,
                &regen,
            )?,
        });
        out.push(Generated {
            path: format!("{BOARDS_DIR}/{dir}/rust/{}_bindings.rs", snake(&id)),
            contents: emit_board_rust(&set, &resolved, &sources, &regen)?,
        });
        if BUS_TABLE_FAMILIES.contains(&family) {
            out.push(Generated {
                path: format!("{BOARDS_DIR}/{dir}/rust/{BUS_TABLE_FILE}"),
                contents: emit_bus_table_rust(&id, &bus_table(&set, &resolved)?, &sources, &regen),
            });
        }
        out.push(Generated {
            path: format!("{BOARDS_DIR}/{dir}/python/board.py"),
            contents: emit_board_python(&set, &resolved, &sources, &regen)?,
        });
        if swift {
            out.push(Generated {
                path: format!("{BOARDS_DIR}/{dir}/swift/{}.swift", bindings_class(&id)),
                contents: emit_board_swift(&set, &resolved, &sources, &regen)?,
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: &str = r#"
[table]
kind = "block"
family = "fam"
block = "blk"
mode = "m"
[registers.CTRL]
offset = 0x0
width = 32
fields = { EN = [1, 1], SEL = [4, 2] }
[constants]
MAGIC = 7
[[sequences.go]]
op = "write"
reg = "CTRL"
value = 0x2
"#;

    /// A board's hand-written class is its bindings name less its maker; and `TargetBoard`'s generated
    /// half answers the board's id through a property, never a constant, and arms through that class's
    /// static, or reads the bindings' identity where the package declares no class.
    #[test]
    fn target_board_facts_name_the_board_and_arm_its_class() {
        assert_eq!(board_class("raspberrypi-pico-2-w"), "Pico2W");
        assert_eq!(board_class("pimoroni-pico-plus-2"), "PicoPlus2");
        assert_eq!(board_class("bbc-micro-bit-v2"), "MicroBitV2");
        assert_eq!(board_class("automationdirect-p1am-100"), "P1am100");

        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let set = load_family(&repo, "rp2350").expect("the rp2350 family loads");
        let board = |id: &str| {
            let Strata::Board(board) = parse(&read(&crate::boards::board_dir(&repo, id).join("board.toml")).expect("reads"))
                .expect("parses")
            else {
                panic!("{id} is a board")
            };
            resolve_board(&set, board).expect("resolves")
        };
        let armed = emit_target_board_facts_csharp(&set, &board("raspberrypi-pico-2-w"), Some("Pico2W"), &[], "regen")
            .expect("the Pico 2 W's facts emit");
        assert!(armed.contains("internal static string Name\n        {\n            get { return \"raspberrypi-pico-2-w\"; }\n        }"), "{armed}");
        assert!(!armed.contains("const"), "a constant would be compiled into Lamella.Hardware: {armed}");
        assert!(armed.contains("return global::Lamella.Boards.RaspberryPi.Pico2W.BoardModel;"), "{armed}");
        let bare = emit_target_board_facts_csharp(&set, &board("raspberrypi-pico-2"), None, &[], "regen")
            .expect("the Pico 2's facts emit");
        assert!(bare.contains("return RaspberrypiPico2Bindings.BOARD_MODEL;"), "{bare}");
    }


    /// A part that states its whole pin set has every binding read into a board's facts, so a binding the
    /// reading would pass over is refused: a UART signal it does not name, a UART naming none, and a kind it
    /// does not read. An RP2350 board with pins and no clock under its default plan is refused too, since
    /// a PWM line's rate is a division of that clock.
    #[test]
    fn target_board_facts_refuse_what_they_would_pass_over() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let set = load_family(&repo, "rp2350").expect("the family loads");
        let resolved = || {
            let Strata::Board(board) = parse(&read(&crate::boards::board_dir(&repo, "raspberrypi-pico-2").join("board.toml")).expect("reads"))
                .expect("parses")
            else {
                panic!("a board table");
            };
            resolve_board(&set, board).expect("the board resolves")
        };
        let refusal = |change: &dyn Fn(&mut Binding)| {
            let mut board = resolved();
            change(board.bindings.iter_mut().find(|binding| binding.kind == "uart").expect("the board binds a UART"));
            target_board_facts(&set, &board).expect_err("the facts refuse it")
        };
        let typo = refusal(&|binding| binding.pins[0].0 = String::from("txd"));
        assert!(typo.contains("names a signal 'txd'"), "{typo}");
        let empty = refusal(&|binding| binding.pins.clear());
        assert!(empty.contains("states neither tx nor rx"), "{empty}");
        let kind = refusal(&|binding| binding.kind = String::from("can"));
        assert!(kind.contains("is of kind 'can'"), "{kind}");

        let board = resolved();
        let mut facts = target_board_facts(&set, &board).expect("the board's own facts");
        facts.clock_hz = 0;
        let clock = pwm_line_members(&set, &board, &facts).expect_err("no clock is refused");
        assert!(clock.contains("no clock under its default plan"), "{clock}");
    }

    /// What `Lamella.Hardware.TargetBoard` reads of three boards. The Pico 2's facts are RHU's
    /// `raspberrypi-pico-2` row's (maker, product, chip, clock, 30 pins labelled GP0 to GP29, I2C bus 0 on GP4 and
    /// GP5, SPI bus 0 on GP18, GP19 and GP16 with GP17's select, 184 Hz to 6 MHz) but for PWM, which a pin
    /// carries, as Lamella's slice and A or B, only on a slice the board binds. The micro:bit v1 numbers
    /// the nRF51822's 31 GPIOs and prints no label for them, and numbers each bus by its block: I2C 0 on
    /// TWI0 and SPI 1 on SPI1. A board whose part states no whole pin set
    /// gets no pin or bus table, and a chip is named as its maker writes it.
    #[test]
    fn target_board_facts_state_each_board_from_its_table() {
        assert_eq!(chip_name("rp2350a"), "RP2350A");
        assert_eq!(chip_name("nrf51822"), "nRF51822");
        assert_eq!(chip_name("esp32c6"), "ESP32-C6");
        assert_eq!(chip_name("stm32u5a5zjt6q"), "STM32U5A5ZJT6Q");

        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let facts = |family: &str, id: &str| {
            let set = load_family(&repo, family).expect("the family loads");
            let Strata::Board(board) = parse(&read(&crate::boards::board_dir(&repo, id).join("board.toml")).expect("reads"))
                .expect("parses")
            else {
                panic!("{id} is a board")
            };
            target_board_facts(&set, &resolve_board(&set, board).expect("resolves")).expect("the facts derive")
        };

        let pico = facts("rp2350", "raspberrypi-pico-2");
        assert_eq!(
            (pico.maker.as_str(), pico.product.as_str(), pico.chip.as_str(), pico.clock_hz),
            ("Raspberry Pi", "Pico 2", "RP2350A", 150_000_000)
        );
        assert_eq!(pico.pins.len(), 30);
        assert!(pico.pins.iter().enumerate().all(|(n, pin)| pin.labels == [format!("GP{n}")]));
        assert_eq!(pico.i2c, [I2cBusFacts { number: 0, sda: Some(4), scl: Some(5) }]);
        assert_eq!(
            pico.spi,
            [SpiBusFacts { number: 0, sck: Some(18), mosi: Some(19), miso: Some(16), selects: vec![17], min_hz: 184, max_hz: 6_000_000 }]
        );
        assert_eq!(
            pico.pins[0].functions,
            pin_function::GPIO | pin_function::I2C_SDA | pin_function::SPI_MISO | pin_function::UART_TX | pin_function::PWM
        );
        assert_eq!((pico.pins[0].i2c_bus, pico.pins[0].spi_bus, pico.pins[0].pwm_chip), (Some(0), Some(0), Some(0)));
        assert!(
            pico.pins.iter().enumerate().all(|(n, pin)| {
                pin.functions & pin_function::PWM != 0 && pin.pwm_chip == Some(0) && pin.pwm_channel == Some(n as i64)
            }),
            "every pin is chip 0, with its own line as the channel"
        );
        assert_eq!((pico.pins[26].adc_channel, pico.pins[29].adc_channel), (Some(0), Some(3)));

        let microbit = facts("nrf51", "bbc-micro-bit-v1");
        assert_eq!(
            (microbit.maker.as_str(), microbit.product.as_str(), microbit.chip.as_str(), microbit.clock_hz, microbit.pins.len()),
            ("BBC", "micro:bit v1", "nRF51822", 16_000_000, 31)
        );
        assert!(microbit.pins.iter().all(|pin| pin.labels.is_empty() && pin.functions & pin_function::GPIO != 0));
        assert_eq!(microbit.i2c, [I2cBusFacts { number: 0, sda: Some(30), scl: Some(0) }]);
        assert_eq!(
            microbit.spi,
            [SpiBusFacts { number: 1, sck: Some(23), mosi: Some(21), miso: Some(22), selects: vec![], min_hz: 125_000, max_hz: 4_000_000 }]
        );
        assert_eq!(microbit.pins[24].functions, pin_function::GPIO | pin_function::UART_TX);

        let xpro = facts("samd21", "microchip-sam-d21-xplained-pro");
        assert!(xpro.pins.is_empty() && xpro.i2c.is_empty() && xpro.spi.is_empty(), "{xpro:?}");
        assert_eq!((xpro.chip.as_str(), xpro.clock_hz), ("ATSAMD21J18A", 8_000_000));
    }

    /// The facts' tables are string literals of one char a value: printable ASCII as itself and every
    /// other char escaped, a value at or above the surrogates refused, and a rate split into two chars
    /// of 15 bits, high first.
    #[test]
    fn target_board_fact_tables_are_one_char_a_value() {
        assert_eq!(csharp_char_table(&[0, 65, 0x22, 0x5C, 0x7F]), Ok(String::from("\"\\u0000A\\u0022\\u005C\\u007F\"")));
        assert!(csharp_char_table(&[0xD800]).is_err());
        assert_eq!(stored_wide(6_000_000), Ok([183, 3456]));
        assert_eq!(stored(None), Ok(0));
        assert_eq!(stored(Some(29)), Ok(30));
    }

    /// A chip select is numbered as its family's GPIO driver numbers the pin, and the family decides:
    /// the RP2350's `GP7` and an ST part's `PG7` split to the same port and index, and are pins 7 and
    /// 103. A family whose numbering the generator does not state is refused.
    #[test]
    fn a_chip_select_is_numbered_by_its_family() {
        assert_eq!(logical_pin("rp2350", "b", "GP17"), Ok(17));
        assert_eq!(logical_pin("rp2350", "b", "GP7"), Ok(7));
        assert_eq!(logical_pin("esp32c6", "b", "GPIO17"), Ok(17));
        assert_eq!(logical_pin("stm32f42x", "b", "PG7"), Ok(6 * 16 + 7));
        assert_eq!(logical_pin("stm32f42x", "b", "PC1"), Ok(2 * 16 + 1));
        assert_eq!(logical_pin("samd21", "b", "PA05"), Ok(5));
        assert_eq!(logical_pin("samd21", "b", "PB05"), Ok(32 + 5));
        assert_eq!(logical_pin("nrf52833", "b", "P1.02"), Ok(32 + 2));
        assert_eq!(logical_pin("nrf51", "b", "P0.16"), Ok(16));
        assert!(logical_pin("rp2350", "b", "PA05").is_err(), "an RP2350 pin is spelled GP<n>");
        assert!(logical_pin("ch32v003", "b", "PC1").is_err(), "a family with no stated numbering is refused");
    }

    #[test]
    fn parses_a_block_and_emits_offsets_widths_masks() {
        let Strata::Block(block) = parse(BLOCK).expect("parses") else { panic!("kind") };
        assert_eq!(block.family, "fam");
        assert_eq!(block.mode, "m");
        assert_eq!(block.register("CTRL").unwrap().width, 32);
        let emitted = emit_layout_csharp(&block, "src.toml", "regen").expect("emits");
        assert!(emitted.contains("class FamBlkMLayout"));
        assert!(emitted.contains("public const uint CTRL_OFF = 0x0;"));
        assert!(emitted.contains("public const int CTRL_WIDTH = 32;"));
        assert!(emitted.contains("public const uint CTRL_SEL = 0x30;"));
        assert!(emitted.contains("public const uint CTRL_SEL_LSB = 4;"));
        assert!(emitted.contains("public const uint MAGIC = 7;"));
    }

    #[test]
    fn a_block_register_without_width_refuses() {
        let bad = BLOCK.replace("width = 32\n", "");
        assert!(parse(&bad).unwrap_err().contains("no width"));
    }

    /// A flash block carrying only registers, so each of the two required facts can be added and
    /// removed one at a time. `block = "flash"` is what arms both rules.
    const FLASH_BLOCK: &str = r#"
[table]
kind = "block"
family = "fam"
block = "flash"
erased_value = 0xffffffff
write_unit = 4
"#;

    #[test]
    fn a_flash_block_carries_both_required_facts_as_constants() {
        let Strata::Block(block) = parse(FLASH_BLOCK).expect("parses") else { panic!("kind") };
        assert_eq!(block.erased_value.expect("erased_value").value, 0xffff_ffff);
        assert_eq!(block.write_unit.expect("write_unit").value, 4);
        let emitted = emit_layout_rust(&block, "src.toml", "regen").expect("emits");
        assert!(emitted.contains("pub const ERASED_VALUE: u32 = 0xFFFFFFFF;"), "{emitted}");
        assert!(emitted.contains("pub const WRITE_UNIT: u32 = 4;"), "{emitted}");
    }

    #[test]
    fn a_flash_block_without_a_write_unit_refuses() {
        let bad = FLASH_BLOCK.replace("write_unit = 4\n", "");
        assert!(parse(&bad).unwrap_err().contains("must declare `write_unit`"));
    }

    #[test]
    fn a_flash_block_without_an_erased_value_refuses() {
        let bad = FLASH_BLOCK.replace("erased_value = 0xffffffff\n", "");
        assert!(parse(&bad).unwrap_err().contains("must declare `erased_value`"));
    }

    /// Both facts are refused on a block with no array, so a required field cannot spread into a
    /// ritual every block performs.
    #[test]
    fn a_non_flash_block_may_declare_neither_fact() {
        for key in ["erased_value = 0x0", "write_unit = 4"] {
            let bad = BLOCK.replace("mode = \"m\"", &format!("mode = \"m\"\n{key}"));
            let error = parse(&bad).unwrap_err();
            assert!(error.contains("and this is not one"), "{key}: {error}");
        }
    }

    /// The placement rule this number exists for ALIGNS a record to a unit boundary, and a unit
    /// that is not a power of two has no boundary. Zero would divide by nothing at all.
    #[test]
    fn a_write_unit_that_is_not_a_power_of_two_refuses() {
        for value in ["0", "3", "48", "-4"] {
            let bad = FLASH_BLOCK.replace("write_unit = 4", &format!("write_unit = {value}"));
            let error = parse(&bad).unwrap_err();
            assert!(error.contains("positive power of two"), "{value}: {error}");
        }
    }

    #[test]
    fn every_write_unit_a_real_controller_wants_is_accepted() {
        for value in [2, 4, 8, 16, 32, 64, 256, 512] {
            let text = FLASH_BLOCK.replace("write_unit = 4", &format!("write_unit = {value}"));
            let Strata::Block(block) = parse(&text).expect("parses") else { panic!("kind") };
            assert_eq!(block.write_unit.expect("write_unit").value, value);
        }
    }

    /// `BLOCK` with an `emit` key in its header, spelled as the TOML value `list`.
    fn block_emitting(list: &str) -> Result<Strata, String> {
        parse(&BLOCK.replace("mode = \"m\"", &format!("mode = \"m\"\nemit = {list}")))
    }

    #[test]
    fn a_block_may_narrow_its_emitted_languages() {
        let Strata::Block(plain) = parse(BLOCK).expect("parses") else { panic!("kind") };
        assert_eq!(plain.emit, None);
        assert!(plain.emits("csharp") && plain.emits("rust") && plain.emits("swift"));

        let Strata::Block(block) = block_emitting("[\"rust\"]").expect("parses") else { panic!("kind") };
        assert_eq!(block.emit, Some(vec![String::from("rust")]));
        assert!(block.emits("rust") && !block.emits("csharp") && !block.emits("swift"));
    }

    /// Each list that could not narrow a block to a language it can be emitted in is refused, with
    /// a message naming what is wrong with it.
    #[test]
    fn an_emit_list_naming_no_emittable_language_is_refused() {
        for (list, expect) in [
            ("[]", "`emit` is empty"),
            ("[\"python\"]", "`emit` names 'python'"),
            ("[\"Rust\"]", "`emit` names 'Rust'"),
            ("[\"rust\", \"rust\"]", "`emit` names 'rust' twice"),
            ("\"rust\"", "'emit' must be an array of strings"),
        ] {
            let error = block_emitting(list).unwrap_err();
            assert!(error.contains(expect), "{list}: expected '{expect}' in: {error}");
        }
    }

    /// The key narrows its family's languages and cannot add one, and a list naming all of them is
    /// refused as the default it restates.
    #[test]
    fn an_emit_list_is_checked_against_its_family_languages() {
        let with = |list: &str| {
            let Strata::Block(block) = block_emitting(list).expect("parses") else { panic!("kind") };
            block
        };
        let Strata::Block(plain) = parse(BLOCK).expect("parses") else { panic!("kind") };
        assert_eq!(layout_languages(&plain, "src.toml", true).unwrap(), ["csharp", "rust", "swift"]);
        assert_eq!(layout_languages(&plain, "src.toml", false).unwrap(), ["csharp", "rust"]);
        assert_eq!(layout_languages(&with("[\"rust\"]"), "src.toml", true).unwrap(), ["rust"]);
        assert_eq!(layout_languages(&with("[\"swift\", \"rust\"]"), "src.toml", true).unwrap(), ["rust", "swift"]);

        let error = layout_languages(&with("[\"rust\", \"swift\"]"), "src.toml", false).unwrap_err();
        assert!(error.contains("src.toml: `emit` names 'swift', a language csp/fam does not emit"), "{error}");
        for (list, swift) in [("[\"csharp\", \"rust\", \"swift\"]", true), ("[\"rust\", \"csharp\"]", false)] {
            let error = layout_languages(&with(list), "src.toml", swift).unwrap_err();
            assert!(error.contains("names every language csp/fam emits"), "{list}: {error}");
        }
    }

    /// A Rust layout describes its own file and nothing else: it names no other language's output,
    /// whether or not its block is also emitted in C#, so the two emissions are the same text -- and
    /// the constants of a block narrowed out of C# are the ones it would have emitted anyway.
    #[test]
    fn a_rust_layout_describes_only_its_own_file() {
        let Strata::Block(plain) = parse(BLOCK).expect("parses") else { panic!("kind") };
        let Strata::Block(narrowed) = block_emitting("[\"rust\"]").expect("parses") else { panic!("kind") };
        let whole = emit_layout_rust(&plain, "src.toml", "regen").expect("emits");
        let alone = emit_layout_rust(&narrowed, "src.toml", "regen").expect("emits");
        for text in [&whole, &alone] {
            for other in ["C#", ".g.cs", "FamBlkMLayout", "Swift", "Python", "emit"] {
                assert!(!text.contains(other), "a Rust layout names '{other}': {text}");
            }
        }
        assert_eq!(whole, alone, "a block's Rust layout does not depend on the other languages it is emitted in");
        let constants =
            |text: &str| text.lines().filter(|line| line.starts_with("pub const ")).map(str::to_owned).collect::<Vec<_>>();
        assert!(!constants(&whole).is_empty());
        assert_eq!(constants(&whole), constants(&alone));
    }

    #[test]
    fn a_board_with_a_divisor_key_refuses_v4() {
        let bad = r#"
[table]
kind = "board"
board = "b"
vendor = "vend"
family = "fam"
part = "p"
product_model = 1
[[plans]]
name = "n"
default = true
source = "s"
baud_divisor = 0x1234
"#;
        let error = parse(bad).unwrap_err();
        assert!(error.contains("generation derives divisors"), "{error}");
    }

    /// The two carrier spellings mean the same thing: a singular `[carrier]` reads
    /// as a one-row list that is already the default, so the migration sweep can rewrite 15 boards
    /// without moving a single emitted value.
    #[test]
    fn a_singular_carrier_section_reads_as_a_defaulted_one_row_list() {
        let source = r#"
[table]
kind = "board"
board = "b"
vendor = "vend"
family = "fam"
part = "p"
product_model = 1
[carrier]
kind = "edbg-vcp"
baud = 115200
[[plans]]
name = "n"
default = true
source = "s"
"#;
        let Strata::Board(board) = parse(source).expect("parses") else { panic!("expected a board") };
        assert_eq!(board.carriers.len(), 1, "the singular section is one row");
        assert!(board.carriers[0].default, "and that row is the default");
        assert_eq!(board.carrier.kind, "edbg-vcp", "the default row is what emitters read");
        assert_eq!(board.carrier.baud, 115200);
    }

    /// A paired list names each wire's operating point, and the DEFAULT row is the one
    /// emitters derive from -- not merely the first one written.
    #[test]
    fn a_carrier_list_pairs_each_wire_to_a_plan_and_names_one_default() {
        let source = r#"
[table]
kind = "board"
board = "b"
vendor = "vend"
family = "fam"
part = "p"
product_model = 1
[[carriers]]
kind = "uart"
baud = 115200
plan = "slow"
[[carriers]]
kind = "native-usb"
plan = "fast"
default = true
[[plans]]
name = "slow"
default = true
source = "s"
[[plans]]
name = "fast"
source = "s"
"#;
        let Strata::Board(board) = parse(source).expect("parses") else { panic!("expected a board") };
        assert_eq!(board.carriers.len(), 2);
        assert_eq!(board.carrier.kind, "native-usb", "the DEFAULT row wins, not the first");
        assert_eq!(board.carrier.plan, "fast");
    }

    /// A clock block belongs to an operating point some WIRE runs at, so the plans a board
    /// emits one for are the plans its carriers name -- in table order, deduplicated, and
    /// WITHOUT the baud filter the divisor path applies (a native-usb wire has no rate at all,
    /// and naming an operating point is its entire contribution). A plan nothing names is
    /// declared, not consumed, and emits nothing.
    #[test]
    fn the_plans_a_board_emits_a_clock_block_for_are_the_ones_its_carriers_name() {
        let source = r#"
[table]
kind = "board"
board = "b"
vendor = "vend"
family = "fam"
part = "p"
product_model = 1
[[carriers]]
kind = "uart"
role = "uart0"
baud = 115200
plan = "slow"
default = true
[[carriers]]
kind = "native-usb"
plan = "fast"
[[carriers]]
kind = "uart"
role = "uart1"
baud = 9600
plan = "fast"
[[plans]]
name = "slow"
default = true
source = "s"
[[plans]]
name = "fast"
source = "s"
[[plans]]
name = "unused"
source = "s"
"#;
        let Strata::Board(board) = parse(source).expect("parses") else { panic!("expected a board") };
        let names: Vec<&str> = board.carrier_plans().iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["slow", "fast"], "table order, deduplicated, declared-but-unnamed dropped");
        let rated_only: Vec<&str> =
            board.carrier_points("uart0").iter().map(|(_, p)| p.name.as_str()).collect();
        assert_eq!(rated_only, ["slow"], "carrier_points still pairs only rated wires to a role");
    }

    /// A divisor belongs to a (carrier, plan) PAIR, so a board whose secondary wire
    /// rides the same binding at a different operating point derives TWO -- each under its own
    /// plan, kept apart by the `<rate>_<PLAN>` suffix every arm already spells. A carrier that
    /// names no plan reads as the board default (the singular-section reading), and one
    /// that rides no binding role contributes nothing.
    #[test]
    fn a_binding_derives_one_divisor_per_carrier_that_rides_it() {
        let source = r#"
[table]
kind = "board"
board = "b"
vendor = "vend"
family = "fam"
part = "p"
product_model = 1
[[carriers]]
kind = "native-usb"
plan = "fast"
default = true
[[carriers]]
kind = "uart"
role = "uart0"
baud = 115200
plan = "slow"
[[carriers]]
kind = "probe"
role = "uart0"
baud = 9600
[[plans]]
name = "slow"
source = "s"
[[plans]]
name = "fast"
default = true
source = "s"
"#;
        let Strata::Board(board) = parse(source).expect("parses") else { panic!("expected a board") };
        let points = board.carrier_points("uart0");
        assert_eq!(points.len(), 2, "both wires riding uart0 derive, the native-usb one does not");
        assert_eq!((points[0].0.baud, points[0].1.name.as_str()), (115200, "slow"));
        assert_eq!(
            (points[1].0.baud, points[1].1.name.as_str()),
            (9600, "fast"),
            "a carrier naming no plan reads as the board default"
        );
        assert!(board.carrier_points("spi0").is_empty(), "no carrier rides that role");
    }

    /// "Exactly one default" binds only WHEN a board declares carriers. A bare chip with no
    /// wire at all declares none, and the validator must not demand a default of it.
    #[test]
    fn a_board_declaring_no_carrier_is_not_asked_for_a_default() {
        let source = r#"
[table]
kind = "board"
board = "bare"
vendor = "vend"
family = "fam"
part = "p"
product_model = 1
[[plans]]
name = "n"
default = true
source = "s"
"#;
        let Strata::Board(board) = parse(source).expect("a carrier-less board parses") else {
            panic!("expected a board")
        };
        assert!(board.carriers.is_empty());
        assert!(board.carrier.kind.is_empty(), "no wire declared, no default invented");
    }

    #[test]
    fn a_board_memory_section_has_a_closed_source_cited_key_set() {
        let good = r#"
[table]
kind = "board"
board = "b"
vendor = "vend"
family = "fam"
part = "p"
product_model = 1
[memory]
flash = 0x200000
source = "board datasheet"
[[plans]]
name = "n"
default = true
source = "s"
"#;
        let Strata::Board(board) = parse(good).expect("parses") else { panic!("kind") };
        assert_eq!(board.memory.len(), 1);
        assert_eq!(board.memory[0].name, "flash");
        assert_eq!(board.memory[0].kind, "flash");
        assert_eq!(board.memory[0].size, 0x200000);
        assert_eq!(board.memory[0].base, -1, "the chip's own XIP window is not the board's to state");
        assert_eq!(board.xip_flash(), 0x200000);
        let bad_key = good.replace("flash = 0x200000", "ram = 0x1000");
        assert!(parse(&bad_key).unwrap_err().contains("unexpected memory key 'ram'"));
        let uncited = good.replace("source = \"board datasheet\"\n", "");
        assert!(parse(&uncited).unwrap_err().contains("SOURCE-CITED"));
    }

    #[test]
    fn a_board_may_fit_several_memory_regions() {
        let source = r#"
[table]
kind = "board"
board = "b"
vendor = "vend"
family = "fam"
part = "p"
product_model = 1

[[memory]]
name = "qspi"
kind = "flash"
base = 0x90000000
size = 0x1000000
controller = "quadspi"
optional = true
source = "the board user manual"

[[memory]]
name = "sdram"
kind = "ram"
base = 0xC0000000
size = 0x800000
device_size = 0x1000000
controller = "fmc"
optional = true
source = "the board user manual"

[[plans]]
name = "n"
default = true
source = "s"
"#;
        let Strata::Board(board) = parse(source).expect("parses") else { panic!("kind") };
        assert_eq!(board.memory.len(), 2);
        assert_eq!(board.memory[0].base, 0x9000_0000);
        assert_eq!(board.memory[0].controller, "quadspi");
        assert!(board.memory[0].optional);
        assert_eq!(board.xip_flash(), 0, "an externally-controlled flash is not the XIP window");
        assert_eq!(board.memory[1].size, 0x80_0000);
        assert_eq!(board.memory[1].device_size, 0x100_0000);
        assert_eq!(board.memory[1].fitted_size(), 0x100_0000);
        assert_eq!(board.memory[0].fitted_size(), 0x100_0000, "unstated device_size means the same");

        let widened = source.replace("size = 0x800000\ndevice_size = 0x1000000", "size = 0x1000000\ndevice_size = 0x800000");
        assert!(parse(&widened).unwrap_err().contains("cannot exceed the part"));
        let unkinded = source.replace("kind = \"ram\"", "kind = \"eeprom\"");
        assert!(parse(&unkinded).unwrap_err().contains("holds code or it holds data"));
        let unnamed = source.replace("name = \"sdram\"\n", "");
        assert!(parse(&unnamed).unwrap_err().contains("states no name"));
        let collided = source.replace("name = \"sdram\"", "name = \"qspi\"");
        assert!(parse(&collided).unwrap_err().contains("two memory regions are named"));
    }

    #[test]
    fn a_regions_fitted_part_is_kept_as_the_name_the_schematic_prints() {
        let source = r#"
[table]
kind = "board"
board = "b"
vendor = "vend"
family = "fam"
part = "p"
product_model = 1

[[memory]]
name = "psram"
kind = "ram"
base = 0x11000000
size = 0x800000
controller = "qmi"
optional = true
source = "the board schematic"

[memory.psram.device]
part = "APS6404L-3SQR-ZR"
source = "the board schematic"

[[plans]]
name = "n"
default = true
source = "s"
"#;
        let Strata::Board(board) = parse(source).expect("parses") else { panic!("kind") };
        assert_eq!(board.memory[0].part, "APS6404L-3SQR-ZR");
        assert!(board.memory[0].device.is_empty());
        let described = source.replace("\"APS6404L-3SQR-ZR\"", "\"APS6404L-3SQR-ZR, 8 MB QSPI PSRAM\"");
        assert!(parse(&described).unwrap_err().contains("a part is the name the schematic prints"));
        let unnamed = source.replace("part = \"APS6404L-3SQR-ZR\"\n", "");
        let Strata::Board(board) = parse(&unnamed).expect("parses") else { panic!("kind") };
        assert!(board.memory[0].part.is_empty(), "a board that names no part states none");
    }

    /// A board's `[table]` has no key that keeps the board out of a list: `advertised` is refused
    /// as every key outside the closed set is, whatever its value.
    #[test]
    fn a_board_table_has_no_key_that_keeps_the_board_out_of_a_list() {
        let source = r#"
[table]
kind = "board"
board = "b"
vendor = "vend"
family = "fam"
part = "p"
product_model = 1

[[plans]]
name = "n"
default = true
source = "s"
"#;
        parse(source).expect("parses");
        for value in ["false", "true", "\"no\""] {
            let keyed = source.replace("product_model = 1\n", &format!("product_model = 1\nadvertised = {value}\n"));
            let error = parse(&keyed).expect_err("advertised is not a key");
            assert!(error.contains("unexpected [table] key 'advertised'"), "advertised = {value}: {error}");
        }
    }

    #[test]
    fn instance_rows_enforce_the_record_v6() {
        let bad = r#"
[table]
kind = "instances"
family = "fam"
record = ["base", "irq"]
[[instances]]
name = "x0"
block = "blk"
base = 0x1000
"#;
        let error = parse(bad).unwrap_err();
        assert!(error.contains("misses record field 'irq'"), "{error}");
    }

    #[test]
    fn part_pin_ranges_expand() {
        let row = PartRow {
            part: "p".into(),
            package: String::new(),
            flash: 0,
            ram: 0,
            pins: vec!["PA12-PA15".into(), "PB09".into()],
            ..Default::default()
        };
        assert!(row.has_pin("PA13"));
        assert!(row.has_pin("PB09"));
        assert!(!row.has_pin("PA16"));
        assert!(!row.has_pin("PB10"));
    }

    /// A pin-map row naming a pin no part of the family carries. THE DEFECT: the present-list and
    /// the pin map are two statements about the same silicon, and until this check existed only
    /// pins a BINDING reached were held equal -- so a bus with thirty-eight muxed cells and no
    /// binding could name a pin the part does not have, and every gate would stay green.
    #[test]
    fn a_pin_map_row_outside_every_part_present_list_is_refused() {
        let mut set = FamilySet {
            family: "fam".into(),
            instances: InstancesTable {
                family: "fam".into(),
                record: vec!["base".into()],
                rows: vec![InstanceRow {
                    name: "fmc".into(),
                    block: "fmc".into(),
                    values: vec![0xA000_0000], port: String::new() }],
                ..Default::default()
            },
            parts: PartsTable {
                family: "fam".into(),
                rows: vec![PartRow {
                    part: "p".into(),
                    package: "LQFP144".into(),
                    flash: 0,
                    ram: 0,
                    pins: vec!["PF0-PF5".into()],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        let row = |pin: &str| PinRow {
            pin: pin.into(),
            function: "AF12".into(),
            instance: "fmc".into(),
            signal: "a0".into(),
            source: "a datasheet".into(),
        };

        set.pins = PinsTable { family: "fam".into(), rows: vec![row("PF3")], ..Default::default() };
        assert!(validate_family(&set).is_ok(), "a pin inside the present-list is fine");

        set.pins = PinsTable { family: "fam".into(), rows: vec![row("PF9")], ..Default::default() };
        let error = validate_family(&set).unwrap_err();
        assert!(error.contains("'PF9' is in no part's present-list"), "{error}");

        set.parts.rows.clear();
        assert!(validate_family(&set).is_ok(), "a family with no parts row states no present-list");
    }

    /// Two instance rows on one generic clock channel stating different ceilings for it: the
    /// datasheet limits the channel, so the family load refuses the pair rather than letting an
    /// edit to one row leave them disagreeing about one clock. A row stating none beside one that
    /// states one disagrees too.
    #[test]
    fn two_ceilings_on_one_clock_channel_are_refused() {
        let row = |name: &str, channel: i64, ceiling: i64| InstanceRow {
            name: name.into(),
            block: "tc".into(),
            values: vec![0x4200_2800, channel, ceiling],
            port: String::new(),
        };
        let mut set = FamilySet {
            family: "fam".into(),
            instances: InstancesTable {
                family: "fam".into(),
                record: vec!["base".into(), "gclk_core_id".into(), "gclk_max_hz".into()],
                rows: vec![row("tcc2", 0x1B, 96_000_000), row("tc3", 0x1B, 96_000_000), row("tc4", 0x1C, 48_000_000)],
            },
            ..Default::default()
        };
        assert!(validate_family(&set).is_ok(), "one ceiling per channel, stated on both members");

        set.instances.rows[1].values[2] = 48_000_000;
        let error = validate_family(&set).unwrap_err();
        assert!(
            error.contains("tcc2 and tc3 share generic clock channel 0x1B but state its ceiling as 96000000 and 48000000"),
            "{error}"
        );

        set.instances.rows[1].values[2] = -1;
        let error = validate_family(&set).unwrap_err();
        assert!(error.contains("state its ceiling as 96000000 and -1"), "{error}");
    }

    /// A board's wired control line naming a pin its part does not carry: the third list stating
    /// pins about a part, held to the present-list as a binding's pins and a pin-map row are.
    ///
    /// It is not a harmless omission, because a control line emits: an LED row naming a pin the
    /// part does not have produces a real port base and a real mask, so the firmware writes a live
    /// register belonging to some other cell and the board simply does nothing.
    ///
    #[test]
    fn a_board_control_line_outside_its_parts_present_list_is_refused() {
        let set = FamilySet {
            family: "fam".into(),
            parts: PartsTable {
                family: "fam".into(),
                rows: vec![PartRow {
                    part: "p".into(),
                    package: "LQFP144".into(),
                    pins: vec!["PB0".into(), "PB7".into()],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        let board = |pin: &str| BoardTable {
            board: "b".into(),
            family: "fam".into(),
            part: "p".into(),
            devices: vec![ControlPin {
                name: "led0".into(),
                kind: "gpio-out".into(),
                pin: pin.into(),
                active: "high".into(),
                address: -1,
                ..Default::default()
            }],
            ..Default::default()
        };

        assert!(resolve_board(&set, board("PB7")).is_ok(), "a pin inside the present-list is fine");

        let error = resolve_board(&set, board("PA3")).unwrap_err();
        assert!(error.contains("device 'led0' is wired to PA3"), "{error}");
        assert!(error.contains("not in part p's pin list"), "{error}");

        let error = resolve_board(&set, board("PB3")).unwrap_err();
        assert!(error.contains("device 'led0' is wired to PB3"), "{error}");
    }

    /// A board wiring a control line to a pin the PART RESERVES for something inside the package.
    ///
    /// The hazard is that every other check passes it. A reserved pin is in the present-list
    /// -- the part carries it -- so the check above says yes. A control line needs no pin-map row,
    /// so the unrouted shape is never consulted. Generation then composes a real port base and a
    /// real mask, the firmware writes them, and the silicon ignores the write because the pin
    /// belongs to an integrated peripheral. The board does nothing, which looks exactly like a
    /// board with no LED.
    ///
    #[test]
    fn a_reserved_pin_is_refused_to_a_board_and_to_a_binding() {
        let part = |reserved: Vec<(String, String)>| PartRow {
            part: "p".into(),
            package: "QFN48".into(),
            pins: vec!["PA10".into(), "PB7".into()],
            reserved,
            ..Default::default()
        };
        let set = |row: PartRow| FamilySet {
            family: "fam".into(),
            parts: PartsTable { family: "fam".into(), rows: vec![row], ..Default::default() },
            ..Default::default()
        };
        let board = |pin: &str| BoardTable {
            board: "b".into(),
            family: "fam".into(),
            part: "p".into(),
            devices: vec![ControlPin {
                name: "led0".into(),
                kind: "gpio-out".into(),
                pin: pin.into(),
                active: "high".into(),
                address: -1,
                ..Default::default()
            }],
            ..Default::default()
        };

        assert!(
            resolve_board(&set(part(Vec::new())), board("PA10")).is_ok(),
            "an unreserved pin in the present-list is fine -- without this the test below proves nothing"
        );

        let reserved = vec![("PA10".to_string(), "the integrated radio's RFCTRL".to_string())];
        let error = resolve_board(&set(part(reserved.clone())), board("PA10")).unwrap_err();
        assert!(error.contains("device 'led0' is wired to PA10"), "{error}");
        assert!(error.contains("RESERVES for the integrated radio's RFCTRL"), "{error}");

        let mut with_binding = set(part(reserved));
        with_binding.instances = InstancesTable {
            family: "fam".into(),
            record: vec!["base".into()],
            rows: vec![InstanceRow {
                name: "sercom4".into(),
                block: "sercom".into(),
                values: vec![0x4200_0000],
                port: String::new(),
            }],
            ..Default::default()
        };
        let binding = Binding {
            role: "radio".into(),
            kind: "spi".into(),
            instance: "sercom4".into(),
            function: "F".into(),
            pins: vec![("mosi".to_string(), PinRef { pin: "PA10".into(), ..Default::default() })],
            gclk_gen: -1,
            token: -1,
            reference_uv: -1,
            slice: -1,
        };
        let error = validate_bindings(&with_binding, &[binding], "p", "b").unwrap_err();
        assert!(error.contains("claims pin PA10"), "{error}");
        assert!(error.contains("RESERVES"), "{error}");
    }

    /// A part's core sockets, and the combinability test that decides them.
    ///
    /// THE RULE: a target is a selection an IMAGE makes over a part's cores, and
    /// one part admits several -- each core can be an individual target, and two cores "of the same
    /// architecture sharing the same memory space" can also be driven as ONE threaded system.
    ///
    /// Shared memory is not sufficient, and the counter-example is real silicon rather than a
    /// hypothetical: one part here puts either an Arm or a RISC-V core in each of two sockets, over
    /// one address space, with atomics interoperating across the pair -- and its own manual says
    /// that arrangement "requires two separate program images". So the test is BOTH conditions, and
    /// this asserts each one can fail on its own.
    #[test]
    fn core_sockets_are_combinable_only_on_one_architecture_and_one_address_space() {
        let part = |cores: Vec<(&str, Vec<&str>)>, shared: Option<bool>| PartRow {
            part: "p".into(),
            cores: cores
                .into_iter()
                .map(|(s, a)| (s.to_string(), a.into_iter().map(String::from).collect()))
                .collect(),
            cores_share_memory: shared,
            ..Default::default()
        };

        assert!(part(vec![], None).cores_combinable().is_none());

        let symmetric = part(
            vec![("core0", vec!["cortex-m0plus"]), ("core1", vec!["cortex-m0plus"])],
            Some(true),
        );
        assert_eq!(symmetric.cores_combinable(), Some(Ok(())));

        let selectable = part(
            vec![
                ("core0", vec!["cortex-m33", "hazard3"]),
                ("core1", vec!["cortex-m33", "hazard3"]),
            ],
            Some(true),
        );
        assert_eq!(selectable.cores_combinable(), Some(Ok(())));

        let mixed = part(
            vec![("core0", vec!["cortex-m33"]), ("core1", vec!["hazard3"])],
            Some(true),
        );
        let Some(Err(why)) = mixed.cores_combinable() else { panic!("mixed pair reported combinable") };
        assert!(why.contains("no single architecture"), "{why}");

        let split = part(
            vec![("core0", vec!["cortex-m7f"]), ("core1", vec!["cortex-m7f"])],
            Some(false),
        );
        let Some(Err(why)) = split.cores_combinable() else { panic!("split memory reported combinable") };
        assert!(why.contains("one address space"), "{why}");
    }

    /// The core-set table refuses what it cannot check, in the same spirit as the ISA profile.
    #[test]
    fn a_core_set_states_its_sockets_completely_or_is_refused() {
        let base = "\
[table]
kind = \"parts\"
family = \"fam\"

[[parts]]
part = \"p\"
package = \"QFN-56\"
flash = 0
ram = 0x1000
pins = [\"GP0\"]
";
        let with = |line: &str| format!("{base}{line}\nsource = \"a datasheet\"\n");

        assert!(
            parse(&with(
                "cores = { core0 = [\"cortex-m0plus\"], core1 = [\"cortex-m0plus\"] }\ncores_share_memory = true"
            ))
            .is_ok(),
            "two sockets with a shared-memory statement is the whole valid shape"
        );

        let error = parse(&with(
            "cores = { core0 = [\"cortex-m0plus\"], core1 = [\"cortex-m0plus\"] }",
        ))
        .unwrap_err();
        assert!(error.contains("without stating cores_share_memory"), "{error}");

        let error = parse(&with("cores = { core0 = [\"cortex-m0plus\"] }\ncores_share_memory = true"))
            .unwrap_err();
        assert!(error.contains("states one core socket"), "{error}");

        let error = parse(&with(
            "cores = { core0 = [\"cortex-m0plus\"], core1 = [\"m0+\"] }\ncores_share_memory = true",
        ))
        .unwrap_err();
        assert!(error.contains("architecture 'm0+'"), "{error}");

        let error = parse(&with("cores = { core0 = [], core1 = [\"cortex-m0plus\"] }\ncores_share_memory = true"))
            .unwrap_err();
        assert!(error.contains("lists no architecture"), "{error}");

        let error = parse(&with("cores_share_memory = true")).unwrap_err();
        assert!(error.contains("without stating `cores`"), "{error}");
    }

    /// A reservation naming a pin the part does not have: two statements that cannot both be true.
    #[test]
    fn a_reservation_outside_the_present_list_is_refused() {
        let text = "\
[table]
kind = \"parts\"
family = \"fam\"

[[parts]]
part = \"p\"
package = \"QFN48\"
flash = 0x40000
ram = 0x8000
pins = [\"PA10\"]
reserved = { PB16 = \"the radio\" }
source = \"a datasheet\"
";
        let error = parse(text).unwrap_err();
        assert!(error.contains("reserves PB16"), "{error}");
        assert!(error.contains("not in its pin list"), "{error}");

        let empty = text.replace("PB16 = \"the radio\"", "PA10 = \"\"");
        let error = parse(&empty).unwrap_err();
        assert!(error.contains("empty owner"), "{error}");

        let good = text.replace("PB16 = \"the radio\"", "PA10 = \"the radio\"");
        assert!(parse(&good).is_ok(), "a reservation on a present pin, with an owner, is fine");
    }

    #[test]
    fn rust_instances_mirror_the_csharp_names_and_spellings() {
        let table = InstancesTable {
            family: "fam".into(),
            record: vec!["base".into(), "gclk_core_id".into(), "apbc_bit".into(), "irq".into()],
            rows: vec![
                InstanceRow {
                    name: "sercom3".into(),
                    block: "sercom".into(),
                    values: vec![0x42001400, 0x17, 5, 12], port: String::new() },
                InstanceRow { name: "gclk".into(), block: "gclk".into(), values: vec![0x40000C00, -1, -1, -1], port: String::new() },
            ],
        };
        let rust = emit_instances_rust(&table, "src.toml", "regen").expect("emits");
        let csharp = emit_instances_csharp(&table, "src.toml", "regen").expect("emits");
        for (rust_line, csharp_line) in [
            ("pub const SERCOM3_BASE: u32 = 0x42001400;", "public const uint SERCOM3_BASE = 0x42001400;"),
            ("pub const SERCOM3_GCLK_CORE_ID: u32 = 23;", "public const uint SERCOM3_GCLK_CORE_ID = 23;"),
            ("pub const SERCOM3_APBC_BIT: u32 = 5;", "public const uint SERCOM3_APBC_BIT = 5;"),
            ("pub const SERCOM3_APBC_MASK: u32 = 0x20;", "public const uint SERCOM3_APBC_MASK = 0x20;"),
            ("pub const SERCOM3_IRQ: u32 = 12;", "public const uint SERCOM3_IRQ = 12;"),
            ("pub const GCLK_BASE: u32 = 0x40000C00;", "public const uint GCLK_BASE = 0x40000C00;"),
        ] {
            assert!(rust.contains(rust_line), "missing: {rust_line}\n{rust}");
            assert!(csharp.contains(csharp_line), "missing: {csharp_line}\n{csharp}");
        }
        assert!(!rust.contains("GCLK_GCLK_CORE_ID"), "-1 fields must emit nothing");
        assert!(rust.starts_with("//! GENERATED by lamella-bsp-gen from src.toml -- DO NOT EDIT."));
    }

    #[test]
    fn swift_instances_mirror_the_csharp_names_and_spellings() {
        let table = InstancesTable {
            family: "fam".into(),
            record: vec!["base".into(), "gclk_core_id".into(), "apbc_bit".into(), "irq".into()],
            rows: vec![
                InstanceRow {
                    name: "sercom3".into(),
                    block: "sercom".into(),
                    values: vec![0x42001400, 0x17, 5, 12], port: String::new() },
                InstanceRow { name: "gclk".into(), block: "gclk".into(), values: vec![0x40000C00, -1, -1, -1], port: String::new() },
            ],
        };
        let swift = emit_instances_swift(&table, "src.toml", "regen").expect("emits");
        for line in [
            "public enum FamInstances {",
            "    public static let SERCOM3_BASE: UInt32 = 0x42001400",
            "    public static let SERCOM3_GCLK_CORE_ID: UInt32 = 23",
            "    public static let SERCOM3_APBC_BIT: UInt32 = 5",
            "    public static let SERCOM3_APBC_MASK: UInt32 = 0x20",
            "    public static let SERCOM3_IRQ: UInt32 = 12",
            "    public static let GCLK_BASE: UInt32 = 0x40000C00",
        ] {
            assert!(swift.contains(line), "missing: {line}\n{swift}");
        }
        assert!(!swift.contains("GCLK_GCLK_CORE_ID"), "-1 fields must emit nothing");
        assert!(swift.starts_with("// GENERATED by lamella-bsp-gen from src.toml -- DO NOT EDIT."));
        assert!(swift.trim_end().ends_with('}'), "the namespace closes");
    }

    /// A small family whose EIC section is complete: two lines, the non-maskable interrupt, and a
    /// pad in a second group sharing line 1 at an index the modulo rule would not give it.
    fn extint_family() -> FamilySet {
        let constants = |pairs: &[(&str, i64)]| -> Vec<(String, crate::Int)> {
            pairs.iter().map(|(name, value)| ((*name).to_string(), crate::Int { value: *value, hex: false })).collect()
        };
        let row = |pin: &str, signal: &str| PinRow {
            pin: pin.into(),
            function: "A".into(),
            instance: "eic".into(),
            signal: signal.into(),
            source: "a datasheet".into(),
        };
        FamilySet {
            family: "fam".into(),
            blocks: vec![
                BlockTable {
                    family: "fam".into(),
                    block: "eic".into(),
                    constants: constants(&[("LINE_COUNT", 2)]),
                    ..Default::default()
                },
                BlockTable {
                    family: "fam".into(),
                    block: "port".into(),
                    constants: constants(&[("FUNC_A", 0), ("FUNC_B", 1)]),
                    ..Default::default()
                },
            ],
            pins: PinsTable {
                family: "fam".into(),
                rows: vec![row("PA00", "extint0"), row("PA01", "extint1"), row("PA08", "nmi"), row("PB03", "extint1")],
            },
            parts: PartsTable {
                family: "fam".into(),
                rows: vec![PartRow {
                    part: "p".into(),
                    pins: vec!["PA00-PA01".into(), "PA08".into(), "PB03".into()],
                    ..Default::default()
                }],
            },
            ..Default::default()
        }
    }

    #[test]
    fn the_extint_lookup_answers_each_row_in_all_three_languages() {
        let map = extint_map(&extint_family()).expect("a complete section").expect("a section is stated");
        let csharp = emit_pins_csharp(&map, "regen").expect("C# emits");
        let rust = emit_pins_rust(&map, "regen").expect("Rust emits");
        let swift = emit_pins_swift(&map, "regen").expect("Swift emits");

        for line in [
            "    internal sealed class FamPins",
            "        public const int EXTINT_NONE = -1;",
            "        public const int EXTINT_NMI = -2;",
            "        public const uint EXTINT_FUNCTION = 0;",
            "        public static int ExtIntLine(int group, int index)",
            "            if (group == 0)",
            "                    case 0: return 0;",
            "                    case 1: return 1;",
            "                    case 8: return EXTINT_NMI;",
            "            if (group == 1)",
            "                    case 3: return 1;",
            "        /// <param name=\"group\">The PORT group: 0 for PA, 1 for PB.</param>",
        ] {
            assert!(csharp.contains(line), "C# is missing: {line}\n{csharp}");
        }
        assert!(csharp.contains("a line below FamEicLayout.LINE_COUNT"), "{csharp}");

        for line in [
            "pub const EXTINT_NONE: i32 = -1;",
            "pub const EXTINT_NMI: i32 = -2;",
            "pub const EXTINT_FUNCTION: u32 = 0;",
            "pub const fn extint_line(group: u32, index: u32) -> i32 {",
            "        (0, 0) => 0,",
            "        (0, 1) => 1,",
            "        (0, 8) => EXTINT_NMI,",
            "        (1, 3) => 1,",
            "        _ => EXTINT_NONE,",
            "/// 0 for PA, 1 for PB; `index` is the pad's index within its group.",
        ] {
            assert!(rust.contains(line), "Rust is missing: {line}\n{rust}");
        }
        assert!(rust.contains("below `LINE_COUNT` in `fam_eic_layout`"), "{rust}");

        for line in [
            "public enum FamPins {",
            "    public static let EXTINT_NONE: Int32 = -1",
            "    public static let EXTINT_NMI: Int32 = -2",
            "    public static let EXTINT_FUNCTION: UInt32 = 0",
            "    public static func extIntLine(group: UInt32, index: UInt32) -> Int32 {",
            "        case (0, 0): return 0",
            "        case (0, 1): return 1",
            "        case (0, 8): return EXTINT_NMI",
            "        case (1, 3): return 1",
            "        default: return EXTINT_NONE",
        ] {
            assert!(swift.contains(line), "Swift is missing: {line}\n{swift}");
        }

        assert!(!csharp.contains("case 2:") && !rust.contains("(0, 2)") && !swift.contains("case (0, 2)"));

        let mut plain = extint_family();
        plain.pins.rows.retain(|row| row.instance != "eic");
        assert!(extint_map(&plain).expect("a table with no EIC rows is not an error").is_none());
    }

    /// Every way an EIC section can fail to state the lookup whole is REFUSED, each with a message
    /// naming what is missing. The baseline is asserted complete first, and each case breaks exactly
    /// one thing about it.
    #[test]
    fn an_extint_section_the_lookup_cannot_state_whole_is_refused() {
        assert!(
            extint_map(&extint_family()).is_ok(),
            "the baseline is complete -- without this every refusal below proves nothing"
        );

        fn refused(edit: impl Fn(&mut FamilySet), expect: &str) {
            let mut set = extint_family();
            edit(&mut set);
            match extint_map(&set) {
                Err(error) => assert!(error.contains(expect), "expected '{expect}' in: {error}"),
                Ok(_) => panic!("accepted a section that should be refused: {expect}"),
            }
        }

        refused(|set| set.parts.rows[0].pins.push("PB04".into()), "PB04 is in a part's present-list with no EIC row");
        refused(|set| set.blocks[0].constants[0].1.value = 3, "no EIC row raises line 2 of the 3");
        refused(|set| set.pins.rows[1].signal = "extint2".into(), "'PA01' states EXTINT 2, but the eic block states 2 lines");
        refused(|set| set.pins.rows[0].signal = "pad0".into(), "states signal 'pad0'");
        refused(
            |set| {
                let duplicate = set.pins.rows[0].clone();
                set.pins.rows.push(duplicate);
            },
            "'PA00' has two EIC rows",
        );
        refused(|set| set.pins.rows[3].function = "B".into(), "select function A on PA00 and B on PB03");
        refused(|set| set.blocks[0].constants.clear(), "states no LINE_COUNT");
        refused(|set| set.blocks[1].constants.clear(), "no FUNC_A constant");
        refused(|set| set.blocks.retain(|block| block.block != "eic"), "no eic block table");
        refused(|set| set.blocks[0].emit = Some(vec!["rust".into()]), "the eic block's table narrows its languages");
    }

    #[test]
    fn snake_maps_board_ids_to_module_file_stems() {
        assert_eq!(snake("microchip-sam-d21-xplained-pro"), "microchip_sam_d21_xplained_pro");
        assert_eq!(snake("arduino-zero"), "arduino_zero");
        assert_eq!(snake("samd21"), "samd21");
    }


    const DEVICE_BASE: &str = r#"
[table]
kind = "device-base"
family = "fam"
sources = ["a vendor datasheet"]
notes = ["shared by both members"]

[buses.i2c]
kind = "i2c"
register_read_transform = "identity"
register_write_transform = "identity"
read_protocol = "write-register-then-repeated-start-read"

[buses.spi]
kind = "spi"
register_read_transform = "set-bit7"
register_write_transform = "clear-bit7"
read_protocol = "single-chip-select-address-then-clock-data"
modes = [0, 3]

[address]
bus = "i2c"
base = 0x76

[[address.straps]]
pin = "SDO"
bit = 0
low = 0x76
high = 0x77

[identity]
reg = 0xD0
width = 8

[registers.ctrl_meas]
reg = 0xF4
width = 8
access = "read-write"
fields = { mode = [0, 2], osrs_p = [2, 3] }
notes = "prose"

[registers.status]
reg = 0xF3
width = 8
access = "read-only"
fields = { measuring = [3, 1] }

[registers.press]
reg = 0xF7
width = 24
access = "read-only"
fields = { press_msb = [16, 8], press_lsb = [8, 8], press_xlsb = [4, 4] }

[enums.mode]
sleep = 0
forced = 1
normal = 3
notes = "value 2 also selects forced"

[calibration.temperature]
form = "fam-t-int32"
byte_order = "little"
output_scale = "centi-degrees-celsius"

[[calibration.temperature.read]]
name = "dig_T1"
reg = 0x88
width = 16
signed = false

[[calibration.temperature.read]]
name = "dig_T2"
reg = 0x8A
width = 16
signed = true

[[sequences.forced_measurement]]
step = "write-field"
register = "ctrl_meas"
field = "mode"
value = 1

[[sequences.forced_measurement]]
step = "poll-field-until"
register = "status"
field = "measuring"
value = 0
bounded = true

[[sequences.forced_measurement]]
step = "burst-read"
from = "press"
length_from = "measurement.burst_length"
"#;

    const DEVICE_MEMBER: &str = r#"
[table]
kind = "device"
family = "fam"
part = "one"
base = "fam"

[sourcing]
facts = "primary"
validation = "none"

[identity]
reg = 0xD0
width = 8
values = [0x56, 0x57, 0x58]

[measurement]
burst_length = 6
resolution_bits = "16..20, depending only on the oversampling setting"

[enums.standby_us]
"0" = 500
"6" = 2000000
"7" = 4000000
"#;

    fn device(text: &str) -> DeviceTable {
        match parse(text).expect("the part table parses") {
            Strata::Device(table) => table,
            other => panic!("expected a device table, got {other:?}"),
        }
    }

    #[test]
    fn parses_a_device_base() {
        let table = device(DEVICE_BASE);
        assert!(table.is_base);
        assert_eq!(table.family, "fam");
        assert!(table.part.is_empty());

        assert_eq!(table.buses.len(), 2);
        let spi = table.bus("spi").expect("the spi bus");
        assert_eq!(spi.register_read_transform, "set-bit7");
        assert_eq!(spi.register_write_transform, "clear-bit7");
        assert_eq!(spi.modes, vec![Int { value: 0, hex: false }, Int { value: 3, hex: false }]);
        assert_eq!(table.bus("i2c").expect("the i2c bus").register_read_transform, "identity");

        let address = table.address.as_ref().expect("an address model");
        assert_eq!(address.base.value, 0x76);
        assert_eq!(address.straps.len(), 1);
        assert_eq!(address.straps[0].pin, "SDO");
        assert_eq!(address.straps[0].high.value, 0x77);

        let identity = table.identity.as_ref().expect("an identity");
        assert_eq!(identity.reg.value, 0xD0);
        assert!(identity.values.is_empty(), "a base states where to look, not what to accept");

        let ctrl = table.register("ctrl_meas").expect("ctrl_meas");
        assert_eq!(ctrl.reg.value, 0xF4);
        assert_eq!(ctrl.access, "read-write");
        assert_eq!(ctrl.fields.len(), 2);
        assert_eq!(ctrl.fields[1].name, "osrs_p");
        assert_eq!(ctrl.fields[1].mask(), 0x1C);

        let mode = table.enumeration("mode").expect("the mode encoding");
        assert_eq!(mode.members.len(), 3, "`notes` is prose, never a member");
        assert_eq!(mode.members[2], ("normal".to_string(), Int { value: 3, hex: false }));

        let record = &table.calibrations[0];
        assert_eq!(record.form, "fam-t-int32");
        assert_eq!(record.reads.len(), 2);
        assert_eq!(record.reads[0].name, "dig_T1");
        assert!(!record.reads[0].signed, "dig_T1 is unsigned and its sibling is not");
        assert!(record.reads[1].signed);

        let (name, steps) = &table.sequences[0];
        assert_eq!(name, "forced_measurement");
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].value, Some(Int { value: 1, hex: false }));
        assert!(steps[1].bounded, "an unbounded poll on an absent part is a hang");
        assert_eq!(steps[2].length_from, "measurement.burst_length");
    }

    #[test]
    fn parses_a_device_member_with_a_value_set_and_numeric_enum_keys() {
        let table = device(DEVICE_MEMBER);
        assert!(!table.is_base);
        assert_eq!(table.part, "one");
        assert_eq!(table.base, "fam");
        assert_eq!(table.burst_length, 6);

        let identity = table.identity.as_ref().expect("an identity");
        assert_eq!(
            identity.values,
            vec![
                Int { value: 0x56, hex: true },
                Int { value: 0x57, hex: true },
                Int { value: 0x58, hex: true },
            ]
        );

        let standby = table.enumeration("standby_us").expect("the standby encoding");
        assert_eq!(standby.members[0], ("0".to_string(), Int { value: 500, hex: false }));
        assert_eq!(standby.members[2], ("7".to_string(), Int { value: 4_000_000, hex: false }));
    }

    #[test]
    fn a_device_register_may_not_spell_offset() {
        let text = "[table]\nkind = \"device\"\nfamily = \"f\"\npart = \"p\"\n\
                    [registers.id]\noffset = 0xD0\nwidth = 8\n";
        let error = parse(text).expect_err("offset is refused");
        assert!(error.contains("'offset'"), "the message names the key: {error}");
        assert!(error.contains("'reg'"), "the message names the repair: {error}");
    }

    #[test]
    fn a_device_table_refuses_a_float_at_any_depth() {
        let bare = "[table]\nkind = \"device\"\nfamily = \"f\"\npart = \"p\"\n\
                    [enums.standby]\n\"6\" = 0.5\n";
        let error = parse(bare).expect_err("a bare float is refused");
        assert!(error.contains("never a float"), "{error}");
        let nested = "[table]\nkind = \"device\"\nfamily = \"f\"\npart = \"p\"\n\
                      [buses.spi]\nkind = \"spi\"\nmodes = [0, 3.5]\n";
        assert!(parse(nested).expect_err("a float inside an array is refused").contains("never a float"));
    }

    #[test]
    fn a_device_file_refuses_what_is_outside_its_closed_key_set() {
        let section = "[table]\nkind = \"device\"\nfamily = \"f\"\npart = \"p\"\n[regions]\nR = 0x1000\n";
        assert!(parse(section).is_err(), "a chip block's section is not a part's");
        let key = "[table]\nkind = \"device\"\nfamily = \"f\"\npart = \"p\"\n\
                   [identity]\nreg = 0xD0\nwidth = 8\nvalue = 0x60\n";
        assert!(parse(key).is_err(), "the singular 'value' is not the identity key set");
        let widthless = "[table]\nkind = \"device\"\nfamily = \"f\"\npart = \"p\"\n\
                         [registers.id]\nreg = 0xD0\n";
        assert!(parse(widthless).expect_err("a register needs a width").contains("widths are data"));
        let unnamed = "[table]\nkind = \"device\"\nfamily = \"f\"\n";
        assert!(parse(unnamed).expect_err("a part needs an id").contains("part id"));
        let chained = "[table]\nkind = \"device-base\"\nfamily = \"f\"\nbase = \"g\"\n";
        assert!(parse(chained).expect_err("a base has no base").contains("one level"));
        let orphan = "[table]\nkind = \"device\"\nfamily = \"f\"\npart = \"p\"\n\
                      [[calibration.temperature.read]]\nname = \"dig_T1\"\nreg = 0x88\nwidth = 16\n";
        assert!(parse(orphan).expect_err("a read needs its record").contains("[calibration.temperature]"));
    }


    /// The least a part may say about its own sourcing, so a fixture testing something else can
    /// satisfy the requirement without being about it.
    const SOURCING: &str = "[sourcing]\nfacts = \"primary\"\nvalidation = \"none\"\n";

    fn flattened(member: &str) -> DeviceTable {
        let set = DeviceSet {
            family: "fam".into(),
            base: Some(device(DEVICE_BASE)),
            parts: vec![device(member)],
        };
        resolve_device(&set, &set.parts[0]).expect("the member resolves against its base")
    }

    /// A part that states it has NO identity register may still declare a register at 0x00.
    ///
    /// `[identity] absent` leaves `reg` and `width` at their defaults, 0 and 0, so a cross-check of
    /// an identity against its own register-map entry would compare those defaults against
    /// whatever register sits at 0x00 -- most parts' first register -- and refuse the table over a
    /// fact it never states: "[identity] reads register 0x0 as 0 bits". An absence is not a claim,
    /// just as an omitted polarity is not active-high.
    #[test]
    fn a_part_with_no_identity_may_declare_a_register_at_zero() {
        let base = DEVICE_BASE
            .replace("[registers.ctrl_meas]\nreg = 0xF4", "[registers.ctrl_meas]\nreg = 0x00")
            .replace(
                "[identity]\nreg = 0xD0\nwidth = 8\n",
                "[identity]\nabsent = \"this fixture describes no identity register\"\n",
            );
        let member = DEVICE_MEMBER.replace(
            "[identity]\nreg = 0xD0\nwidth = 8\nvalues = [0x56, 0x57, 0x58]",
            "[identity]\nabsent = \"this fixture describes no identity register\"",
        );
        assert!(base.contains("[registers.ctrl_meas]\nreg = 0x00"), "the base puts a register at 0x00");
        assert!(member.contains("absent ="), "the member states no identity");
        let set = DeviceSet {
            family: "fam".into(),
            base: Some(device(&base)),
            parts: vec![device(&member)],
        };
        let part = resolve_device(&set, &set.parts[0]).expect("the member resolves against its base");
        validate_device(&part).expect("a part with no identity and a register at 0x00 is ordinary");
    }

    /// ...and the check it is exempt from still fires where an identity WAS stated. A fix that
    /// silenced the disagreement outright would look identical from the test above.
    #[test]
    fn a_stated_identity_still_has_to_agree_with_its_register_map_entry() {
        let member = DEVICE_MEMBER
            .replace("[identity]\nreg = 0xD0\nwidth = 8", "[identity]\nreg = 0xF4\nwidth = 16");
        let part = flattened(&member);
        let error = validate_device(&part)
            .expect_err("an identity 16 bits wide over an 8-bit mapped register is a disagreement");
        assert!(error.contains("0xF4"), "the message names the register: {error}");
        assert!(error.contains("16 bits"), "and both widths: {error}");
    }

    fn emissions(part: &DeviceTable) -> [String; 4] {
        let sources = vec!["member.toml".to_string(), "base.toml".to_string()];
        [
            emit_part_csharp(part, &sources, "regen").expect("C# emits"),
            emit_part_rust(part, &sources, "regen").expect("rust emits"),
            emit_part_swift(part, &sources, "regen").expect("swift emits"),
            emit_part_python(part, &sources, "regen").expect("python emits"),
        ]
    }

    #[test]
    fn a_member_emits_its_base_flattened() {
        let part = flattened(DEVICE_MEMBER);
        let [csharp, ..] = emissions(&part);
        for line in [
            "public const uint CTRL_MEAS_REG = 0xF4;",
            "public const uint CTRL_MEAS_OSRS_P = 0x1C;",
            "public const string BUS_SPI_REGISTER_READ_TRANSFORM = \"set-bit7\";",
            "public const uint ADDRESS_STRAP_SDO_HIGH = 0x77;",
            "public const string TEMPERATURE_FORM = \"fam-t-int32\";",
            "public const uint TEMPERATURE_DIG_T2_SIGNED = 1;",
            "public const uint IDENTITY_VALUE_COUNT = 3;",
            "public const uint IDENTITY_VALUE_2 = 0x58;",
            "public const uint BURST_LENGTH = 6;",
            "public const uint STANDBY_US_6 = 2000000;",
            "public const uint IDENTITY_REG = 0xD0;",
        ] {
            assert!(csharp.contains(line), "missing: {line}\n{csharp}");
        }
        assert!(!csharp.contains("Bmx280"), "the base is resolved away, not referenced");
    }

    #[test]
    fn an_inherited_encoding_is_replaced_whole_and_never_merged() {
        let member = format!(
            "[table]\nkind = \"device\"\nfamily = \"fam\"\npart = \"one\"\nbase = \"fam\"\n{SOURCING}\
             [identity]\nreg = 0xD0\nwidth = 8\nvalues = [0x60]\n\
             [measurement]\nburst_length = 6\n\
             [enums.mode]\nsleep = 0\nforced = 2\n"
        );
        let part = flattened(&member);
        let [csharp, ..] = emissions(&part);
        assert!(csharp.contains("public const uint MODE_FORCED = 2;"), "the member's code wins");
        assert!(
            !csharp.contains("MODE_NORMAL"),
            "a code the member did not restate must NOT survive from the base:\n{csharp}"
        );
    }

    #[test]
    fn the_four_languages_spell_the_same_names_and_values() {
        let part = flattened(DEVICE_MEMBER);
        let [csharp, rust, swift, python] = emissions(&part);
        let pairs = |text: &str, strip: &str, name_of: fn(&str) -> String| -> Vec<(String, String)> {
            text.lines()
                .filter_map(|line| line.trim().strip_prefix(strip).map(str::to_string))
                .filter_map(|line| {
                    let (declared, value) = line.split_once(" = ")?;
                    Some((name_of(declared), value.trim_end_matches(';').trim().to_string()))
                })
                .collect()
        };
        let after_type = |declared: &str| declared.split_whitespace().last().unwrap_or_default().to_string();
        let before_type = |declared: &str| declared.split(':').next().unwrap_or_default().trim().to_string();
        let cs = pairs(&csharp, "public const ", after_type);
        let rs = pairs(&rust, "pub const ", before_type);
        let sw = pairs(&swift, "public static let ", before_type);
        let py: Vec<(String, String)> = python
            .lines()
            .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
            .filter_map(|line| line.split_once(" = "))
            .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
            .collect();

        assert!(cs.len() > 60, "the sample part emits a real table, got {}", cs.len());
        assert_eq!(cs.len(), rs.len(), "C# and rust emit a different number of facts");
        assert_eq!(cs.len(), sw.len(), "C# and swift emit a different number of facts");
        assert_eq!(cs.len(), py.len(), "C# and python emit a different number of facts");
        for (at, (name, value)) in cs.iter().enumerate() {
            assert_eq!((name, value), (&rs[at].0, &rs[at].1), "rust differs at row {at}");
            assert_eq!((name, value), (&sw[at].0, &sw[at].1), "swift differs at row {at}");
            assert_eq!((name, value), (&py[at].0, &py[at].1), "python differs at row {at}");
        }
    }

    #[test]
    fn a_sequence_step_carries_its_own_resolved_register_mask_and_length() {
        let part = flattened(DEVICE_MEMBER);
        let [csharp, ..] = emissions(&part);
        for line in [
            "public const string FORCED_MEASUREMENT_STEP_1_OP = \"poll-field-until\";",
            "public const string FORCED_MEASUREMENT_STEP_1_TARGET = \"status.measuring\";",
            "public const uint FORCED_MEASUREMENT_STEP_1_REG = 0xF3;",
            "public const uint FORCED_MEASUREMENT_STEP_1_MASK = 0x8;",
            "public const uint FORCED_MEASUREMENT_STEP_1_LSB = 3;",
            "public const uint FORCED_MEASUREMENT_STEP_1_BOUNDED = 1;",
            "public const uint FORCED_MEASUREMENT_STEP_2_LENGTH = 6;",
        ] {
            assert!(csharp.contains(line), "missing: {line}\n{csharp}");
        }
        assert!(!csharp.contains("LENGTH_FROM"), "a reference the generator can resolve is resolved");
    }

    #[test]
    fn a_flattened_part_is_refused_when_a_reference_goes_nowhere() {
        let with = |body: &str| -> String {
            format!(
                "[table]\nkind = \"device\"\nfamily = \"fam\"\npart = \"one\"\nbase = \"fam\"\n{SOURCING}\
                 [identity]\nreg = 0xD0\nwidth = 8\nvalues = [0x60]\n[measurement]\nburst_length = 6\n{body}"
            )
        };
        let set = |text: &str| DeviceSet {
            family: "fam".into(),
            base: Some(device(DEVICE_BASE)),
            parts: vec![device(text)],
        };
        let emit = |text: &str| -> Result<String, String> {
            let s = set(text);
            let part = resolve_device(&s, &s.parts[0])?;
            emit_part_csharp(&part, &["m.toml".to_string()], "regen")
        };

        let dangling = with("[[sequences.reset]]\nstep = \"write-field\"\nregister = \"nowhere\"\nvalue = 1\n");
        assert!(emit(&dangling).expect_err("a dangling register is refused").contains("nowhere"));

        let bad_field = with("[[sequences.reset]]\nstep = \"write-field\"\nregister = \"status\"\nfield = \"nope\"\nvalue = 1\n");
        assert!(emit(&bad_field).expect_err("a dangling field is refused").contains("status.nope"));

        let bad_depends = with("[calibration.humidity]\nform = \"h\"\ndepends_on = [\"nowhere\"]\n");
        assert!(emit(&bad_depends).expect_err("a dangling dependency is refused").contains("nowhere"));

        let no_values =
            format!("[table]\nkind = \"device\"\nfamily = \"fam\"\npart = \"one\"\nbase = \"fam\"\n{SOURCING}");
        assert!(emit(&no_values).expect_err("an empty identity is refused").contains("accepts no value"));

        let mismatch = format!(
            "[table]\nkind = \"device\"\nfamily = \"fam\"\npart = \"one\"\nbase = \"fam\"\n{SOURCING}\
             [identity]\nreg = 0xF4\nwidth = 16\nvalues = [0x60]\n"
        );
        assert!(emit(&mismatch).expect_err("a width disagreement is refused").contains("[registers.ctrl_meas]"));
    }


    /// A member with an arbitrary `[sourcing]` body, everything else minimal and valid.
    fn sourced(body: &str) -> String {
        format!(
            "[table]\nkind = \"device\"\nfamily = \"fam\"\npart = \"one\"\nbase = \"fam\"\n\
             [sourcing]\n{body}\
             [identity]\nreg = 0xD0\nwidth = 8\nvalues = [0x60]\n[measurement]\nburst_length = 6\n"
        )
    }

    /// Resolves and emits one member against the shared base, so a refusal from either stage
    /// surfaces the same way.
    fn emit_one(text: &str) -> Result<String, String> {
        let set = DeviceSet {
            family: "fam".into(),
            base: Some(device(DEVICE_BASE)),
            parts: vec![device(text)],
        };
        let part = resolve_device(&set, &set.parts[0])?;
        emit_part_csharp(&part, &["m.toml".to_string()], "regen")
    }

    #[test]
    fn a_part_must_declare_how_well_it_is_known() {
        let silent = "[table]\nkind = \"device\"\nfamily = \"fam\"\npart = \"one\"\nbase = \"fam\"\n\
                      [identity]\nreg = 0xD0\nwidth = 8\nvalues = [0x60]\n[measurement]\nburst_length = 6\n";
        let error = emit_one(silent).expect_err("a part that states no sourcing is refused");
        assert!(error.contains("states no [sourcing]"), "{error}");

        assert!(emit_one(&sourced("facts = \"primary\"\nvalidation = \"none\"\n")).is_ok());
    }

    #[test]
    fn a_tier_outside_the_closed_set_is_refused() {
        let facts = emit_one(&sourced("facts = \"datasheet\"\nvalidation = \"none\"\n"))
            .expect_err("an unknown facts tier is refused");
        assert!(facts.contains("primary, secondary"), "{facts}");

        let validation = emit_one(&sourced("facts = \"primary\"\nvalidation = \"tested\"\n"))
            .expect_err("an unknown validation tier is refused");
        assert!(validation.contains("none, identified, exercised"), "{validation}");
    }

    #[test]
    fn second_hand_facts_must_name_what_they_are_second_hand_to() {
        let unnamed = emit_one(&sourced("facts = \"secondary\"\nvalidation = \"none\"\n"))
            .expect_err("secondary sourcing with no derived_from is refused");
        assert!(unnamed.contains("names no derived_from"), "{unnamed}");

        let both = emit_one(&sourced(
            "facts = \"primary\"\nderived_from = \"two\"\nvalidation = \"none\"\n",
        ))
        .expect_err("primary sourcing that also derives is refused");
        assert!(both.contains("derives from nothing"), "{both}");
    }

    #[test]
    fn a_derived_from_must_name_a_sibling_the_family_actually_has() {
        let absent = emit_one(&sourced(
            "facts = \"secondary\"\nderived_from = \"ghost\"\nvalidation = \"none\"\n",
        ))
        .expect_err("a derived_from naming no sibling is refused");
        assert!(absent.contains("not a part of family 'fam'"), "{absent}");

        let itself = emit_one(&sourced(
            "facts = \"secondary\"\nderived_from = \"one\"\nvalidation = \"none\"\n",
        ))
        .expect_err("a self-referential derived_from is refused");
        assert!(itself.contains("names the part itself"), "{itself}");
    }

    #[test]
    fn a_validation_rank_must_say_what_earned_it() {
        let bare = emit_one(&sourced("facts = \"primary\"\nvalidation = \"identified\"\n"))
            .expect_err("a rank above none with no evidence is refused");
        assert!(bare.contains("no evidence is stated"), "{bare}");

        let unclaimed = emit_one(&sourced(
            "facts = \"primary\"\nvalidation = \"none\"\nevidence = \"it answered once\"\n",
        ))
        .expect_err("evidence under a rank of none is refused");
        assert!(unclaimed.contains("earns no rank"), "{unclaimed}");

        let earned = emit_one(&sourced(
            "facts = \"primary\"\nvalidation = \"identified\"\n\
             evidence = \"the identity register answered the same value in every read, and a control that never selected the part read a different one\"\n",
        ))
        .expect("a rank with its evidence emits");
        assert!(earned.contains("public const string SOURCING_VALIDATION = \"identified\";"), "{earned}");
        assert!(earned.contains("SOURCING_EVIDENCE"), "{earned}");
    }

    #[test]
    fn a_family_base_may_not_rank_itself() {
        let ranked = format!("{DEVICE_BASE}\n[sourcing]\nfacts = \"primary\"\nvalidation = \"none\"\n");
        let error = parse(&ranked).expect_err("a base that ranks itself is refused");
        assert!(error.contains("sourced differently for each member"), "{error}");
    }

    #[test]
    fn the_sourcing_tier_never_joins_the_family_invariant() {
        let one = device(&sourced("facts = \"primary\"\nvalidation = \"none\"\n"));
        let two = device(
            &sourced("facts = \"secondary\"\nderived_from = \"one\"\nvalidation = \"none\"\n")
                .replace("part = \"one\"", "part = \"two\""),
        );
        let set = DeviceSet { family: "fam".into(), base: Some(device(DEVICE_BASE)), parts: vec![one, two] };
        let resolved: Vec<DeviceTable> =
            set.parts.iter().map(|p| resolve_device(&set, p).expect("resolves")).collect();

        for part in &resolved {
            let rows = device_rows(part).expect("rows");
            assert!(
                rows.iter().any(|r| matches!(r, Row::Str(n, v) if n == "SOURCING_VALIDATION" && v == "none")),
                "both members state validation = none"
            );
        }

        let common = common_rows(&resolved).expect("the family intersects");
        assert!(
            !common.iter().any(|r| matches!(r, Row::Str(n, _) if n.starts_with("SOURCING_"))),
            "no sourcing row may be a family invariant"
        );
        assert!(
            common.iter().any(|r| matches!(r, Row::Uint(n, _) if n == "CTRL_MEAS_REG")),
            "an ordinary shared fact still intersects"
        );
    }

    #[test]
    fn every_language_spells_the_tier() {
        let second = device(
            &sourced("facts = \"secondary\"\nderived_from = \"one\"\nvalidation = \"none\"\n")
                .replace("part = \"one\"", "part = \"two\""),
        );
        let set = DeviceSet {
            family: "fam".into(),
            base: Some(device(DEVICE_BASE)),
            parts: vec![device(&sourced("facts = \"primary\"\nvalidation = \"none\"\n")), second],
        };
        let part = resolve_device(&set, &set.parts[1]).expect("the second member resolves");
        let [csharp, rust, swift, python] = emissions(&part);
        for (rendered, spelling) in [
            (&csharp, "public const string SOURCING_FACTS = \"secondary\";"),
            (&rust, "pub const SOURCING_FACTS: &str = \"secondary\";"),
            (&swift, "public static let SOURCING_FACTS: StaticString = \"secondary\""),
            (&python, "SOURCING_FACTS = \"secondary\""),
        ] {
            assert!(rendered.contains(spelling), "missing: {spelling}\n{rendered}");
        }
        for rendered in [&csharp, &rust, &swift, &python] {
            assert!(rendered.contains("SOURCING_DERIVED_FROM"), "{rendered}");
            assert!(rendered.contains("SOURCING_VALIDATION"), "{rendered}");
        }
    }

    /// Two pads raising one line, and two pads minted one token. Both are refused rather than warned
    /// about, because neither fails visibly: the board builds, flashes and runs, and one of the two
    /// pads is simply never heard from.
    #[test]
    fn colliding_interrupt_bindings_are_refused() {
        let irq = |role: &str, line: i64, token: i64| StInterruptEmission {
            prefix: role.to_ascii_uppercase(),
            role: role.to_string(),
            token,
            line,
            line_mask: 1 << line,
            nvic_position: 7,
            exti_base: 0x4001_0400,
            pr_reg: 0x4001_0414,
            imr_reg: 0x4001_0400,
            rtsr_reg: 0x4001_0408,
            ftsr_reg: 0x4001_040C,
            port_idr_reg: 0,
            pin_mask: 0,
            port_rcc_en_reg: 0x4002_102C,
            port_rcc_en_mask: 0x4,
            syscfg_rcc_en_reg: 0x4002_1034,
            syscfg_rcc_en_mask: 0x1,
            exticr_reg: 0x4001_0014,
            exticr_mask: 0xF0,
            exticr_value: 0x20,
        };

        assert!(refuse_colliding_interrupts("b", &[irq("button", 13, 0)]).is_ok());
        assert!(refuse_colliding_interrupts("b", &[irq("button", 13, 0), irq("wake", 2, 1)]).is_ok());

        let error = refuse_colliding_interrupts("b", &[irq("button", 13, 0), irq("wake", 13, 1)])
            .expect_err("two pads competing for one line must be refused");
        assert!(error.contains("both claim line 13"), "{error}");

        let error = refuse_colliding_interrupts("b", &[irq("button", 13, 0), irq("wake", 2, 0)])
            .expect_err("two pads minted one token must be refused");
        assert!(error.contains("minted token 0"), "{error}");
    }

    const ZERO: &str = include_str!("../../../bsp/boards/arduino-zero/board.toml");

    fn board_text(text: &str) -> Result<BoardTable, String> {
        match parse(text)? {
            Strata::Board(board) => Ok(board),
            _ => Err("not a board table".to_owned()),
        }
    }

    /// The Zero's file with `section` in place of its own `[bootloader]`, which only
    /// `[csharp_interpreter]` follows.
    fn zero_with(section: &str) -> Result<BoardTable, String> {
        let (head, _) = ZERO
            .split_once("\n[bootloader]")
            .expect("the Zero states [bootloader], last in its file");
        board_text(&format!("{head}\n{section}"))
    }

    const SECTION: &str = "[bootloader]\nname = \"a bootloader\"\nbase = 0x0\nsize = 0x2000\nsource = \"s\"\n";

    #[test]
    fn the_zero_states_the_bootloader_its_product_ships() {
        let bootloader = board_text(ZERO).unwrap().bootloader.expect("the Zero states [bootloader]");
        assert_eq!(bootloader.name, "Arduino Zero Bootloader");
        assert_eq!((bootloader.base, bootloader.size), (0, 0x2000));
        assert_eq!(bootloader.reserved_ram, Some(vec![0x2000_7ffc]));
        assert_eq!(bootloader.reset_wait_ms, Some(500));
        assert_eq!(bootloader.interpreter, "bare");
        assert!(bootloader.source.contains("APP_START_ADDRESS"), "{}", bootloader.source);
    }

    /// Omitted and empty are two answers: a board without the section has stated nothing, and an
    /// empty `reserved_ram` states that the bootloader keeps nothing in SRAM.
    #[test]
    fn an_omitted_bootloader_and_an_empty_reserved_list_are_different_answers() {
        assert_eq!(zero_with("").unwrap().bootloader, None);
        let bare = zero_with(SECTION).unwrap().bootloader.unwrap();
        assert_eq!((bare.reserved_ram, bare.reset_wait_ms, bare.interpreter.as_str()), (None, None, ""));
        let empty = zero_with(&format!("{SECTION}reserved_ram = []\n")).unwrap().bootloader.unwrap();
        assert_eq!(empty.reserved_ram, Some(vec![]));
    }

    #[test]
    fn a_bootloader_record_that_cannot_be_checked_or_says_nothing_is_refused() {
        let cases = [
            (format!("{SECTION}{SECTION}"), "states [bootloader] once"),
            (SECTION.replace("source = \"s\"\n", ""), "SOURCE-CITED"),
            (SECTION.replace("name = \"a bootloader\"\n", ""), "states no name"),
            (SECTION.replace("base = 0x0\n", ""), "states no base"),
            (SECTION.replace("size = 0x2000", "size = 0"), "states no size"),
            (format!("{SECTION}interpreter = \"fast\"\n"), "interpreter layout 'fast'"),
            (format!("{SECTION}reserved_ram = [0x20007FFE]\n"), "not word-aligned"),
            (format!("{SECTION}reset_wait_ms = -1\n"), "negative time"),
            (format!("{SECTION}double_tap = 1\n"), "unexpected bootloader key 'double_tap'"),
        ];
        for (section, expected) in cases {
            let error = zero_with(&section).expect_err(expected);
            assert!(error.contains(expected), "{expected:?} in {error:?}");
        }
    }

    const PICO2_W: &str = include_str!("../../../bsp/boards/raspberrypi-pico-2-w/board.toml");

    /// The Pico 2 W's file with `section` in place of its own `[csharp_interpreter]`, which is its last.
    fn pico2_w_with(section: &str) -> Result<BoardTable, String> {
        let (head, _) = PICO2_W
            .split_once("\n[csharp_interpreter]")
            .expect("the Pico 2 W states [csharp_interpreter], last in its file");
        board_text(&format!("{head}\n{section}"))
    }

    const INTERPRETER: &str = "[csharp_interpreter]\noptimization = \"speed\"\n";

    #[test]
    fn the_pico_2_w_states_how_its_interpreter_firmware_is_built() {
        let record = board_text(PICO2_W).unwrap().interpreter.expect("the Pico 2 W states [csharp_interpreter]");
        assert_eq!(record.optimization, "speed");
        assert_eq!(pico2_w_with("").unwrap().interpreter, None);
        assert_eq!(pico2_w_with(&INTERPRETER.replace("speed", "size")).unwrap().interpreter.unwrap().optimization, "size");
    }

    /// A board may say how much of its flash the firmware keeps a deployed program in. The flash holds the
    /// firmware too, so a store as large as the flash is refused, and so is one that holds nothing.
    #[test]
    fn a_board_may_state_the_flash_its_firmware_keeps_a_program_in() {
        let stated = |bytes: &str| pico2_w_with(&format!("{INTERPRETER}program_store = {bytes}\n"));
        assert_eq!(pico2_w_with(INTERPRETER).unwrap().interpreter.unwrap().program_store, None);
        assert_eq!(stated("0x100000").unwrap().interpreter.unwrap().program_store, Some(0x10_0000));
        for (bytes, expected) in [
            ("0", "a program store of 0 bytes"),
            ("0x400000", "a program store of 4194304 bytes, and its flash holds 4194304 with the firmware in it"),
            ("\"1M\"", "unexpected csharp_interpreter key 'program_store'"),
        ] {
            let error = stated(bytes).expect_err(expected);
            assert!(error.contains(expected), "{expected:?} in {error:?}");
        }
    }

    #[test]
    fn an_interpreter_record_that_cannot_be_checked_or_says_nothing_is_refused() {
        let cases = [
            (format!("{INTERPRETER}{INTERPRETER}"), "states [csharp_interpreter] once"),
            (INTERPRETER.replace("optimization = \"speed\"\n", ""), "states no optimization"),
            (INTERPRETER.replace("\"speed\"", "\"fast\""), "optimization 'fast'"),
            (format!("{INTERPRETER}source = \"s\"\n"), "unexpected csharp_interpreter key 'source'"),
            (format!("{INTERPRETER}python = \"size\"\n"), "unexpected csharp_interpreter key 'python'"),
        ];
        for (section, expected) in cases {
            let error = pico2_w_with(&section).expect_err(expected);
            assert!(error.contains(expected), "{expected:?} in {error:?}");
        }
    }


    /// The Pico 2 W's file with `section` in place of its own `[stored_settings]`.
    fn pico2_w_settings_with(section: &str) -> Result<BoardTable, String> {
        let (head, rest) = PICO2_W
            .split_once("\n[stored_settings]")
            .expect("the Pico 2 W states [stored_settings]");
        let (_, interpreter) = rest
            .split_once("\n[csharp_interpreter]")
            .expect("[csharp_interpreter] follows [stored_settings] in the Pico 2 W's file");
        board_text(&format!("{head}\n{section}\n[csharp_interpreter]{interpreter}"))
    }

    const SETTINGS: &str = "[stored_settings]\nmemory = \"flash\"\noffset = 0x3FE000\nsize = 0x2000\nerase_unit = 0x1000\nslots = 2\nsource = \"s\"\n";

    #[test]
    fn the_pico_2_w_states_where_it_keeps_its_stored_settings() {
        let settings = board_text(PICO2_W).unwrap().stored_settings.expect("the Pico 2 W states [stored_settings]");
        assert_eq!(
            (settings.memory.as_str(), settings.offset, settings.size, settings.erase_unit, settings.slots),
            ("flash", 0x3F_E000, 0x2000, 0x1000, 2)
        );
        assert!(!settings.source.is_empty());
        assert_eq!(pico2_w_settings_with("").unwrap().stored_settings, None, "a board that states none keeps none");
        assert_eq!(pico2_w_settings_with(SETTINGS).unwrap().stored_settings.unwrap().offset, 0x3F_E000);
    }

    #[test]
    fn a_stored_settings_record_that_cannot_be_checked_or_says_nothing_is_refused() {
        let cases = [
            (format!("{SETTINGS}{SETTINGS}"), "states [stored_settings] once"),
            (SETTINGS.replace("source = \"s\"\n", ""), "SOURCE-CITED"),
            (SETTINGS.replace("memory = \"flash\"\n", ""), "states no memory"),
            (SETTINGS.replace("offset = 0x3FE000\n", ""), "states no offset"),
            (SETTINGS.replace("size = 0x2000\n", ""), "states no size"),
            (SETTINGS.replace("erase_unit = 0x1000\n", ""), "states no erase_unit"),
            (SETTINGS.replace("slots = 2", "slots = 1"), "at least two"),
            (SETTINGS.replace("size = 0x2000", "size = 0x3000"), "not its 2 slots of 0x1000"),
            (SETTINGS.replace("offset = 0x3FE000", "offset = 0x3FE800"), "not a whole number of erase units"),
            (SETTINGS.replace("offset = 0x3FE000", "offset = 0x3FF000"), "runs past the end of flash region 'flash'"),
            (SETTINGS.replace("\"flash\"", "\"sram\""), "no flash region named 'sram'"),
            (format!("{SETTINGS}page = 256\n"), "unexpected stored_settings key 'page'"),
        ];
        for (section, expected) in cases {
            let error = pico2_w_settings_with(&section).expect_err(expected);
            assert!(error.contains(expected), "{expected:?} in {error:?}");
        }
    }

    const REGION: &str = "[flash_region]\nmemory = \"flash\"\noffset = 0x3C0000\nsize = 0x3E000\nerase_unit = 0x1000\nsource = \"r\"\n";

    #[test]
    fn the_pico_2_w_states_where_it_keeps_its_flash_region() {
        let region = board_text(PICO2_W).unwrap().flash_region.expect("the Pico 2 W states [flash_region]");
        assert_eq!(
            (region.memory.as_str(), region.offset, region.size, region.erase_unit),
            ("flash", 0x3C_0000, 0x3_E000, 0x1000)
        );
        assert!(!region.source.is_empty());
        assert_eq!(pico2_w_settings_with(SETTINGS).unwrap().flash_region, None, "a board that states none keeps none");
        assert_eq!(pico2_w_settings_with(&format!("{SETTINGS}{REGION}")).unwrap().flash_region.unwrap().offset, 0x3C_0000);
    }

    #[test]
    fn a_flash_region_record_that_cannot_be_checked_or_says_nothing_is_refused() {
        let cases = [
            (format!("{REGION}{REGION}"), "states [flash_region] once"),
            (REGION.replace("source = \"r\"\n", ""), "SOURCE-CITED"),
            (REGION.replace("memory = \"flash\"\n", ""), "states no memory"),
            (REGION.replace("offset = 0x3C0000\n", ""), "states no offset"),
            (REGION.replace("size = 0x3E000\n", ""), "states no size"),
            (REGION.replace("erase_unit = 0x1000\n", ""), "states no erase_unit"),
            (REGION.replace("offset = 0x3C0000", "offset = 0x3C0800"), "not whole erase units of 0x1000"),
            (REGION.replace("size = 0x3E000", "size = 0x3E800"), "not whole erase units of 0x1000"),
            (REGION.replace("offset = 0x3C0000", "offset = 0x3D0000"), "runs past the end of flash region 'flash'"),
            (REGION.replace("offset = 0x3C0000", "offset = 0x3C1000"), "overlaps [stored_settings] at 0x3fe000"),
            (REGION.replace("\"flash\"", "\"sram\""), "no flash region named 'sram'"),
            (format!("{REGION}slots = 2\n"), "unexpected flash_region key 'slots'"),
        ];
        for (region, expected) in cases {
            let error = pico2_w_settings_with(&format!("{SETTINGS}{region}")).expect_err(expected);
            assert!(error.contains(expected), "{expected:?} in {error:?}");
        }
    }

    /// A board on a chip with flash of its own states no flash region, so its program store is held against the
    /// chip's flash: it has to be smaller, because the firmware is in there too. A board that states no flash region on a
    /// chip without flash has nothing to keep a store in.
    #[test]
    fn a_program_store_is_smaller_than_the_chips_own_flash() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let f7 = load_family(&repo, "stm32f7").expect("the stm32f7 family loads");
        let file = crate::boards::board_dir(&repo, "st-stm32f746g-disco").join("board.toml");
        let Strata::Board(table) = parse(&read(&file).expect("reads")).expect("parses") else {
            panic!("the F746 Discovery kit is a board")
        };
        let resolve = |store: i64| {
            let mut table = table.clone();
            table.interpreter = Some(InterpreterBuild { program_store: Some(store), ..InterpreterBuild::default() });
            resolve_board(&f7, table).map(|_| ())
        };
        assert_eq!(resolve(0xF_FFFF), Ok(()));
        let refused = resolve(0x10_0000).expect_err("a store as large as the flash");
        assert!(refused.contains("a program store of 1048576 bytes, and its flash holds 1048576 with the firmware in it"), "{refused}");

        let (c6, board) = devkitc_1();
        let mut table = board.board.clone();
        table.memory.clear();
        table.interpreter = Some(InterpreterBuild { program_store: Some(0x10_0000), ..InterpreterBuild::default() });
        let refused = resolve_board(&c6, table).map(|_| ()).expect_err("a store without a flash");
        assert!(refused.contains("a program store of 1048576 bytes, and neither the board nor its part states a flash"), "{refused}");
    }

    /// An ESP32-C6 board's GPIO row is two words, GPIO0 in bit 0 of each: the pads the part's package
    /// bonds, and the pads the board keeps from a program. On the DevKitC-1 those are the seven pads of
    /// the flash the chip boots from and the two USB pads that carry the link. A line that the board's module
    /// reserves is kept as well, with the second pad that the board wires to it. A kept pad that the package does not
    /// bond is refused, and so is a pin that is spelled as another chip's is, or in any way but one.
    #[test]
    fn an_esp32_c6_boards_gpio_row_is_the_pads_bonded_and_the_pads_kept() {
        let (c6, board) = devkitc_1();
        let words = bus_table(&c6, &board).expect("its bus table");
        // The chip has 31 lines, and GPIO14 has no pin in the QFN40 package.
        let bonded = 0x7FFF_FFFF & !(1 << 14);
        let kept = 0x7F00_0000 | 1 << 12 | 1 << 13;
        assert_eq!(words[4..9], [BUS_KIND_GPIO, 0, 2, bonded, kept]);

        let mut wrong = board.clone();
        wrong.board.devices.iter_mut().find(|device| device.name == "usb_dm").expect("the USB row").pin = String::from("GPIO14");
        let refused = bus_table(&c6, &wrong).expect_err("a kept pad that is not bonded");
        assert!(refused.contains("the board keeps GPIO14, which part 'esp32c6' does not bond"), "{refused}");

        for pin in ["PA12", "P0.12", "GP12", "PG12", "GPIO+12", "GPIO012"] {
            let mut wrong = board.clone();
            wrong.board.devices.iter_mut().find(|device| device.name == "usb_dm").expect("the USB row").pin = String::from(pin);
            let refused = bus_table(&c6, &wrong).expect_err("a pin of another chip's");
            assert!(refused.contains(&format!("'{pin}' is not a GPIO line, and the ESP32-C6 has GPIO0 to GPIO30")), "{refused}");
        }

        let mut module = board.clone();
        let line = |name: &str, pin: &str, reserved: bool| ControlPin {
            name: String::from(name),
            pin: String::from(pin),
            active: String::from("none"),
            reserved,
            ..ControlPin::default()
        };
        module.module_pins = vec![line("radio_select", "GPIO5", true), line("free", "GPIO6", false)];
        let words = bus_table(&c6, &module).expect("its bus table");
        assert_eq!(words[8], kept | 1 << 5, "the module's reserved line, and not its other one");
        module.module_pins[0].twin = String::from("GPIO7");
        let words = bus_table(&c6, &module).expect("its bus table");
        assert_eq!(words[8], kept | 1 << 5 | 1 << 7, "both pads of the reserved line");
    }

    /// A pin of the ESP32-C6 has one spelling, `GPIO0` to `GPIO30`, wherever a board names it: in the GPIO row, for a line
    /// that a bus or a program names by its number, for the pads of a UART, for a line that the board does not keep, for the
    /// second pad of one that it keeps, and for a line of a connector. Any other is refused, a line past the last one too,
    /// whose register would be behind those of the pads, and a second name for a pin that a bus has already.
    #[test]
    fn a_pin_of_the_esp32_c6_has_one_spelling_everywhere() {
        let (c6, board) = devkitc_1();
        let uart = |tx: &str| {
            let pin = |name: &str| PinRef { pin: String::from(name), pad: -1, soft: false };
            let binding = Binding {
                role: String::from("vcp"),
                kind: String::from("uart"),
                instance: String::from("uart0"),
                function: String::from("F0"),
                pins: vec![(String::from("tx"), pin(tx)), (String::from("rx"), pin("GPIO17"))],
                ..Binding::default()
            };
            resolve_uart_esp32c6(&c6, &board, &binding).map(|uart| uart.io_mux_tx)
        };
        assert_eq!(uart("GPIO16"), Ok(0x6009_0004 + 4 * 16), "the register of GPIO16's pad");
        assert_eq!(logical_pin("esp32c6", "b", "GPIO12"), Ok(12));
        for pin in ["GP12", "PG12", "GPIO+12", "GPIO012", "GPIO31"] {
            let line = logical_pin("esp32c6", "b", pin).expect_err("no line of the chip");
            assert!(line.contains(&format!("'{pin}'")), "{line}");
            let refused = uart(pin).expect_err("no pad of the chip");
            assert!(refused.contains(&format!("'{pin}' is not a GPIO line, and the ESP32-C6 has GPIO0 to GPIO30")), "{refused}");
        }

        let line = |pin: &str, twin: &str| ControlPin {
            name: String::from("led2"),
            pin: String::from(pin),
            twin: String::from(twin),
            active: String::from("none"),
            reserved: !twin.is_empty(),
            ..ControlPin::default()
        };
        let mut wrong = Vec::new();
        // The board's SDA is GPIO23.
        for pin in ["GP9", "PG9", "GPIO+9", "GPIO009", "PG23"] {
            let mut of_the_board = board.board.clone();
            of_the_board.devices.push(line(pin, ""));
            let mut second_pad = board.board.clone();
            second_pad.devices.push(line("GPIO10", pin));
            let mut of_a_connector = board.board.clone();
            of_a_connector.connectors.push(Connector {
                name: String::from("socket"),
                standard: String::from("mikrobus"),
                source: String::from("a test"),
                buses: Vec::new(),
                pins: vec![ConnectorPin { signal: String::from("int"), pin: String::from(pin) }],
            });
            for (place, table) in [("a line", of_the_board), ("a second pad", second_pad), ("a connector's line", of_a_connector)] {
                match resolve_board(&c6, table).map(|_| ()) {
                    Err(refused) if refused.contains(&format!("'{pin}' is not a GPIO line, and the ESP32-C6 has GPIO0 to GPIO30")) => {}
                    other => wrong.push(format!("{pin} as {place}: {other:?}")),
                }
            }
        }
        assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// A line that the board keeps is kept with the second pad that the board wires to it, in each family whose GPIO row is
    /// generated. A program could drive the two pads of any other line against each other, so such a line is refused where
    /// the family's GPIO driver knows no pairs of pads, and so is any second pad where no generated row keeps it.
    #[test]
    fn the_second_pad_of_a_line_is_kept_with_it_or_refused() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let table = |id: &str| {
            let Strata::Board(board) = parse(&read(&crate::boards::board_dir(&repo, id).join("board.toml")).expect("reads"))
                .expect("parses")
            else {
                panic!("{id} is a board")
            };
            board
        };
        let kept = |pin: &str, twin: &str| ControlPin {
            name: String::from("kept"),
            pin: String::from(pin),
            twin: String::from(twin),
            active: String::from("none"),
            reserved: true,
            ..ControlPin::default()
        };

        let rp2350 = load_family(&repo, "rp2350").expect("the rp2350 family loads");
        let mut pico = resolve_board(&rp2350, table("raspberrypi-pico-2")).expect("the Pico 2 resolves");
        let (bank0, bank1) = rp2350_reserved_masks(&pico).expect("its masks");
        pico.board.devices.push(kept("GP2", "GP40"));
        assert_eq!(rp2350_reserved_masks(&pico), Ok((bank0 | 1 << 2, bank1 | 1 << 8)), "GP2, and GP40 in the second bank");

        for (family, id) in [("stm32f7", "st-stm32f746g-disco"), ("stm32u5a5", "st-nucleo-u5a5zj-q")] {
            let set = load_family(&repo, family).expect("the family loads");
            let board = resolve_board(&set, table(id)).expect("the board resolves");
            let before = stm32_gpio_words(&set, &board).expect("its row");
            let mut of_the_board = board.clone();
            of_the_board.board.devices.push(kept("PB0", "PC1"));
            let mut of_its_module = board;
            of_its_module.module_pins.push(kept("PB0", "PC1"));
            for (whose, board) in [("its own line", of_the_board), ("its module's line", of_its_module)] {
                let words = stm32_gpio_words(&set, &board).expect("its row");
                assert_eq!((words[1], words[2]), (before[1] | 1 << 16, before[2] | 1 << (16 + 1)), "{id}: PB0 and PC1 of {whose}");
            }
        }

        for (family, id, keeps) in [
            ("esp32c6", "espressif-esp32-c6-devkitc-1", false),
            ("stm32f7", "st-stm32f746g-disco", false),
            ("stm32u5a5", "st-nucleo-u5a5zj-q", false),
            ("samd21", "microchip-sam-d21-xplained-pro", true),
            ("nrf52833", "bbc-micro-bit-v2", true),
            ("rp2040", "adafruit-feather-rp2040-adalogger", true),
        ] {
            let set = load_family(&repo, family).expect("the family loads");
            for reserved in [Some(false), Some(true).filter(|_| keeps)].into_iter().flatten() {
                let mut board = table(id);
                let device = board.devices.iter_mut().find(|device| !device.pin.is_empty() && !device.input_only);
                let device = device.expect("a pin-wired row");
                device.reserved = reserved;
                device.twin = device.pin.clone();
                let refused = resolve_board(&set, board).map(|_| ()).expect_err("a second pad that no driver knows");
                assert!(refused.contains(&format!("the {family} family's GPIO driver knows no pairs of pads")), "{id}: {refused}");
            }
        }
    }

    /// The ESP32-C6's family and its one board, the ESP32-C6-DevKitC-1.
    fn devkitc_1() -> (FamilySet, ResolvedBoard) {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let c6 = load_family(&repo, "esp32c6").expect("the esp32c6 family loads");
        let file = crate::boards::board_dir(&repo, "espressif-esp32-c6-devkitc-1").join("board.toml");
        let Strata::Board(table) = parse(&read(&file).expect("reads")).expect("parses") else {
            panic!("the DevKitC-1 is a board")
        };
        let board = resolve_board(&c6, table).expect("the DevKitC-1 resolves");
        (c6, board)
    }

    /// An ESP32-C6 board's I2C row is its driver's binding, in the order of its constructor: the controller,
    /// the two registers of its clocks and its reset, and the GPIO lines of SDA and SCL. The DevKitC-1's bus 0
    /// is on GPIO23 and GPIO22. A line that the pin map joins to the other signal is refused, and so is a
    /// crystal of another rate than the one whose cycles the driver counts.
    #[test]
    fn an_esp32_c6_boards_i2c_row_is_its_drivers_binding() {
        let (c6, board) = devkitc_1();
        let words = bus_table(&c6, &board).expect("its bus table");
        assert_eq!(words[9..17], [BUS_KIND_I2C, 0, 5, 0x6000_4000, 0x6009_6020, 0x6009_6024, 23, 22]);

        let mut swapped = board.clone();
        let i2c = swapped.bindings.iter_mut().find(|binding| binding.role == "i2c0").expect("the I2C binding");
        for (signal, pin) in &mut i2c.pins {
            pin.pin = String::from(if signal == "sda" { "GPIO22" } else { "GPIO23" });
        }
        let refused = bus_table(&c6, &swapped).expect_err("the two lines the other way round");
        assert!(refused.contains("routes GPIO22 to pin-map signal scl, expected sda"), "{refused}");

        let mut slower = board;
        for plan in &mut slower.board.plans {
            for (_, hz) in &mut plan.rates {
                *hz = 26_000_000;
            }
        }
        let refused = bus_table(&c6, &slower).expect_err("a crystal of 26 MHz");
        assert!(refused.contains("runs from a crystal of 26000000 Hz, and the I2C driver counts in cycles of 40 MHz"), "{refused}");
    }

    /// An ESP32-C6 board's SPI row is its driver's binding, in the order of its constructor: the controller,
    /// the two registers of its clocks and its reset, the GPIO lines of SCK, MOSI and MISO, the rate that the
    /// driver divides, and the bus's chip selects, counted and then listed. The DevKitC-1's bus is the block
    /// that the chip calls SPI2, on GPIO21, GPIO19 and GPIO20, with GPIO18 as its one chip select. Its slowest
    /// clock is the crystal's divided by 16 times 64, and its fastest the crystal's own.
    #[test]
    fn an_esp32_c6_boards_spi_row_is_its_drivers_binding() {
        let (c6, board) = devkitc_1();
        let words = bus_table(&c6, &board).expect("its bus table");
        assert_eq!(words[3], 3, "the GPIO controller, one I2C bus and one SPI bus");
        assert_eq!(
            words[17..],
            [BUS_KIND_SPI, 2, 9, 0x6008_1000, 0x6009_60C0, 0x6009_60C4, 21, 19, 20, 40_000_000, 1, 18]
        );
        let facts = target_board_facts(&c6, &board).expect("its facts");
        let [bus] = &facts.spi[..] else { panic!("one SPI bus: {} are listed", facts.spi.len()) };
        assert_eq!((bus.number, bus.sck, bus.mosi, bus.miso), (2, Some(21), Some(19), Some(20)));
        assert_eq!((&bus.selects[..], bus.min_hz, bus.max_hz), (&[18][..], 39_062, 40_000_000));

        let mut swapped = board;
        let spi = swapped.bindings.iter_mut().find(|binding| binding.role == "spi2").expect("the SPI binding");
        for (signal, pin) in &mut spi.pins {
            match signal.as_str() {
                "mosi" => pin.pin = String::from("GPIO20"),
                "miso" => pin.pin = String::from("GPIO19"),
                _ => {}
            }
        }
        let refused = bus_table(&c6, &swapped).expect_err("the two data lines the other way round");
        assert!(refused.contains("routes GPIO20 to pin-map signal miso, expected mosi"), "{refused}");
    }

    /// The NUCLEO-U5A5ZJ-Q holds PC13, its user button, to input, so its GPIO row has a second half, one
    /// word a port, whose one bit is PC13's; the STM32F746G-DISCO holds no pad, and its row is one word a
    /// port. A device row held to input must be a line a program may open, on a pad the package bonds and
    /// the board does not keep, and on an STM32 family, whose row alone carries the second half: any
    /// other is refused.
    #[test]
    fn a_pad_held_to_input_is_the_second_half_of_an_stm32_boards_gpio_row() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let table = |id: &str| {
            let Strata::Board(board) = parse(&read(&crate::boards::board_dir(&repo, id).join("board.toml")).expect("reads"))
                .expect("parses")
            else {
                panic!("{id} is a board")
            };
            board
        };
        let u5a5 = load_family(&repo, "stm32u5a5").expect("the stm32u5a5 family loads");
        let nucleo = resolve_board(&u5a5, table("st-nucleo-u5a5zj-q")).expect("the NUCLEO-U5A5ZJ-Q resolves");
        let words = stm32_gpio_words(&u5a5, &nucleo).expect("its row");
        assert_eq!(words.len(), 20, "ports A to J, then a word a port of the pads held to input");
        assert_eq!(words[10..], [0, 0, 1 << 13, 0, 0, 0, 0, 0, 0, 0], "PC13 alone is held to input");
        let f7 = load_family(&repo, "stm32f7").expect("the stm32f7 family loads");
        let disco = resolve_board(&f7, table("st-stm32f746g-disco")).expect("the STM32F746G-DISCO resolves");
        assert_eq!(stm32_gpio_words(&f7, &disco).expect("its row").len(), 11, "ports A to K, and no second half");

        let holding = |name: &str, change: &dyn Fn(&mut ControlPin)| {
            let mut board = table("st-nucleo-u5a5zj-q");
            let device = board.devices.iter_mut().find(|device| device.name == name).expect("the device row");
            change(device);
            board
        };
        let reserved = resolve_board(&u5a5, holding("swdio", &|device| device.input_only = true)).expect_err("a kept line");
        assert!(reserved.contains("device 'swdio' is input-only, which only a pin-wired line"), "{reserved}");
        let unwired = resolve_board(
            &u5a5,
            holding("button0", &|device| {
                device.pin = String::new();
                device.input_only = true;
            }),
        )
        .expect_err("a row wired to no pin");
        assert!(unwired.contains("device 'button0' is input-only, which only a pin-wired line"), "{unwired}");
        let rp2350 = load_family(&repo, "rp2350").expect("the rp2350 family loads");
        let mut pico = table("raspberrypi-pico-2");
        let led = pico.devices.iter_mut().find(|device| !device.pin.is_empty() && !device.reserved).expect("a pin-wired row");
        led.input_only = true;
        let family = resolve_board(&rp2350, pico).expect_err("a family whose row states no input-only pads");
        assert!(family.contains("the rp2350 family's GPIO row states no input-only pads"), "{family}");

        let row_with = |pin: &str| {
            let mut board = nucleo.clone();
            let device = board.board.devices.iter_mut().find(|device| device.name == "button0").expect("the button's row");
            device.pin = String::from(pin);
            stm32_gpio_words(&u5a5, &board).expect_err("refused")
        };
        let absent = row_with("PB12");
        assert!(absent.contains("holds PB12 to input, which part 'stm32u5a5zjt6q' does not bond"), "{absent}");
        let kept = row_with("PA9");
        assert!(kept.contains("holds PA9 to input and keeps it"), "{kept}");
    }
}

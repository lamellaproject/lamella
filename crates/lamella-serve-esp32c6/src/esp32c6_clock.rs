//! The clock of the ESP32-C6 firmwares: 160 MHz, the most that the chip's processor does.
//!
//! The boot ROM starts an image on the crystal, at 40 MHz (ESP32-C6 Technical Reference Manual, version 1.2,
//! section 8.2.4.1), and leaves the rest to the image. [`raise`] does it before the firmware's own code
//! runs, in this order:
//! 1. **The core voltage.** The faster processor needs more of it: how much, the chip's maker has measured on
//!    each chip and burnt into its eFuses.
//! 2. **The PLL is set up** and calibrates itself. The ROM has started it for the USB port already, but with a
//!    setting of its own.
//! 3. **The PLL is measured** against the crystal. If it does not run at its rate, the chip stays on the crystal,
//!    slower but right.
//! 4. **The processor's divider** for the PLL. A program that ran before may have left it at a slower rate.
//! 5. **The flash's divider.** The flash hangs on the same clock as the processor. The divider that it has for
//!    the PLL after a reset gives its controller 120 MHz, which needs a calibration, so it is set to give 80 MHz.
//! 6. **The switch** of the processor, the buses and the flash from the crystal to the PLL. The buses keep their
//!    40 MHz, by a divider of their own.
//!
//! Steps 5 and 6 change the clock of the flash that the firmware runs from. So the code that takes them lies in
//! RAM and waits there until both have taken effect.
//!
//! **After a reset over USB the chip can be on the PLL already.** Such a reset keeps nearly every clock setting of
//! the program before it, but it gives the flash's divider its reset value back. [`raise`] then begins with that
//! divider, and leaves out step 2, because the processor is running from the PLL. If the PLL fails its
//! measurement, the chip goes back to the crystal.
//!
//! **A reset between any two steps leaves a chip that starts.** More voltage does no harm at 40 MHz, and the
//! dividers have no effect before the switch. A power-on begins at the crystal.
//!
//! The timers of the chip that the firmware reads count the crystal, so their rates stay as they are.
//!
//! A firmware binary includes this file with `#[path]`, beside `esp32c6_memory.rs`, at its crate root.

use crate::esp32c6_memory::Registers;

/// `EFUSE_RD_MAC_SPI_SYS_2_REG`: in bits 4:0 the core voltage's setting that was measured for this chip.
pub const EFUSE_VOLTAGE: usize = 0x600B_084C;
/// `EFUSE_RD_MAC_SPI_SYS_3_REG`: the version of that block of eFuses, major in bits 31:30, minor in bits 29:27.
pub const EFUSE_VERSION: usize = 0x600B_0850;
/// `PMU_HP_ACTIVE_HP_REGULATOR0_REG` (Register 12.9): the regulator of the core voltage, whose setting is in
/// bits 31:27.
pub const PMU_REGULATOR: usize = 0x600B_0028;
/// In [`PMU_REGULATOR`]: the regulator takes that setting.
const TAKES_IT: u32 = 1 << 14;
/// `PCR_MSPI_CLK_CONF_REG`: in bits 15:8 the flash controller's divider for the PLL, less 1.
pub const PCR_MSPI_CLK_CONF: usize = 0x6009_601C;
/// That field with the divider of 6: 480 MHz to 80 MHz.
pub const FLASH_BY_6: u32 = 5 << 8;
/// `PCR_SYSCLK_CONF_REG`: in bits 17:16 the source of the clock that the processor, the buses and the flash
/// have (Table 8.2-1).
pub const PCR_SYSCLK_CONF: usize = 0x6009_6110;
/// The bits of that field.
const SOURCE: u32 = 3 << 16;
/// That field with the crystal.
pub const FROM_THE_CRYSTAL: u32 = 0;
/// That field with the PLL.
pub const FROM_THE_PLL: u32 = 1 << 16;
/// `PCR_CPU_FREQ_CONF_REG`: in bits 15:8 the processor's divider for the PLL, less 1, over the 160 MHz that the PLL
/// gives it, and in bit 16 a rate of 120 MHz in its place.
pub const PCR_CPU_FREQ_CONF: usize = 0x6009_6118;
/// `PCR_SYSTIMER_CONF_REG`: the clock of the system timer's registers (bit 0) and its reset (bit 1).
pub const PCR_SYSTIMER_CONF: usize = 0x6009_6054;
/// `PCR_SYSTIMER_FUNC_CLK_CONF_REG`: what the system timer counts, the crystal or an oscillator (bit 20), and
/// whether it has that clock (bit 22).
pub const PCR_SYSTIMER_CLK_CONF: usize = 0x6009_6058;
/// `PCR_TIMERGROUP0_CONF_REG`: the clock of timer group 0's registers (bit 0) and its reset (bit 1).
pub const PCR_TIMERGROUP0_CONF: usize = 0x6009_603C;
/// `PCR_TIMERGROUP0_TIMER_CLK_CONF_REG` (Register 8.15): what timer 0 of timer group 0 counts, in bits 21:20.
pub const PCR_TIMER_CLK_CONF: usize = 0x6009_6040;
/// The PLL's 80 MHz, and the timer's clock on (bit 22).
const COUNT_THE_PLL: u32 = 1 << 22 | 1 << 20;
/// `TIMG_T0CONFIG_REG` of timer group 0 (chapter 14).
pub const TIMG_T0CONFIG: usize = 0x6000_8000;
/// The timer counts up (bit 30), every second cycle of its clock (bits 28:13), once it is on (bit 31).
const UP_BY_2: u32 = 1 << 30 | 2 << 13;
/// `TIMG_T0_DIVCNT_RST`: the divider takes the new setting.
const TAKE_THE_DIVIDER: u32 = 1 << 12;
/// `TIMG_T0_EN`.
pub const COUNTS: u32 = 1 << 31;
/// `TIMG_T0LO_REG`: the low half of the count, as the last write to [`TIMG_T0UPDATE`] found it.
pub const TIMG_T0LO: usize = 0x6000_8004;
/// `TIMG_T0UPDATE_REG`: a write asks for the count, and bit 31 falls once it is there. The timer has a clock of
/// its own, so that takes a moment.
pub const TIMG_T0UPDATE: usize = 0x6000_800C;
/// `SYSTIMER_CONF_REG`: whether unit 0 counts (bit 30), and whether it stops with the processor (bit 28).
pub const SYSTIMER_CONF: usize = 0x6000_A000;
/// `SYSTIMER_UNIT0_OP_REG`: bit 30 takes the count of the system timer, and bit 29 says that it is there.
pub const SYSTIMER_OP: usize = 0x6000_A004;
/// `SYSTIMER_UNIT0_VALUE_LO_REG`: the low half of the count that was taken, 16 for each microsecond of the
/// crystal's.
pub const SYSTIMER_LO: usize = 0x6000_A044;

/// `PMU_HP_ACTIVE_ICG_MODEM_REG`: in bits 31:30 the set of clock gates that is open in the modem's part of the chip
/// while the processor runs. The analog bus lies in that part.
pub const PMU_GATES: usize = 0x600B_000C;
/// `MODEM_SYSCON_CLK_CONF_POWER_ST_REG`: in bits 31:28 the sets of gates in which the modem's registers have a clock.
pub const MODEM_SYSCON_GATES: usize = 0x600A_980C;
/// `MODEM_LPCON_CLK_CONF_POWER_ST_REG`: the same for the analog bus (bits 27:24) and the bus before it (bits 31:28).
pub const MODEM_LPCON_GATES: usize = 0x600A_F020;
/// `PMU_IMM_MODEM_ICG_REG`: bit 31 makes the set of gates take effect.
pub const PMU_TAKE_THE_SET: usize = 0x600B_00DC;
/// `PMU_IMM_SLEEP_SYSCLK_REG`: bit 28 makes the gates take effect.
pub const PMU_TAKE_THE_GATES: usize = 0x600B_00D0;
/// `MODEM_LPCON_CLK_CONF_REG`: in bit 2 the clock of the analog bus.
pub const MODEM_LPCON_CLK_CONF: usize = 0x600A_F018;
/// `MODEM_LPCON_I2C_MST_CLK_CONF_REG`: bit 0 gives the analog bus the PLL's 160 MHz.
pub const MODEM_LPCON_BUS_CLOCK: usize = 0x600A_F010;
/// `I2C_ANA_MST_I2C0_CTRL_REG`, with the other master's register behind it. A write starts an access to a register
/// behind the analog bus: its block in bits 7:0, its number in bits 15:8, a byte to write in bits 23:16 with
/// bit 24. Bit 25 is set until the access is over, and bits 23:16 then hold what was read.
pub const ANALOG_BUS: usize = 0x600A_F800;
/// `I2C_ANA_MST_ANA_CONF1_REG`: a bit that is clear lets the bus read the block that the bit stands for.
pub const ANALOG_BUS_READS: usize = 0x600A_F81C;
/// `I2C_ANA_MST_ANA_CONF2_REG`: a bit that is set gives the block that the bit stands for to the first master.
pub const ANALOG_BUS_MASTERS: usize = 0x600A_F820;
/// `I2C_ANA_MST_ANA_CONF0_REG`: the PLL's calibration held off (bit 2) or let run (bit 3), and over (bit 24).
pub const PLL_CALIBRATION: usize = 0x600A_F818;
/// `PMU_IMM_HP_CK_POWER_REG`: writes power the PLL and its place on the analog bus (bits 30:28), and open its clock
/// (bit 25).
pub const PMU_PLL_POWER: usize = 0x600B_00CC;

/// A block of registers behind the analog bus: its address there, its bit in [`ANALOG_BUS_MASTERS`] and its bit
/// in [`ANALOG_BUS_READS`].
struct Block {
    address: u32,
    master: u32,
    reads: u32,
}
/// The PLL, `I2C_BBPLL`.
const PLL: Block = Block { address: 0x66, master: 1 << 9, reads: 1 << 7 };
/// The regulators of the voltages, `I2C_DIG_REG`.
const REGULATORS: Block = Block { address: 0x6D, master: 1 << 12, reads: 1 << 10 };
/// The PLL's settings for 480 MHz from a crystal of 40: a register, the bits of it that stay, and the others.
const PLL_AT_480: [(u32, u32, u32); 5] = [(2, 0, 0x50), (3, 0, 0x08), (5, 0x88, 0), (6, 0, 0x73), (9, 0xFC, 0x02)];

/// The setting of the core voltage for 160 MHz, from the eFuses: `voltage` is [`EFUSE_VOLTAGE`]'s word and `version`
/// is [`EFUSE_VERSION`]'s. The measured setting stands there from version 0.3 of the block on, and the switch wants
/// two steps more than that. A chip without one gets a setting that does for every chip.
pub fn voltage(voltage: u32, version: u32) -> u32 {
    const DOES_FOR_EVERY_CHIP: u32 = 25;
    let (major, minor) = (version >> 30, version >> 27 & 7);
    match voltage & 0x1F {
        measured if measured != 0 && (major > 0 || minor >= 3) => (measured + 2).min(0x1F),
        _ => DOES_FOR_EVERY_CHIP,
    }
}

/// Sets bits of the register at `address`, and clears others first.
fn change(chip: &mut impl Registers, address: usize, clear: u32, set: u32) {
    let found = chip.read(address);
    chip.write(address, found & !clear | set);
}

/// Gives the two timers that measure their clocks, whatever the program before this one left: a reset over USB
/// keeps those settings.
fn start_the_timers(chip: &mut impl Registers) {
    change(chip, PCR_SYSTIMER_CONF, 1 << 1, 1);
    change(chip, PCR_SYSTIMER_CLK_CONF, 1 << 20, 1 << 22);
    change(chip, SYSTIMER_CONF, 1 << 28, 1 << 30);
    change(chip, PCR_TIMERGROUP0_CONF, 1 << 1, 1);
}

/// The system timer's count, or none if the timer does not give one.
fn crystal(chip: &mut impl Registers) -> Option<u32> {
    chip.write(SYSTIMER_OP, 1 << 30);
    (0..1_000).any(|_| chip.read(SYSTIMER_OP) & 1 << 29 != 0).then(|| chip.read(SYSTIMER_LO))
}

/// Waits for `microseconds` of the crystal's time, or for as long as a system timer that stands still allows.
fn wait(chip: &mut impl Registers, microseconds: u32) {
    let Some(began) = crystal(chip) else { return };
    for _ in 0..200_000 {
        if crystal(chip).is_none_or(|now| now.wrapping_sub(began) >= 16 * microseconds) {
            break;
        }
    }
}

/// What [`raise`] needs of the chip beside its registers.
pub trait Chip: Registers {
    /// Sets the flash's divider for the PLL to 6, then chooses `source`, [`FROM_THE_CRYSTAL`] or [`FROM_THE_PLL`],
    /// from RAM.
    fn switch(&mut self, source: u32);
}

/// Opens the clock gates in front of the analog bus and gives the bus its clock: until then its registers read 0
/// and take nothing. The clock is the PLL's, so the PLL gets its power first. On its slower clock the bus stops for
/// good when the accesses follow each other as fast as they do here.
fn open_the_analog_bus(chip: &mut impl Registers) {
    change(chip, PMU_PLL_POWER, 0, 7 << 28);
    change(chip, PMU_PLL_POWER, 0, 1 << 25);
    change(chip, PMU_GATES, 3 << 30, 2 << 30);
    change(chip, MODEM_SYSCON_GATES, 15 << 28, 1 << 2 << 28);
    change(chip, MODEM_LPCON_GATES, 0xFF << 24, 1 << 2 << 28 | 1 << 2 << 24);
    change(chip, PMU_TAKE_THE_SET, 0, 1 << 31);
    change(chip, PMU_TAKE_THE_GATES, 0, 1 << 28);
    change(chip, MODEM_LPCON_BUS_CLOCK, 0, 1);
    change(chip, MODEM_LPCON_CLK_CONF, 0, 1 << 2);
}

/// Writes `put` into a register behind the analog bus, all of it but the bits in `keep`.
fn set_analog(chip: &mut impl Registers, block: &Block, register: u32, keep: u32, put: u32) {
    let first = chip.read(ANALOG_BUS_MASTERS) & block.master != 0;
    let bus = if first { ANALOG_BUS } else { ANALOG_BUS + 4 };
    chip.write(ANALOG_BUS_READS, 0x00FF_FFFF & !block.reads);
    let over = |chip: &mut _| (0..10_000).any(|_| Registers::read(chip, bus) & 1 << 25 == 0);
    over(chip);
    let at = block.address | register << 8;
    chip.write(bus, at);
    over(chip);
    let found = chip.read(bus) >> 16 & 0xFF;
    chip.write(bus, at | 1 << 24 | (found & keep | put) << 16);
    over(chip);
}

/// Sets the PLL up for 480 MHz and lets it calibrate itself, with the analog bus open.
fn set_up_the_pll(chip: &mut impl Registers) {
    change(chip, PLL_CALIBRATION, 1 << 2, 0);
    change(chip, PLL_CALIBRATION, 0, 1 << 3);
    for (register, keep, put) in PLL_AT_480 {
        set_analog(chip, &PLL, register, keep, put);
    }
    let _ = (0..100_000).any(|_| chip.read(PLL_CALIBRATION) & 1 << 24 != 0);
    wait(chip, 10);
    change(chip, PLL_CALIBRATION, 1 << 3, 0);
    change(chip, PLL_CALIBRATION, 0, 1 << 2);
}

/// Whether the PLL runs at its 480 MHz, within 2 in 100: its 80 MHz output is counted by timer 0 of timer group
/// 0 for ten milliseconds of the crystal's. This code comes from the flash, and between the first two counts it
/// may have to wait for it. Against ten milliseconds that does not matter. The timer gets its settings back.
fn the_pll_runs(chip: &mut impl Registers) -> bool {
    const LONG_ENOUGH: u32 = 16 * 10_000;
    fn both(chip: &mut impl Registers) -> Option<(u32, u32)> {
        let crystal = crystal(chip)?;
        chip.write(TIMG_T0UPDATE, 1 << 31);
        (0..1_000).any(|_| chip.read(TIMG_T0UPDATE) & 1 << 31 == 0).then(|| (crystal, chip.read(TIMG_T0LO)))
    }
    fn counted(chip: &mut impl Registers) -> Option<(u32, u32)> {
        let began = both(chip)?;
        for _ in 0..200_000 {
            let now = both(chip)?;
            let passed = (now.0.wrapping_sub(began.0), now.1.wrapping_sub(began.1));
            if passed.0 >= LONG_ENOUGH {
                return Some(passed);
            }
        }
        None
    }
    let (source, config) = (chip.read(PCR_TIMER_CLK_CONF), chip.read(TIMG_T0CONFIG));
    chip.write(PCR_TIMER_CLK_CONF, source & !(3 << 20) | COUNT_THE_PLL);
    chip.write(TIMG_T0CONFIG, UP_BY_2 | TAKE_THE_DIVIDER);
    chip.write(TIMG_T0CONFIG, UP_BY_2 | COUNTS);
    let counted = counted(chip);
    chip.write(TIMG_T0CONFIG, config & !COUNTS | TAKE_THE_DIVIDER);
    chip.write(TIMG_T0CONFIG, config);
    chip.write(PCR_TIMER_CLK_CONF, source);
    counted.is_some_and(|(crystal, pll)| {
        // The system timer counts 16 for each microsecond, and timer 0 half of the 80.
        let expected = u64::from(crystal) * 40 / 16;
        u64::from(pll).abs_diff(expected) * 100 <= expected * 2
    })
}

/// Puts the processor on the PLL, at 160 MHz. Returns whether it did: the PLL has to run for that.
pub fn raise(chip: &mut impl Chip) -> bool {
    let on_the_pll = chip.read(PCR_SYSCLK_CONF) & SOURCE == FROM_THE_PLL;
    if on_the_pll {
        chip.switch(FROM_THE_PLL);
    }
    start_the_timers(chip);
    let bus = chip.read(MODEM_LPCON_CLK_CONF);
    open_the_analog_bus(chip);
    // `I2C_DIG_REG_ENIF_DIG_DREG`: the regulator of the core voltage is set by the PMU's register.
    set_analog(chip, &REGULATORS, 7, 0x7F, 0x80);
    let setting = voltage(chip.read(EFUSE_VOLTAGE), chip.read(EFUSE_VERSION));
    change(chip, PMU_REGULATOR, 0x1F << 27, setting << 27 | TAKES_IT);
    wait(chip, 100);
    if !on_the_pll {
        set_up_the_pll(chip);
    }
    chip.write(MODEM_LPCON_CLK_CONF, bus);
    let runs = the_pll_runs(chip);
    change(chip, PCR_CPU_FREQ_CONF, 0x1FF << 8, 0);
    chip.switch(if runs { FROM_THE_PLL } else { FROM_THE_CRYSTAL });
    runs
}

#[cfg(target_os = "none")]
core::arch::global_asm!(
    ".pushsection .data.lamella_esp32c6_switch_clock, \"aw\", @progbits",
    ".balign 4",
    ".global lamella_esp32c6_switch_clock",
    "lamella_esp32c6_switch_clock:",
    "  li t1, 4000",
    "1:",
    "  addi t1, t1, -1",
    "  bnez t1, 1b",
    "  li t0, {flash}",
    "  lw t1, 0(t0)",
    "  li t2, ~0xFF00",
    "  and t1, t1, t2",
    "  li t2, {by_6}",
    "  or t1, t1, t2",
    "  sw t1, 0(t0)",
    "  lw t1, 0(t0)",
    "  li t0, {source}",
    "  lw t1, 0(t0)",
    "  li t2, ~0x30000",
    "  and t1, t1, t2",
    "  or t1, t1, a0",
    "  sw t1, 0(t0)",
    "  lw t1, 0(t0)",
    "  li t1, 4000",
    "2:",
    "  addi t1, t1, -1",
    "  bnez t1, 2b",
    "  ret",
    ".popsection",
    flash = const PCR_MSPI_CLK_CONF,
    by_6 = const FLASH_BY_6,
    source = const PCR_SYSCLK_CONF,
);

#[cfg(target_os = "none")]
impl Chip for crate::esp32c6_memory::Mmio {
    fn switch(&mut self, source: u32) {
        unsafe extern "C" {
            fn lamella_esp32c6_switch_clock(source: u32);
        }
        // SAFETY: the routine uses its argument, three registers that a call may use and no stack, and lies in RAM,
        // where `_start` has copied it. The fence makes the processor fetch what was copied. No interrupt is on, so
        // nothing fetches from the flash while its clock changes.
        unsafe {
            core::arch::asm!("fence.i", options(nostack, preserves_flags));
            lamella_esp32c6_switch_clock(source);
        }
    }
}

/// [`raise`] for this chip. `_start` calls it once `.data` and `.bss` are in place, before the firmware's own code.
#[cfg(target_os = "none")]
#[unsafe(no_mangle)]
extern "C" fn lamella_esp32c6_raise_clock() {
    let _ = raise(&mut crate::esp32c6_memory::Mmio);
}

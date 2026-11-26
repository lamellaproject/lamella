//! The chip over a real gSPI bus whose wire records what reaches it: a power-off lowers the module's
//! power line, and the attach after it powers the module from off, wherever the attach before it had
//! got to.

use super::*;

/// One operation that reached the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Line {
    /// The module's power-enable line driven high or low.
    Power(bool),
    /// The interface-mode strap held or released.
    Strap(bool),
    /// A frame clocked.
    Frame,
}

/// A wire that records every operation and answers every frame with zeros.
#[derive(Default)]
struct Recording {
    lines: Vec<Line>,
}

impl GspiWire for Recording {
    fn set_power(&mut self, on: bool) {
        self.lines.push(Line::Power(on));
    }

    fn strap(&mut self, hold: bool) {
        self.lines.push(Line::Strap(hold));
    }

    fn frame(&mut self, _cmd: [u8; 4], _tx: &[u8], rx: &mut [u8]) -> Result<(), Refusal> {
        self.lines.push(Line::Frame);
        rx.fill(0);
        Ok(())
    }

    fn irq_asserted(&mut self) -> bool {
        false
    }
}

type RecordedChip = Chip<'static, Gspi<Recording>>;

/// What has reached the chip's wire.
fn lines(chip: &RecordedChip) -> &[Line] {
    &chip.bus().expect("the bus is present outside a power-off").wire().lines
}

/// Past one of the gSPI attach's two waits: its hold with the power low and its settle after power-on,
/// each 50 ms by the driver's own timing (`POWER_OFF_HOLD_US` and `POWER_ON_SETTLE_US` in
/// `lamella-wifi-cyw4343x`'s `gspi` module), which this test follows rather than sets.
const PAST_A_HOLD_US: Micros = 60_000;

/// **A POWER-OFF PART WAY THROUGH AN ATTACH**: a program that ends while the radio it asked for is
/// still being powered leaves the bus between the attach's steps. The power-off lowers the power
/// line, and the next attach starts from power-up -- the strap held and the power low, a hold, then
/// the power high -- rather than going on from where the last one was, which would clock frames into
/// a module that has no power.
#[test]
fn a_power_off_part_way_through_an_attach_lowers_the_power_line_and_the_next_attach_starts_from_power_up() {
    let mut chip = RecordedChip::new(Gspi::new(Recording::default()));
    let mut clock = TestClock { now: 0 };
    assert!(chip.attach());
    chip.poll(&mut clock);
    assert_eq!(lines(&chip), [Line::Strap(true), Line::Power(false)], "the attach holds the strap and the power low");
    clock.now += PAST_A_HOLD_US;
    chip.poll(&mut clock);
    assert_eq!(lines(&chip).last(), Some(&Line::Power(true)), "then powers the module, and waits for it to settle");

    chip.power_off();
    assert_eq!(lines(&chip).last(), Some(&Line::Power(false)), "the power-off lowers the power line");

    assert!(chip.attach(), "the driver takes a fresh attach");
    let from = lines(&chip).len();
    chip.poll(&mut clock);
    assert_eq!(&lines(&chip)[from..], [Line::Strap(true), Line::Power(false)], "the next attach starts from power-up");
    clock.now += PAST_A_HOLD_US;
    chip.poll(&mut clock);
    assert_eq!(&lines(&chip)[from..], [Line::Strap(true), Line::Power(false), Line::Power(true)]);
    assert!(!lines(&chip)[from..].contains(&Line::Frame), "no frame reaches a module that has no power");
}

/// A chip that never started is powered off without a frame: the power line is lowered, and the next
/// attach starts from power-up as the first one would have.
#[test]
fn a_chip_that_never_started_is_powered_off_without_a_frame() {
    let mut chip = RecordedChip::new(Gspi::new(Recording::default()));
    let mut clock = TestClock { now: 0 };
    chip.power_off();
    assert_eq!(lines(&chip), [Line::Power(false)]);
    assert!(chip.attach());
    chip.poll(&mut clock);
    assert_eq!(lines(&chip), [Line::Power(false), Line::Strap(true), Line::Power(false)]);
}

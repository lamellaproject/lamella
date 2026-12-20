//! The TAP controller's sixteen states and the transitions TMS selects between them.

/// A state of the TAP controller, as IHI 0031G (ADIv5.2), B3.2.3, Figure B3-2 draws the controller
/// after IEEE Std 1149.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TapState {
    /// Test-Logic-Reset: the test logic is reset, and the instruction register holds IDCODE (or BYPASS
    /// on a TAP without one).
    TestLogicReset,
    /// Run-Test/Idle: a resting state between scans.
    RunTestIdle,
    /// Select-DR-Scan.
    SelectDrScan,
    /// Capture-DR: the selected data register loads its value into its shift section.
    CaptureDr,
    /// Shift-DR: each TCK shifts the data register one bit from TDI towards TDO.
    ShiftDr,
    /// Exit1-DR.
    Exit1Dr,
    /// Pause-DR: a resting state in the middle of a data register scan.
    PauseDr,
    /// Exit2-DR.
    Exit2Dr,
    /// Update-DR: the shifted value is transferred into the selected data register.
    UpdateDr,
    /// Select-IR-Scan.
    SelectIrScan,
    /// Capture-IR.
    CaptureIr,
    /// Shift-IR: each TCK shifts the instruction register one bit from TDI towards TDO.
    ShiftIr,
    /// Exit1-IR.
    Exit1Ir,
    /// Pause-IR: a resting state in the middle of an instruction register scan.
    PauseIr,
    /// Exit2-IR.
    Exit2Ir,
    /// Update-IR: the shifted value becomes the current instruction.
    UpdateIr,
}

impl TapState {
    /// Every state, in the order this enum declares them.
    pub const ALL: [TapState; 16] = [
        TapState::TestLogicReset,
        TapState::RunTestIdle,
        TapState::SelectDrScan,
        TapState::CaptureDr,
        TapState::ShiftDr,
        TapState::Exit1Dr,
        TapState::PauseDr,
        TapState::Exit2Dr,
        TapState::UpdateDr,
        TapState::SelectIrScan,
        TapState::CaptureIr,
        TapState::ShiftIr,
        TapState::Exit1Ir,
        TapState::PauseIr,
        TapState::Exit2Ir,
        TapState::UpdateIr,
    ];

    /// The state one rising edge of TCK leads to, with TMS at `tms` (IHI 0031G, B3.2.3, Figure B3-2).
    pub const fn next(self, tms: bool) -> TapState {
        use TapState::*;
        match (self, tms) {
            (TestLogicReset, true) => TestLogicReset,
            (TestLogicReset, false) => RunTestIdle,
            (RunTestIdle, true) => SelectDrScan,
            (RunTestIdle, false) => RunTestIdle,
            (SelectDrScan, true) => SelectIrScan,
            (SelectDrScan, false) => CaptureDr,
            (CaptureDr, true) => Exit1Dr,
            (CaptureDr, false) => ShiftDr,
            (ShiftDr, true) => Exit1Dr,
            (ShiftDr, false) => ShiftDr,
            (Exit1Dr, true) => UpdateDr,
            (Exit1Dr, false) => PauseDr,
            (PauseDr, true) => Exit2Dr,
            (PauseDr, false) => PauseDr,
            (Exit2Dr, true) => UpdateDr,
            (Exit2Dr, false) => ShiftDr,
            (UpdateDr, true) => SelectDrScan,
            (UpdateDr, false) => RunTestIdle,
            (SelectIrScan, true) => TestLogicReset,
            (SelectIrScan, false) => CaptureIr,
            (CaptureIr, true) => Exit1Ir,
            (CaptureIr, false) => ShiftIr,
            (ShiftIr, true) => Exit1Ir,
            (ShiftIr, false) => ShiftIr,
            (Exit1Ir, true) => UpdateIr,
            (Exit1Ir, false) => PauseIr,
            (PauseIr, true) => Exit2Ir,
            (PauseIr, false) => PauseIr,
            (Exit2Ir, true) => UpdateIr,
            (Exit2Ir, false) => ShiftIr,
            (UpdateIr, true) => SelectDrScan,
            (UpdateIr, false) => RunTestIdle,
        }
    }

    /// Whether the controller can stay in this state while TCK runs: it is the state one TMS value
    /// leads back to.
    pub const fn is_stable(self) -> bool {
        matches!(
            self,
            TapState::TestLogicReset
                | TapState::RunTestIdle
                | TapState::ShiftDr
                | TapState::PauseDr
                | TapState::ShiftIr
                | TapState::PauseIr
        )
    }

    /// The TMS values, one per TCK, of a shortest walk from this state to `to`; empty when they are the
    /// same state.
    pub fn path_to(self, to: TapState) -> Vec<bool> {
        let index = |state: TapState| TapState::ALL.iter().position(|s| *s == state).unwrap_or(0);
        let mut previous: [Option<(usize, bool)>; 16] = [None; 16];
        let mut seen = [false; 16];
        let mut queue = std::collections::VecDeque::new();
        seen[index(self)] = true;
        queue.push_back(self);
        while let Some(state) = queue.pop_front() {
            if state == to {
                break;
            }
            for tms in [false, true] {
                let next = state.next(tms);
                if !seen[index(next)] {
                    seen[index(next)] = true;
                    previous[index(next)] = Some((index(state), tms));
                    queue.push_back(next);
                }
            }
        }
        let mut walk = Vec::new();
        let mut at = index(to);
        while at != index(self) {
            let Some((from, tms)) = previous[at] else { break };
            walk.push(tms);
            at = from;
        }
        walk.reverse();
        walk
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use TapState::*;

    #[test]
    fn five_clocks_with_tms_high_reach_test_logic_reset_from_every_state() {
        for start in TapState::ALL {
            let end = (0..5).fold(start, |state, _| state.next(true));
            assert_eq!(end, TestLogicReset, "from {start:?}");
        }
    }

    #[test]
    fn the_stable_states_are_the_ones_a_tms_value_holds() {
        for state in TapState::ALL {
            let holds = state.next(false) == state || state.next(true) == state;
            assert_eq!(state.is_stable(), holds, "{state:?}");
        }
    }

    #[test]
    fn a_scan_of_the_data_register_walks_the_figure() {
        assert_eq!(RunTestIdle.path_to(ShiftDr), [true, false, false]);
        assert_eq!(RunTestIdle.path_to(ShiftIr), [true, true, false, false]);
        assert_eq!(Exit1Dr.path_to(RunTestIdle), [true, false]);
        assert!(ShiftDr.path_to(ShiftDr).is_empty());
    }

    #[test]
    fn every_walk_arrives_and_none_is_longer_than_the_diameter() {
        for from in TapState::ALL {
            for to in TapState::ALL {
                let walk = from.path_to(to);
                let end = walk.iter().fold(from, |state, tms| state.next(*tms));
                assert_eq!(end, to, "{from:?} -> {to:?} by {walk:?}");
                assert!(walk.len() <= 8, "{from:?} -> {to:?} took {}", walk.len());
            }
        }
    }
}

//! The program buffer, the Access Memory command, the memory front end, run control and triggers,
//! against a model of a Debug Module and one hart that runs its program buffer (sections 3.2, 3.5,
//! 3.7, 3.8, 3.14 and chapter 5).

use crate::sim::*;
use crate::{AccessSize, BackgroundCall, DPC, Dm, DmError, HaltCause, RiscvTarget, TriggerInfo, WatchKind, cmderr};
use lamella_asm_riscv32::{Encoder, Reg};
use lamella_probe_core::{CallFrame, ProbeError, TargetAccess};

const S0: Reg = match Reg::new(8) {
    Some(register) => register,
    None => panic!("x8"),
};

/// A Debug Module over `config`, activated, its hart halted.
fn halted_dm(config: Config) -> Dm<Model> {
    let mut dm = Dm::new(Model::new(config));
    dm.activate().unwrap();
    dm
}

/// The words of `addi s0, s0, imm`.
fn addi_s0(imm: i32) -> u32 {
    let mut encoder = Encoder::new();
    encoder.addi(S0, S0, imm);
    let bytes = encoder.finish().unwrap().bytes;
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[test]
fn a_program_ends_with_an_ebreak_unless_it_fills_a_buffer_with_an_implicit_one() {
    let mut dm = halted_dm(Config::new());
    assert_eq!(dm.program_capacity().unwrap(), 3);
    dm.dmi_mut().gprs[8] = 10;
    dm.write_program(&[addi_s0(5)]).unwrap();
    assert_eq!(dm.dmi_mut().progbuf[1], EBREAK);
    dm.execute_program().unwrap();
    assert_eq!(dm.read_gpr(8).unwrap(), 15);
    assert_eq!(dm.write_program(&[addi_s0(1); 4]), Err(DmError::ProgramTooLong { words: 4, capacity: 3 }));

    let mut config = Config::new();
    config.impebreak = true;
    let mut dm = halted_dm(config);
    assert_eq!(dm.program_capacity().unwrap(), 4);
    dm.write_program(&[addi_s0(5); 4]).unwrap();
    dm.execute_program().unwrap();
    assert_eq!(dm.read_gpr(8).unwrap(), 20, "all four ran, then the implicit ebreak");
}

#[test]
fn single_values_move_through_the_program_buffer_and_s0_and_s1_come_back() {
    let mut dm = halted_dm(Config::new());
    dm.dmi_mut().gprs[8] = 0x1111_1111;
    dm.dmi_mut().gprs[9] = 0x2222_2222;
    dm.write_memory_by_program(RAM_BASE + 8, 0xCAFE_F00D, AccessSize::Word).unwrap();
    dm.write_memory_by_program(RAM_BASE + 9, 0x5A, AccessSize::Byte).unwrap();
    dm.write_memory_by_program(RAM_BASE + 14, 0xBEEF, AccessSize::Halfword).unwrap();
    assert_eq!(dm.read_memory_by_program(RAM_BASE + 8, AccessSize::Word).unwrap(), 0xCAFE_5A0D);
    assert_eq!(dm.read_memory_by_program(RAM_BASE + 11, AccessSize::Byte).unwrap(), 0xCA);
    assert_eq!(dm.read_memory_by_program(RAM_BASE + 14, AccessSize::Halfword).unwrap(), 0xBEEF);
    let model = dm.dmi_mut();
    assert_eq!(&model.ram[8..16], &[0x0D, 0x5A, 0xFE, 0xCA, 0, 0, 0xEF, 0xBE]);
    assert_eq!((model.gprs[8], model.gprs[9]), (0x1111_1111, 0x2222_2222));
}

#[test]
fn a_load_that_faults_is_reported_and_the_register_still_comes_back() {
    let mut dm = halted_dm(Config::new());
    dm.dmi_mut().gprs[8] = 0x1234;
    let fault = dm.read_memory_by_program(0x2000_0000, AccessSize::Word);
    assert_eq!(fault, Err(DmError::AbstractCommand(cmderr::EXCEPTION)));
    assert_eq!((dm.dmi_mut().gprs[8], dm.dmi_mut().cmderr), (0x1234, 0));
    dm.write_memory_by_program(RAM_BASE, 7, AccessSize::Word).unwrap();
    assert_eq!(dm.read_memory_by_program(RAM_BASE, AccessSize::Word).unwrap(), 7);
}

#[test]
fn blocks_move_through_the_program_buffer_and_nothing_past_them_is_read() {
    let words: Vec<u32> = (0..16u32).map(|index| index.wrapping_mul(0x0101_0101) ^ 0xA5A5_0000).collect();
    let end = RAM_BASE + RAM_LEN as u32;
    for (autoexec, latency) in [(true, 0), (false, 0), (true, 2), (false, 2)] {
        let mut config = Config::new();
        config.autoexec = autoexec;
        config.latency = latency;
        let mut dm = halted_dm(config);
        dm.dmi_mut().gprs[9] = 0x9999;
        dm.write_memory_block_by_program(end - 64, &words).unwrap();
        let mut back = vec![0; words.len()];
        dm.read_memory_block_by_program(end - 64, &mut back).unwrap();
        assert_eq!(back, words, "autoexec {autoexec}, latency {latency}");
        for count in 1..=3 {
            let mut few = vec![0; count];
            dm.read_memory_block_by_program(end - 4 * count as u32, &mut few).unwrap();
            assert_eq!(few, words[16 - count..], "{count} words");
        }
        let model = dm.dmi_mut();
        assert_eq!((model.cmderr, model.abstractauto, model.gprs[9]), (0, 0, 0x9999));
    }
}

#[test]
fn the_access_memory_command_moves_single_values_and_blocks() {
    let words: Vec<u32> = (0..12u32).map(|index| 0x1000_0001u32.wrapping_mul(index + 1)).collect();
    let end = RAM_BASE + RAM_LEN as u32;
    for (autoexec, postincrement, latency) in [(true, true, 0), (false, true, 0), (true, false, 0), (true, true, 2)] {
        let mut config = Config::new();
        config.abstract_memory = true;
        config.aam_postincrement = postincrement;
        config.autoexec = autoexec;
        config.latency = latency;
        let mut dm = halted_dm(config);
        dm.write_memory_abstract(RAM_BASE + 4, 0x1234_5678, AccessSize::Word).unwrap();
        dm.write_memory_abstract(RAM_BASE + 5, 0xAB, AccessSize::Byte).unwrap();
        assert_eq!(dm.read_memory_abstract(RAM_BASE + 4, AccessSize::Word).unwrap(), 0x1234_AB78);
        assert_eq!(dm.read_memory_abstract(RAM_BASE + 6, AccessSize::Halfword).unwrap(), 0x1234);
        dm.write_memory_block_abstract(end - 48, &words).unwrap();
        let mut back = vec![0; words.len()];
        dm.read_memory_block_abstract(end - 48, &mut back).unwrap();
        assert_eq!(back, words, "autoexec {autoexec}, postincrement {postincrement}, latency {latency}");
        for count in 1..=3 {
            let mut few = vec![0; count];
            dm.read_memory_block_abstract(end - 4 * count as u32, &mut few).unwrap();
            assert_eq!(few, words[12 - count..]);
        }
        let model = dm.dmi_mut();
        assert_eq!((model.programs, model.cmderr, model.abstractauto), (0, 0, 0));
    }
    let mut config = Config::new();
    config.abstract_memory = true;
    config.data_count = 1;
    let mut dm = halted_dm(config);
    let refused = dm.read_memory_abstract(RAM_BASE, AccessSize::Word);
    assert_eq!(refused, Err(DmError::AbstractCommand(cmderr::NOT_SUPPORTED)));
    assert_eq!(dm.dmi_mut().memory_commands, 0, "no data1: the module is not asked");
}

#[test]
fn memory_goes_by_the_bus_then_the_access_memory_command_then_the_program_buffer() {
    let mut config = Config::new();
    config.bus = Some(false);
    let mut dm = halted_dm(config);
    dm.write_word(RAM_BASE, 0x4433_2211).unwrap();
    assert_eq!(dm.dmi_mut().programs, 0, "a word goes over the bus");
    dm.write_byte(RAM_BASE + 1, 0xAA).unwrap();
    assert!(dm.dmi_mut().programs > 0, "a byte is stored by the halted hart");
    assert_eq!(dm.read_word(RAM_BASE).unwrap(), 0x4433_AA11);
    assert_eq!(dm.read_byte(RAM_BASE + 3).unwrap(), 0x44);
    assert_eq!(dm.dmi_mut().memory_commands, 1, "the Access Memory command is asked once, then passed over");

    dm.dmi_mut().halted = false;
    let programs = dm.dmi_mut().programs;
    dm.write_byte(RAM_BASE + 2, 0xBB).unwrap();
    assert_eq!(dm.read_halfword(RAM_BASE + 2).unwrap(), 0x44BB);
    assert_eq!(dm.read_word(RAM_BASE).unwrap(), 0x44BB_AA11);
    assert_eq!(dm.dmi_mut().programs, programs);

    let mut config = Config::new();
    config.abstract_memory = true;
    let mut dm = halted_dm(config);
    dm.write_words(RAM_BASE + 0x40, &[1, 2, 3]).unwrap();
    let mut back = [0; 3];
    dm.read_words(RAM_BASE + 0x40, &mut back).unwrap();
    assert_eq!(back, [1, 2, 3]);
    assert_eq!(dm.dmi_mut().programs, 0);

    let mut dm = halted_dm(Config::new());
    dm.write_words(RAM_BASE + 0x40, &[4, 5, 6]).unwrap();
    dm.read_words(RAM_BASE + 0x40, &mut back).unwrap();
    assert_eq!(back, [4, 5, 6]);
    assert!(dm.dmi_mut().programs > 0);
    dm.dmi_mut().halted = false;
    assert_eq!(dm.read_word(RAM_BASE), Err(DmError::AbstractCommand(cmderr::HALT_RESUME)), "halt the hart first");

    let mut config = Config::new();
    config.progbuf_words = 0;
    let mut dm = halted_dm(config);
    assert_eq!(dm.read_word(RAM_BASE), Err(DmError::NoMemoryAccess));
}

#[test]
fn a_csr_moves_through_the_program_buffer_where_abstract_access_to_it_is_not_supported() {
    let mut config = Config::new();
    config.abstract_csr = false;
    let mut dm = halted_dm(config);
    dm.dmi_mut().gprs[8] = 0x77;
    dm.dmi_mut().dpc = 0x4200_0100;
    assert_eq!(dm.read_csr(DPC).unwrap(), 0x4200_0100);
    dm.write_csr(DPC, 0x4200_0200).unwrap();
    assert_eq!((dm.dmi_mut().dpc, dm.dmi_mut().gprs[8]), (0x4200_0200, 0x77));
    assert_eq!(dm.read_csr(0x7c0), Err(DmError::AbstractCommand(cmderr::EXCEPTION)), "a CSR the hart lacks");
}

#[test]
fn a_csr_from_0x800_up_moves_through_the_program_buffer() {
    let mut config = Config::new();
    config.abstract_csr = false;
    let mut dm = halted_dm(config);
    dm.dmi_mut().gprs[8] = 0x77;
    assert_eq!(dm.read_csr(MHARTID), Ok(0), "mhartid, by csrrs");
    dm.write_csr(MCYCLE, 0x1234_5678).unwrap();
    assert_eq!(dm.dmi_mut().mcycle, 0x1234_5678, "mcycle, by csrrw");
    assert_eq!(dm.read_csr(MCYCLE), Ok(0x1234_5678));
    assert_eq!(dm.dmi_mut().gprs[8], 0x77, "s0 put back");
}

#[test]
fn a_halted_hart_names_the_provider_of_its_core_on_both_paths() {
    for abstract_csr in [true, false] {
        let mut config = Config::new();
        config.abstract_csr = abstract_csr;
        let mut dm = halted_dm(config);
        let identity = dm.hart_identity().unwrap();
        assert_eq!(
            (identity.vendor, identity.architecture, identity.implementation),
            (0x612, 0x8000_0002, 2),
            "abstract CSR access: {abstract_csr}"
        );
        assert_eq!(identity.jedec(), Some(lamella_jtag::Jep106 { continuation: 12, identity: 0x12 }));
    }
}

#[test]
fn a_csr_number_past_twelve_bits_is_refused_on_both_paths() {
    for abstract_csr in [true, false] {
        let mut config = Config::new();
        config.abstract_csr = abstract_csr;
        let mut dm = halted_dm(config);
        dm.dmi_mut().gprs[8] = 0x77;
        let (command, programs) = (dm.dmi_mut().command, dm.dmi_mut().programs);
        assert_eq!(dm.read_csr(0x1008), Err(DmError::NoSuchCsr(0x1008)), "abstract CSR access: {abstract_csr}");
        assert_eq!(dm.write_csr(0x1008, 5), Err(DmError::NoSuchCsr(0x1008)), "abstract CSR access: {abstract_csr}");
        assert_eq!(
            (dm.dmi_mut().gprs[8], dm.dmi_mut().command, dm.dmi_mut().programs),
            (0x77, command, programs),
            "nothing sent"
        );
        assert_eq!(
            dm.read_csr(0x0fff),
            Err(DmError::AbstractCommand(cmderr::EXCEPTION)),
            "0xfff is a CSR number, one the hart lacks"
        );
    }
}

#[test]
fn a_step_executes_one_instruction_and_dcsr_step_is_cleared_after() {
    let mut dm = halted_dm(Config::new());
    dm.dmi_mut().dpc = 0x4200_0000;
    assert_eq!(dm.step().unwrap(), HaltCause::Step);
    assert_eq!(dm.read_csr(DPC).unwrap(), 0x4200_0004);
    let dcsr = dm.dmi_mut().dcsr;
    assert_eq!((dcsr & (1 << 2), dcsr & 0x3), (0, 3), "step cleared, prv kept");
    assert!(dm.is_halted().unwrap());
    dm.dmi_mut().step_prv = Some(0);
    assert_eq!(dm.step().unwrap(), HaltCause::Step);
    assert_eq!(dm.dmi_mut().dcsr & 0x3, 0);
    dm.set_ebreak_entry(true, false, true).unwrap();
    assert_eq!(dm.dmi_mut().dcsr & ((1 << 15) | (1 << 13) | (1 << 12)), (1 << 15) | (1 << 12));
}

#[test]
fn steps_in_a_run_leave_dcsr_step_set_between_them_and_a_resume_clears_it_before_the_hart_runs() {
    let mut dm = halted_dm(Config::new());
    dm.dmi_mut().dpc = 0x4200_0000;
    dm.step_on().unwrap();
    assert_ne!(dm.dmi_mut().dcsr & (1 << 2), 0, "dcsr.step left set");
    let before = dm.dmi_mut().accesses;
    dm.step_on().unwrap();
    assert_eq!(dm.dmi_mut().accesses - before, 3);
    assert_eq!(dm.read_csr(DPC).unwrap(), 0x4200_0008);
    dm.dmi_mut().step_prv = Some(0);
    dm.step_on().unwrap();
    dm.resume().unwrap();
    let model = dm.dmi_mut();
    assert!(!model.halted, "the resume ran the hart on rather than stepping it");
    assert_eq!((model.dcsr & (1 << 2), model.dcsr & 0x3), (0, 0), "dcsr.step cleared, the step's prv kept");
}

#[test]
fn a_step_still_on_its_way_when_the_resume_is_acknowledged_is_waited_for() {
    let mut dm = halted_dm(Config::new());
    dm.dmi_mut().dpc = 0x4200_0000;
    dm.dmi_mut().step_reads = 2;
    dm.step_on().unwrap();
    assert!(dm.dmi_mut().halted, "halted again when the step returns");
    assert_eq!(dm.read_csr(DPC).unwrap(), 0x4200_0004);
    assert_eq!(dm.step().unwrap(), HaltCause::Step);
    assert_eq!(dm.read_csr(DPC).unwrap(), 0x4200_0008);
}

#[test]
fn a_resume_after_a_one_off_step_or_a_cleared_run_touches_no_register_and_after_a_reset_only_reads_dcsr() {
    let mut dm = halted_dm(Config::new());
    dm.step_on().unwrap();
    assert_eq!(dm.step().unwrap(), HaltCause::Step);
    assert_eq!(dm.dmi_mut().dcsr & (1 << 2), 0, "cleared after the one-off step");
    let before = dm.dmi_mut().accesses;
    dm.resume().unwrap();
    assert_eq!(dm.dmi_mut().accesses - before, 3, "the request, its acknowledgement and the request dropped");
    dm.halt().unwrap();
    dm.dmi_mut().dcsr |= 1 << 2;
    dm.stop_stepping().unwrap();
    let before = dm.dmi_mut().accesses;
    dm.resume().unwrap();
    assert_eq!(dm.dmi_mut().accesses - before, 3);
    assert!(!dm.dmi_mut().halted, "running");
    dm.halt().unwrap();
    dm.step_on().unwrap();
    dm.reset(true).unwrap();
    let before = dm.dmi_mut().accesses;
    dm.resume().unwrap();
    assert_eq!(dm.dmi_mut().accesses - before, 6);
    assert!(!dm.dmi_mut().halted, "running");
}

#[test]
fn a_reset_with_the_halt_on_reset_request_halts_the_hart_and_is_acknowledged() {
    let mut config = Config::new();
    config.reset_unavailable = 3;
    let mut dm = halted_dm(config);
    let model = dm.dmi_mut();
    model.halted = false;
    model.havereset = true;
    dm.reset(true).unwrap();
    assert_eq!(dm.halt_cause().unwrap(), HaltCause::ResetHaltRequest);
    let model = dm.dmi_mut();
    assert_eq!((model.halted, model.dpc), (true, RESET_PC));
    assert_eq!((model.havereset, model.resethaltreq, model.haltreq), (false, false, false));
    assert!(model.violations.is_empty(), "{:?}", model.violations);
}

#[test]
fn a_reset_that_begins_late_is_waited_for_though_an_old_reset_was_never_acknowledged() {
    let mut config = Config::new();
    config.reset_delay = 5;
    let mut dm = halted_dm(config);
    let model = dm.dmi_mut();
    model.halted = false;
    model.havereset = true;
    dm.reset(false).unwrap();
    let model = dm.dmi_mut();
    assert_eq!(model.pending_reset, None, "the reset happened before the call returned");
    assert_eq!((model.dpc, model.havereset, model.halted), (RESET_PC, false, false));
    assert!(model.violations.is_empty(), "{:?}", model.violations);
}

#[test]
fn without_a_halt_on_reset_request_haltreq_is_held_across_the_reset() {
    let mut config = Config::new();
    config.reset_halt = false;
    let mut dm = halted_dm(config);
    dm.dmi_mut().halted = false;
    dm.reset(true).unwrap();
    assert_eq!(dm.halt_cause().unwrap(), HaltCause::HaltRequest);
    let model = dm.dmi_mut();
    assert_eq!((model.halted, model.haltreq, model.dpc), (true, false, RESET_PC));
    assert!(model.violations.is_empty(), "{:?}", model.violations);
}

#[test]
fn a_reset_to_run_resumes_a_hart_that_kept_its_halt_across_the_reset() {
    let mut config = Config::new();
    config.keep_halt = true;
    let mut dm = halted_dm(config);
    dm.reset(false).unwrap();
    let model = dm.dmi_mut();
    assert_eq!((model.halted, model.dpc), (false, RESET_PC));
    assert!(model.violations.is_empty(), "{:?}", model.violations);
}

#[test]
fn a_reset_to_run_leaves_the_hart_running_where_the_module_would_report_a_stale_halt() {
    let mut config = Config::new();
    config.stale_halt = true;
    let mut dm = halted_dm(config);
    dm.reset(false).unwrap();
    assert!(dm.status().unwrap().all_running());
    let model = dm.dmi_mut();
    assert_eq!((model.halted, model.stale, model.dpc, model.resethaltreq), (false, false, RESET_PC, false));
    assert!(model.violations.is_empty(), "{:?}", model.violations);
}

#[test]
fn a_halt_on_reset_request_the_debugger_set_outlives_a_reset_to_run() {
    let mut dm = halted_dm(Config::new());
    dm.set_reset_halt(true).unwrap();
    dm.reset(false).unwrap();
    assert_eq!((dm.dmi_mut().halted, dm.dmi_mut().resethaltreq), (false, true));
    dm.reset(true).unwrap();
    assert_eq!((dm.dmi_mut().halted, dm.dmi_mut().resethaltreq), (true, true));
    dm.set_reset_halt(false).unwrap();
    assert!(!dm.dmi_mut().resethaltreq);
    assert!(dm.dmi_mut().violations.is_empty(), "{:?}", dm.dmi_mut().violations);

    let mut config = Config::new();
    config.reset_halt = false;
    assert_eq!(halted_dm(config).set_reset_halt(true), Err(DmError::NoResetHalt));
}

#[test]
fn a_hart_reset_is_refused_where_the_module_lacks_it() {
    let mut dm = halted_dm(Config::new());
    assert_eq!(dm.reset_hart(true), Err(DmError::NoHartReset));
    assert!(!dm.dmi_mut().resethaltreq, "the request is put back as it was");

    let mut config = Config::new();
    config.hart_reset = true;
    let mut dm = halted_dm(config);
    dm.dmi_mut().halted = false;
    dm.reset_hart(true).unwrap();
    let model = dm.dmi_mut();
    assert_eq!((model.halted, model.dpc, model.havereset), (true, RESET_PC, false));
    assert!(model.violations.is_empty(), "{:?}", model.violations);
}

#[test]
fn triggers_are_listed_from_tdata1_where_tinfo_is_not_implemented() {
    let mut config = Config::new();
    config.triggers = Triggers::MatchOnly(4);
    let mut dm = halted_dm(config);
    dm.dmi_mut().tselect = 2;
    let found = dm.triggers().unwrap();
    let expected: Vec<TriggerInfo> = (0..4).map(|index| TriggerInfo { index, types: 1 << 2 }).collect();
    assert_eq!(found, expected);
    assert!(found[0].supports(2) && !found[0].supports(6));
    dm.set_breakpoint(1, 0x4200_0010).unwrap();
    let model = dm.dmi_mut();
    assert_eq!((model.tdata1[1], model.tdata2[1]), (0x2BE0_104C, 0x4200_0010));
    assert_eq!(model.tselect, 2, "tselect is put back");
    assert_eq!(halted_dm(Config::new()).triggers().unwrap(), Vec::new(), "no triggers");
}

#[test]
fn triggers_are_listed_from_tinfo_and_mcontrol6_is_preferred() {
    let mut config = Config::new();
    config.triggers = Triggers::Both(2);
    let mut dm = halted_dm(config);
    let found = dm.triggers().unwrap();
    assert_eq!(found, vec![TriggerInfo { index: 0, types: 0x8044 }, TriggerInfo { index: 1, types: 0x8044 }]);
    dm.set_breakpoint(0, 0x8000_1234).unwrap();
    let model = dm.dmi_mut();
    assert_eq!(model.tdata1_writes.last(), Some(&0x6980_105C));
    assert_eq!(model.tdata1[0], 0x6800_105C, "VS and VU read back 0 on a hart without them");
}

#[test]
fn a_breakpoint_halts_the_running_hart_at_its_address_and_reports_its_hit() {
    let mut config = Config::new();
    config.triggers = Triggers::Both(2);
    let mut dm = halted_dm(config);
    dm.dmi_mut().runs_to_breakpoints = true;
    dm.set_breakpoint(1, 0x4200_0040).unwrap();
    dm.resume().unwrap();
    assert!(dm.is_halted().unwrap());
    assert_eq!(dm.halt_cause().unwrap(), HaltCause::Trigger);
    assert_eq!(dm.read_csr(DPC).unwrap(), 0x4200_0040);
    assert_eq!((dm.trigger_hit(1).unwrap(), dm.trigger_hit(0).unwrap()), (true, false));
    dm.clear_trigger_hit(1).unwrap();
    assert!(!dm.trigger_hit(1).unwrap());
    assert_eq!(dm.step().unwrap(), HaltCause::Trigger, "a step at the breakpoint fires it");
    dm.clear_trigger(1).unwrap();
    assert_eq!(dm.dmi_mut().tdata1[1] >> 28, 15, "disabled");
    assert_eq!(dm.step().unwrap(), HaltCause::Step);
}

#[test]
fn a_watchpoint_takes_a_naturally_aligned_range() {
    let mut config = Config::new();
    config.triggers = Triggers::Both(2);
    let mut dm = halted_dm(config);
    dm.set_watchpoint(0, RAM_BASE + 0x100, 8, WatchKind::Store).unwrap();
    let (tdata1, tdata2) = (dm.dmi_mut().tdata1[0], dm.dmi_mut().tdata2[0]);
    assert_eq!((tdata2, (tdata1 >> 7) & 0xf, tdata1 & 0x7), (RAM_BASE + 0x103, 1, 0b010));
    dm.set_watchpoint(1, RAM_BASE + 0x101, 1, WatchKind::Access).unwrap();
    let (tdata1, tdata2) = (dm.dmi_mut().tdata1[1], dm.dmi_mut().tdata2[1]);
    assert_eq!((tdata2, (tdata1 >> 7) & 0xf, tdata1 & 0x7), (RAM_BASE + 0x101, 0, 0b011));
    assert_eq!(dm.set_watchpoint(1, RAM_BASE + 4, 8, WatchKind::Load), Err(DmError::TriggerRefused(1)));
    assert_eq!(dm.set_watchpoint(1, RAM_BASE, 3, WatchKind::Load), Err(DmError::TriggerRefused(1)));
}

#[test]
fn a_trigger_chained_into_from_one_the_hart_owns_is_refused() {
    let mut config = Config::new();
    config.triggers = Triggers::Both(2);
    let mut dm = halted_dm(config);
    dm.dmi_mut().tdata1[0] = (6 << 28) | (1 << 11) | (1 << 6) | 0x4;
    assert_eq!(dm.set_breakpoint(1, 0x4200_0000), Err(DmError::TriggerRefused(1)));
    assert_eq!(dm.dmi_mut().tdata1[1] >> 28, 15, "left as it was");
}

/// The bridge over a model of `config`, connected, its hart halted.
fn bridge(config: Config) -> RiscvTarget<Model> {
    let mut target = RiscvTarget::new(Model::new(config));
    target.connect().unwrap();
    target
}

#[test]
fn the_bridge_numbers_the_registers_in_order_and_reaches_the_pc() {
    let mut target = bridge(Config::new());
    assert_eq!(target.read_idcode().unwrap(), 0x0000_DC25);
    target.dm().dmi_mut().gprs[10] = 7;
    assert_eq!(target.read_core_reg(10).unwrap(), 7);
    target.write_core_reg(31, 0x55).unwrap();
    assert_eq!(target.dm().dmi_mut().gprs[31], 0x55);
    target.write_core_reg(32, 0x4200_0100).unwrap();
    assert_eq!((target.dm().dmi_mut().dpc, target.read_core_reg(32).unwrap()), (0x4200_0100, 0x4200_0100));
    assert!(matches!(target.read_core_reg(33), Err(ProbeError::Device(_))));
    assert!(matches!(target.read_core_reg(65), Err(ProbeError::Debugger(_))));
}

#[test]
fn call_target_runs_the_callee_to_its_ebreak_trap_with_interrupts_masked_and_returns_a0() {
    let mut target = bridge(Config::new());
    let model = target.dm().dmi_mut();
    model.callee = Some((RAM_BASE + 0x100, |args| args[0] + args[1]));
    model.mstatus = 1 << 3;
    model.dcsr &= !0x3;
    let frame = CallFrame::new(RAM_BASE + 0x300, RAM_BASE + 0x200);
    assert_eq!(target.call_target(RAM_BASE + 0x100, &[2, 3], &frame).unwrap(), 5);
    let model = target.dm().dmi_mut();
    assert_eq!(model.call_saw, Some((0, 3, RAM_BASE + 0x300)), "interrupts masked, M-mode, the frame's stack");
    assert_eq!(model.load(RAM_BASE + 0x200, 4), Some(EBREAK));
    assert_eq!((model.mstatus, model.dcsr & 0x3, model.dcsr & (1 << 15)), (1 << 3, 0, 0), "put back after the call");
    assert!(matches!(target.call_target(RAM_BASE + 0x100, &[0; 9], &frame), Err(ProbeError::Debugger(_))));
    let frame = CallFrame { poll_tries: 5, ..frame };
    let result = target.call_target(RAM_BASE + 0x180, &[], &frame);
    assert!(matches!(result, Err(ProbeError::Timeout(_))), "{result:?}");
    assert!(target.dm().dmi_mut().halted);
}

#[test]
fn a_started_call_runs_while_the_host_uses_the_system_bus_and_its_finish_returns_a0_and_puts_the_hart_back() {
    let mut config = Config::new();
    config.bus = Some(false);
    let mut target = bridge(config);
    let model = target.dm().dmi_mut();
    model.callee = Some((RAM_BASE + 0x100, |args| args[0] * args[1]));
    model.callee_reads = 6;
    model.mstatus = 1 << 3;
    model.dcsr &= !0x3;
    assert!(target.memory_while_running().unwrap(), "the system bus needs no hart");
    let frame = CallFrame::new(RAM_BASE + 0x300, RAM_BASE + 0x200);
    target.start_call(RAM_BASE + 0x100, &[6, 7], &frame).unwrap();
    assert!(!target.is_halted().unwrap(), "the hart runs the callee once the start returns");
    target.write_words(RAM_BASE + 0x40, &[1, 2, 3]).unwrap();
    let mut back = [0; 3];
    target.read_words_into(RAM_BASE + 0x40, &mut back).unwrap();
    assert_eq!(back, [1, 2, 3]);
    assert!(target.dm().dmi_mut().bus_while_running >= 6, "the memory went over the system bus while the callee ran");
    assert_eq!(target.finish_call().unwrap(), 42);
    let model = target.dm().dmi_mut();
    assert!(model.halted);
    assert_eq!(model.call_saw, Some((0, 3, RAM_BASE + 0x300)), "interrupts masked, M-mode, the frame's stack");
    assert_eq!((model.mstatus, model.dcsr & 0x3, model.dcsr & (1 << 15)), (1 << 3, 0, 0), "put back after the call");
    assert!(model.violations.is_empty(), "{:?}", model.violations);

    let mut target = bridge(Config::new());
    assert!(!target.memory_while_running().unwrap(), "without a system bus, memory needs the hart halted");
}

#[test]
fn a_call_starts_only_when_none_is_in_flight_and_a_reset_abandons_one() {
    let mut config = Config::new();
    config.bus = Some(false);
    let mut target = bridge(config);
    let model = target.dm().dmi_mut();
    model.callee = Some((RAM_BASE + 0x100, |args| args[0] + 1));
    model.callee_reads = 3;
    let frame = CallFrame::new(RAM_BASE + 0x300, RAM_BASE + 0x200);
    assert!(matches!(target.finish_call(), Err(ProbeError::Debugger(_))), "no call to finish");
    target.start_call(RAM_BASE + 0x100, &[1], &frame).unwrap();
    assert!(matches!(target.start_call(RAM_BASE + 0x100, &[2], &frame), Err(ProbeError::Debugger(_))));
    assert!(matches!(target.call_target(RAM_BASE + 0x100, &[2], &frame), Err(ProbeError::Debugger(_))));
    assert_eq!(target.finish_call().unwrap(), 2, "the call in flight, undisturbed by the two refused");
    assert!(matches!(target.finish_call(), Err(ProbeError::Debugger(_))), "a call finishes once");
    assert!(matches!(target.start_call(RAM_BASE + 0x100, &[0; 9], &frame), Err(ProbeError::Debugger(_))));
    target.start_call(RAM_BASE + 0x100, &[5], &frame).unwrap();
    target.reset_and_halt().unwrap();
    assert!(matches!(target.finish_call(), Err(ProbeError::Debugger(_))), "the reset abandoned the call");
    assert_eq!(target.call_target(RAM_BASE + 0x100, &[7], &frame).unwrap(), 8);
    assert!(target.dm().dmi_mut().violations.is_empty(), "{:?}", target.dm().dmi_mut().violations);
}

#[test]
fn breakpoints_take_free_triggers_and_leave_the_harts_own_alone() {
    let mut config = Config::new();
    config.triggers = Triggers::Both(3);
    let mut target = bridge(config);
    let own = (6 << 28) | (1 << 6) | 0x4;
    target.dm().dmi_mut().tdata1[1] = own;
    target.dm().dmi_mut().halted = false;
    target.set_breakpoints(&[0x4200_0000, 0x4200_0010, 0x4200_0020]).unwrap();
    let model = target.dm().dmi_mut();
    assert_eq!((model.tdata2[0], model.tdata2[2]), (0x4200_0000, 0x4200_0010), "one past the free triggers is dropped");
    assert_eq!((model.tdata1[0] >> 28, model.tdata1[1], model.tdata1[2] >> 28), (6, own, 6));
    assert!(!model.halted, "the running hart is resumed after");
    target.set_breakpoint(0x4200_0040).unwrap();
    let model = target.dm().dmi_mut();
    assert_eq!((model.tdata2[0], model.tdata1[2] >> 28), (0x4200_0040, 15));
    target.clear_breakpoint().unwrap();
    let model = target.dm().dmi_mut();
    assert_eq!((model.tdata1[0] >> 28, model.tdata1[1], model.tdata1[2] >> 28), (15, own, 15));
}

#[test]
fn the_reset_catch_is_the_halt_on_reset_request_and_set_reset_drives_ndmreset() {
    let mut target = bridge(Config::new());
    target.arm_reset_catch().unwrap();
    assert!(target.dm().dmi_mut().resethaltreq);
    target.reset_and_run().unwrap();
    assert!(!target.dm().dmi_mut().halted);
    target.reset_and_halt().unwrap();
    assert!(target.dm().dmi_mut().halted);
    target.disarm_reset_catch().unwrap();
    assert!(!target.dm().dmi_mut().resethaltreq);
    assert_eq!(target.set_reset(true).unwrap(), 0);
    assert_eq!(target.dm().dmi_mut().dmcontrol & 2, 2);
    target.dm().dmi_mut().dpc = 0x4200_0000;
    assert_eq!(target.set_reset(false).unwrap(), 1);
    assert_eq!(target.dm().dmi_mut().dpc, RESET_PC, "the reset happened as ndmreset cleared");
    assert!(target.dm().dmi_mut().violations.is_empty(), "{:?}", target.dm().dmi_mut().violations);

    let mut config = Config::new();
    config.reset_halt = false;
    let mut target = bridge(config);
    assert!(matches!(target.arm_reset_catch(), Err(ProbeError::Debugger(_))));
    target.disarm_reset_catch().unwrap();
}

#[test]
fn a_reset_held_and_released_on_a_halted_hart_leaves_it_running_where_the_module_would_report_a_stale_halt() {
    for reset_halt in [true, false] {
        let mut config = Config::new();
        config.stale_halt = true;
        config.reset_halt = reset_halt;
        config.reset_delay = 2;
        let mut target = bridge(config);
        target.halt().unwrap();
        assert_eq!(target.set_reset(true).unwrap(), 0);
        assert_eq!(target.set_reset(false).unwrap(), 1);
        assert!(!target.is_halted().unwrap(), "halt-on-reset implemented: {reset_halt}");
        let model = target.dm().dmi_mut();
        assert_eq!(
            (model.halted, model.stale, model.dpc, model.resethaltreq, model.haltreq),
            (false, false, RESET_PC, false, false),
            "halt-on-reset implemented: {reset_halt}"
        );
        assert!(model.violations.is_empty(), "{:?}", model.violations);
        target.halt().unwrap();
    }
}

#[test]
fn a_reset_released_with_the_catch_armed_has_happened_when_the_release_returns() {
    let mut config = Config::new();
    config.reset_delay = 2;
    let mut target = bridge(config);
    target.arm_reset_catch().unwrap();
    target.dm().dmi_mut().dpc = 0x4200_0000;
    target.dm().dmi_mut().havereset = true;
    target.set_reset(true).unwrap();
    target.set_reset(false).unwrap();
    target.wait_halted().unwrap();
    assert_eq!(target.read_core_reg(32).unwrap(), RESET_PC, "caught at the reset vector");
    assert!(target.dm().dmi_mut().resethaltreq, "the catch stays armed");
    assert!(target.dm().dmi_mut().violations.is_empty(), "{:?}", target.dm().dmi_mut().violations);
}

#[test]
fn memory_run_control_and_errors_come_through_the_bridge() {
    let mut target = bridge(Config::new());
    target.write_words(RAM_BASE + 0x20, &[1, 2, 3]).unwrap();
    let mut back = [0; 3];
    target.read_words_into(RAM_BASE + 0x20, &mut back).unwrap();
    assert_eq!(back, [1, 2, 3]);
    target.write_byte(RAM_BASE + 0x21, 0xEE).unwrap();
    target.write_halfword(RAM_BASE + 0x26, 0xBEEF).unwrap();
    let words = (target.read_word(RAM_BASE + 0x20).unwrap(), target.read_word(RAM_BASE + 0x24).unwrap());
    assert_eq!(words, (0xEE01, 0xBEEF_0002));
    assert_eq!((target.read_byte(RAM_BASE + 0x21).unwrap(), target.read_halfword(RAM_BASE + 0x26).unwrap()), (0xEE, 0xBEEF));
    assert!(matches!(target.read_word(0x2000_0000), Err(ProbeError::Device(_))));
    target.dm().dmi_mut().dpc = 0x4200_0000;
    target.step().unwrap();
    assert_eq!(target.read_core_reg(32).unwrap(), 0x4200_0004);
    target.resume().unwrap();
    assert!(!target.is_halted().unwrap());
    target.halt().unwrap();
    target.wait_halted().unwrap();
}

#[test]
fn a_free_run_along_a_path_stops_at_an_armed_breakpoint_retraps_in_place_and_passes_it_after_a_step() {
    let mut dm = halted_dm(Config { triggers: Triggers::MatchOnly(2), ..Config::new() });
    let model = dm.dmi_mut();
    model.path = vec![RAM_BASE, RAM_BASE + 0x10, RAM_BASE + 0x20];
    model.run_reads = 3;
    assert!(model.store(RAM_BASE + 0x20, EBREAK, 4));
    dm.set_breakpoint(0, RAM_BASE + 0x10).unwrap();
    dm.resume().unwrap();
    assert!(!dm.is_halted().unwrap(), "on its way for the first reads");
    let mut reads = 1;
    while !dm.is_halted().unwrap() {
        reads += 1;
        assert!(reads < 10, "the run never arrived");
    }
    assert_eq!((dm.read_csr(DPC).unwrap(), dm.halt_cause().unwrap()), (RAM_BASE + 0x10, HaltCause::Trigger));
    dm.dmi_mut().run_reads = 0;
    dm.resume().unwrap();
    assert_eq!((dm.read_csr(DPC).unwrap(), dm.halt_cause().unwrap()), (RAM_BASE + 0x10, HaltCause::Trigger));
    dm.clear_trigger(0).unwrap();
    assert_eq!(dm.step().unwrap(), HaltCause::Step);
    assert_eq!(dm.read_csr(DPC).unwrap(), RAM_BASE + 0x12, "a zero halfword is a compressed instruction's length");
    dm.resume().unwrap();
    assert!(!dm.is_halted().unwrap());
    dm.halt().unwrap();
    dm.dmi_mut().path_index = 1;
    dm.set_ebreak_entry(true, false, false).unwrap();
    dm.resume().unwrap();
    assert_eq!((dm.read_csr(DPC).unwrap(), dm.halt_cause().unwrap()), (RAM_BASE + 0x20, HaltCause::Ebreak));
    dm.write_csr(DPC, RAM_BASE + 0x24).unwrap();
    dm.resume().unwrap();
    assert!(!dm.is_halted().unwrap());
    assert_eq!(dm.dmi_mut().path_index, 3);
}

#[test]
fn the_watchdog_resets_the_chip_when_the_hart_is_held_past_its_limit_unless_it_is_stopped() {
    const WDT: u32 = 0x6000_8048;
    let config = Config { bus: Some(false), watchdog: Some(Watchdog { address: WDT, limit: 20 }), ..Config::new() };
    let mut dm = halted_dm(config.clone());
    for _ in 0..30 {
        let _ = dm.status().unwrap();
    }
    let model = dm.dmi_mut();
    assert_eq!(model.watchdog_resets, 1, "held unguarded past the limit");
    assert!(model.havereset && model.stale && !model.halted, "running while the module reports it halted");
    assert_eq!(model.dpc, RESET_PC);

    let mut dm = halted_dm(config);
    dm.write_word(WDT, 0).unwrap();
    for _ in 0..100 {
        let _ = dm.status().unwrap();
    }
    assert_eq!(dm.read_word(WDT).unwrap(), 0);
    dm.write_word(WDT, 1).unwrap();
    dm.resume().unwrap();
    let model = dm.dmi_mut();
    assert_eq!(model.watchdog_resets, 0);
    assert!(model.most_unguarded < 20, "halted at most {} accesses with it running", model.most_unguarded);
    assert!(model.watchdog_running);
}

/// A Debug Module that loses the hart's `a0`, and for a write its `s0`, when a command ends in an
/// exception, as an ESP32-C6's does, over a hart with four `mcontrol` triggers and no `tinfo`, as
/// the C6's: halted, each general register holding a value of its own.
fn losing_dm(config: Config) -> Dm<Model> {
    let mut dm = halted_dm(Config { triggers: Triggers::MatchOnly(4), loses_registers_on_exception: true, ..config });
    dm.dmi_mut().gprs = patterned();
    dm
}

/// Each general register's own value, `x0` zero.
fn patterned() -> [u32; 32] {
    core::array::from_fn(|n| if n == 0 { 0 } else { 0x5A00_0000 | ((n as u32) << 8) | n as u32 })
}

#[test]
fn a_command_that_ends_in_an_exception_leaves_every_register_as_it_was() {
    let exception = Some(DmError::AbstractCommand(cmderr::EXCEPTION));
    let mut dm = losing_dm(Config::new());
    assert_eq!(dm.read_csr(TINFO).err(), exception, "a read of a CSR the hart lacks");
    assert_eq!(dm.write_csr(TINFO, 0x1234).err(), exception, "a write of one");
    assert_eq!(dm.read_register(crate::fpr(0)).err(), exception, "a floating-point register, on a hart with none");
    assert_eq!(dm.write_register(crate::fpr(1), 0x1234).err(), exception);
    assert_eq!(dm.write_csr(MHARTID, 1).err(), exception, "a write of a CSR its number makes read-only");
    let nowhere = RAM_BASE + RAM_LEN as u32;
    assert_eq!(dm.read_memory_by_program(nowhere, AccessSize::Halfword).err(), exception, "a program that faults");
    assert_eq!(dm.write_memory_by_program(nowhere, 0x1234, AccessSize::Word).err(), exception);
    let mut block = [0; 4];
    assert_eq!(dm.read_memory_block_by_program(nowhere, &mut block).err(), exception);
    assert_eq!(dm.write_memory_block_by_program(nowhere, &block).err(), exception);
    let model = dm.dmi_mut();
    assert_eq!(model.exceptions, 9, "each command raised one");
    assert_eq!(model.gprs, patterned());
    let mut dm = halted_dm(Config { loses_registers_on_exception: true, ..Config::new() });
    dm.dmi_mut().gprs = patterned();
    assert_eq!(dm.triggers(), Ok(Vec::new()));
    let model = dm.dmi_mut();
    assert_eq!((model.exceptions, model.gprs), (1, patterned()));
    let mut dm = losing_dm(Config { abstract_csr: false, ..Config::new() });
    assert_eq!(dm.read_csr(TINFO).err(), exception);
    assert_eq!(dm.write_csr(TINFO, 0x1234).err(), exception);
    let model = dm.dmi_mut();
    assert_eq!(model.exceptions, 2);
    assert_eq!(model.gprs, patterned());
}

#[test]
fn tinfo_is_asked_once_a_hart_where_it_raises_an_exception() {
    let mut dm = losing_dm(Config::new());
    let found = dm.triggers().unwrap();
    assert_eq!(found.len(), 4);
    assert!(found.iter().all(|trigger| trigger.supports(2) && !trigger.supports(6)), "types from tdata1");
    dm.set_breakpoint(0, 0x4200_0010).unwrap();
    dm.set_breakpoint(3, 0x4200_0020).unwrap();
    assert!(!dm.trigger_in_use(1).unwrap());
    assert!(!dm.trigger_hit(0).unwrap());
    dm.clear_trigger(0).unwrap();
    dm.clear_trigger_hit(3).unwrap();
    assert_eq!(dm.triggers().unwrap(), found, "listed again, the same");
    let model = dm.dmi_mut();
    assert_eq!(model.exceptions, 1, "tinfo's one read");
    assert_eq!(model.gprs, patterned());
    assert_eq!(model.tdata2[3], 0x4200_0020);
    let mut dm = halted_dm(Config { triggers: Triggers::Both(4), loses_registers_on_exception: true, ..Config::new() });
    dm.dmi_mut().gprs = patterned();
    assert_eq!(dm.triggers().unwrap().len(), 4);
    dm.set_breakpoint(1, 0x4200_0010).unwrap();
    let model = dm.dmi_mut();
    assert_eq!((model.exceptions, model.gprs), (0, patterned()));
}

#[test]
fn only_a_register_the_hart_may_lack_costs_the_two_reads_that_guard_it() {
    /// The DMI accesses one read of CSR `n` takes.
    fn cost(dm: &mut Dm<Model>, n: u16) -> u64 {
        let before = dm.dmi_mut().accesses;
        dm.read_csr(n).unwrap();
        dm.dmi_mut().accesses - before
    }
    let mut dm = losing_dm(Config::new());
    let before = dm.dmi_mut().accesses;
    dm.read_gpr(10).unwrap();
    let one = dm.dmi_mut().accesses - before;
    assert_eq!(cost(&mut dm, TSELECT), 3 * one);
    for csr in [DPC, crate::DCSR, MSTATUS, MHARTID, TSELECT, TDATA1, TDATA2] {
        assert_eq!(cost(&mut dm, csr), one, "CSR {csr:#x}");
    }
    assert_eq!(cost(&mut dm, MCYCLE), 3 * one, "a CSR the hart may lack");
    assert_eq!(dm.dmi_mut().exceptions, 0);
    let mut dm = halted_dm(Config { triggers: Triggers::Both(4), loses_registers_on_exception: true, ..Config::new() });
    dm.triggers().unwrap();
    assert_eq!(cost(&mut dm, TINFO), one);
}

#[test]
fn a_gated_block_reads_the_last_word_it_gave_and_drops_writes_until_its_clock_is_on() {
    const CONTROL: u32 = RAM_BASE + 0x380;
    const BLOCK: u32 = RAM_BASE + 0x100;
    let gate = ClockGate { control: CONTROL, bit: 1, block: BLOCK, len: 0x100, reads: 0x8400_8000 };
    let mut dm = halted_dm(Config { bus: Some(false), gates: vec![gate], ..Config::new() });
    let model = dm.dmi_mut();
    assert!(model.store(CONTROL, 0x0000_0800, 4));
    model.stores = Some(Vec::new());
    assert_eq!(dm.read_bus(BLOCK + 0xF8, AccessSize::Word), Ok(0x8400_8000));
    assert_eq!(dm.read_memory_by_program(BLOCK + 0x48, AccessSize::Word), Ok(0x8400_8000));
    assert_eq!(dm.read_memory_by_program(BLOCK + 0x49, AccessSize::Byte), Ok(0x80));
    assert_eq!(dm.write_memory_by_program(BLOCK + 0x48, 0x8010_4000, AccessSize::Word), Ok(()));
    assert_eq!(dm.write_bus(BLOCK + 0x64, 0x50D8_3AA1, AccessSize::Word), Ok(()));
    dm.write_memory_by_program(CONTROL, 0x0000_0801, AccessSize::Word).unwrap();
    assert_eq!(dm.read_bus(BLOCK + 0x48, AccessSize::Word), Ok(0));
    assert_eq!(dm.read_memory_by_program(BLOCK + 0x64, AccessSize::Word), Ok(0));
    dm.write_memory_by_program(BLOCK + 0x48, 0x8010_4000, AccessSize::Word).unwrap();
    dm.write_bus(BLOCK + 0xF8, 0x0220_9142, AccessSize::Word).unwrap();
    assert_eq!(dm.read_memory_by_program(BLOCK + 0xF8, AccessSize::Word), Ok(0x0220_9142));
    assert_eq!(dm.read_bus(BLOCK + 0x48, AccessSize::Word), Ok(0x8010_4000));
    dm.write_bus(CONTROL, 0x0000_0800, AccessSize::Word).unwrap();
    assert_eq!(dm.read_bus(BLOCK + 0xF8, AccessSize::Word), Ok(0x8010_4000));
    assert_eq!(dm.read_memory_by_program(BLOCK + 0x64, AccessSize::Word), Ok(0x8010_4000));
    assert_eq!(dm.dmi_mut().load(BLOCK, 4), Some(0x8010_4000));
    assert_eq!(dm.read_bus(BLOCK - 4, AccessSize::Word), Ok(0));
    assert_eq!(dm.read_bus(BLOCK + 0x100, AccessSize::Word), Ok(0));
    let model = dm.dmi_mut();
    assert_eq!((model.load_ram(BLOCK + 0x48, 4), model.load_ram(BLOCK + 0xF8, 4)), (Some(0x8010_4000), Some(0x0220_9142)));
    dm.write_bus(CONTROL, 0x0000_0801, AccessSize::Word).unwrap();
    assert_eq!(dm.read_memory_by_program(BLOCK + 0xF8, AccessSize::Word), Ok(0x0220_9142));
    dm.write_bus(CONTROL, 0x0000_0800, AccessSize::Word).unwrap();
    assert_eq!(dm.read_bus(BLOCK + 0x48, AccessSize::Word), Ok(0x0220_9142));
    let model = dm.dmi_mut();
    let written: Vec<(u32, u32)> = vec![
        (BLOCK + 0x48, 0x8010_4000),
        (BLOCK + 0x64, 0x50D8_3AA1),
        (CONTROL, 0x0000_0801),
        (BLOCK + 0x48, 0x8010_4000),
        (BLOCK + 0xF8, 0x0220_9142),
        (CONTROL, 0x0000_0800),
        (CONTROL, 0x0000_0801),
        (CONTROL, 0x0000_0800),
    ];
    assert_eq!(model.stores.as_deref(), Some(written.as_slice()), "every write kept in order, the dropped ones too");
}

use super::*;

/// IOP com `code` na RAM a partir de 0x1000 e o PC lá.
fn iop_with(code: &[u32]) -> (Iop, Bus) {
    let mut bus = Bus::new();
    for (i, w) in code.iter().enumerate() {
        bus.iop_write32(0x1000 + 4 * i as u32, *w);
    }
    let mut iop = Iop::new();
    iop.jump_to(0x1000);
    (iop, bus)
}

fn run(iop: &mut Iop, bus: &mut Bus, n: usize) {
    for _ in 0..n {
        iop.step(bus).expect("opcode conhecido");
    }
}

#[test]
fn arithmetic_and_store_load() {
    // addiu t0,zero,5 ; lui t1,0x8000 ; sw t0,0x200(t1) ; lw t2,0x200(t1)
    let (mut iop, mut bus) = iop_with(&[0x2408_0005, 0x3C09_8000, 0xAD28_0200, 0x8D2A_0200]);
    run(&mut iop, &mut bus, 4);
    assert_eq!(iop.gpr[10], 5);
    assert_eq!(bus.iop_ram32(0x200), 5);
}

#[test]
fn branch_executes_delay_slot() {
    // beq zero,zero,+2 ; addiu t0,zero,1 ; addiu t0,zero,2 ; addiu t1,zero,3
    let (mut iop, mut bus) = iop_with(&[0x1000_0002, 0x2408_0001, 0x2408_0002, 0x2409_0003]);
    run(&mut iop, &mut bus, 3);
    assert_eq!(iop.gpr[8], 1);
    assert_eq!(iop.gpr[9], 3);
}

#[test]
fn syscall_enters_handler_and_rfe_restores() {
    // syscall
    let (mut iop, mut bus) = iop_with(&[0x0000_000C]);
    iop.cop0[COP0_STATUS] = 0x1; // IEc, BEV=0
    run(&mut iop, &mut bus, 1);
    assert_eq!(iop.pc, 0x8000_0080);
    assert_eq!(iop.cop0[COP0_EPC], 0x1000);
    assert_eq!((iop.cop0[COP0_CAUSE] >> 2) & 31, 8);
    assert_eq!(iop.cop0[COP0_STATUS] & 0x3F, 0x4);
    // rfe no tratador
    bus.iop_write32(0x80, 0x4200_0010);
    run(&mut iop, &mut bus, 1);
    assert_eq!(iop.cop0[COP0_STATUS] & 0x3F, 0x1);
}

#[test]
fn isolated_cache_drops_stores() {
    // sw t0,0(zero)
    let (mut iop, mut bus) = iop_with(&[0xAC08_0000]);
    iop.gpr[8] = 0xFFFF_FFFF;
    iop.cop0[COP0_STATUS] = STATUS_ISC;
    run(&mut iop, &mut bus, 1);
    assert_eq!(bus.iop_ram32(0), 0);
}

#[test]
fn interrupt_taken_when_enabled() {
    let (mut iop, _bus) = iop_with(&[0]);
    iop.cop0[COP0_STATUS] = 0x401;
    assert!(iop.poll_interrupts(true));
    assert_eq!(iop.pc, 0x8000_0080);
    assert_eq!(iop.cop0[COP0_EPC], 0x1000);
}

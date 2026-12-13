use super::*;

const BASE: u32 = 0x0010_0000;

fn run(code: &[u32], steps: usize) -> (Cpu, Bus) {
    let mut bus = Bus::new();
    for (i, w) in code.iter().enumerate() {
        bus.write32(BASE + 4 * i as u32, *w);
    }
    let mut cpu = Cpu::new(BASE);
    for _ in 0..steps {
        cpu.step(&mut bus).expect("step");
    }
    (cpu, bus)
}

// Montador mínimo para deixar os testes legíveis.
fn i_type(op: u32, rs: u32, rt: u32, imm: u16) -> u32 {
    (op << 26) | (rs << 21) | (rt << 16) | u32::from(imm)
}
fn r_type(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
    (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | funct
}
fn addiu(rt: u32, rs: u32, imm: i16) -> u32 {
    i_type(0x09, rs, rt, imm as u16)
}
const NOP: u32 = 0;

#[test]
fn addiu_sign_extends() {
    let (cpu, _) = run(&[addiu(8, 0, -1)], 1);
    assert_eq!(cpu.r(8), u64::MAX);
}

#[test]
fn r0_stays_zero() {
    let (cpu, _) = run(&[addiu(0, 0, 5)], 1);
    assert_eq!(cpu.r(0), 0);
}

#[test]
fn lui_ori_build_constant() {
    let (cpu, _) = run(&[i_type(0x0F, 0, 8, 0x1234), i_type(0x0D, 8, 8, 0x5678)], 2);
    assert_eq!(cpu.r(8), 0x1234_5678);
}

#[test]
fn branch_executes_delay_slot() {
    // beq r0, r0, +2 ; addiu t0, 1 (slot) ; addiu t1, 1 (pulada) ; addiu t2, 1
    let code = [
        i_type(0x04, 0, 0, 2),
        addiu(8, 0, 1),
        addiu(9, 0, 1),
        addiu(10, 0, 1),
    ];
    let (cpu, _) = run(&code, 3);
    assert_eq!((cpu.r(8), cpu.r(9), cpu.r(10)), (1, 0, 1));
}

#[test]
fn likely_branch_not_taken_nullifies_slot() {
    // beql r0, t0(=1), x ; addiu t1, 1 (anulada) ; addiu t2, 1
    let code = [
        addiu(8, 0, 1),
        i_type(0x14, 0, 8, 4),
        addiu(9, 0, 1),
        addiu(10, 0, 1),
    ];
    let (cpu, _) = run(&code, 3);
    assert_eq!((cpu.r(9), cpu.r(10)), (0, 1));
}

#[test]
fn jal_links_past_delay_slot() {
    let target = (BASE + 0x100) >> 2;
    let (cpu, _) = run(&[(0x03 << 26) | target, NOP], 2);
    assert_eq!(cpu.r(31), u64::from(BASE + 8));
    assert_eq!(cpu.pc, BASE + 0x100);
}

#[test]
fn store_and_load_word() {
    let code = [
        addiu(8, 0, 0x7F),
        i_type(0x2B, 0, 8, 0x1000),
        i_type(0x23, 0, 9, 0x1000),
    ];
    let (cpu, mut bus) = run(&code, 3);
    assert_eq!(bus.read32(0x1000), 0x7F);
    assert_eq!(cpu.r(9), 0x7F);
}

#[test]
fn lq_sq_move_128_bits() {
    let mut bus = Bus::new();
    bus.write128(0x2000, 0x0011_2233_4455_6677_8899_AABB_CCDD_EEFF);
    bus.write32(BASE, i_type(0x1E, 0, 8, 0x2008)); // lq ignora os 4 bits baixos
    bus.write32(BASE + 4, i_type(0x1F, 0, 8, 0x3000));
    let mut cpu = Cpu::new(BASE);
    cpu.step(&mut bus).expect("lq");
    cpu.step(&mut bus).expect("sq");
    assert_eq!(
        bus.read128(0x3000),
        0x0011_2233_4455_6677_8899_AABB_CCDD_EEFF
    );
}

#[test]
fn mult_writes_lo_hi_and_rd() {
    let code = [addiu(8, 0, -3), addiu(9, 0, 7), r_type(8, 9, 10, 0, 0x18)];
    let (cpu, _) = run(&code, 3);
    assert_eq!(cpu.lo as i64, -21);
    assert_eq!(cpu.hi as i64, -1);
    assert_eq!(cpu.r(10) as i64, -21);
}

#[test]
fn div_by_zero_does_not_panic() {
    let code = [addiu(8, 0, 5), r_type(8, 0, 0, 0, 0x1A)];
    let (cpu, _) = run(&code, 2);
    assert_eq!(cpu.lo, u64::MAX);
    assert_eq!(cpu.hi, 5);
}

#[test]
fn dsll32_shifts_64_bits() {
    let code = [addiu(8, 0, 1), r_type(0, 8, 9, 0, 0x3C)];
    let (cpu, _) = run(&code, 2);
    assert_eq!(cpu.r(9), 1 << 32);
}

#[test]
fn syscall_traps_with_v1_number() {
    let mut bus = Bus::new();
    bus.write32(BASE, addiu(3, 0, 0x3C));
    bus.write32(BASE + 4, 0x0000_000C);
    let mut cpu = Cpu::new(BASE);
    cpu.step(&mut bus).expect("addiu");
    assert_eq!(
        cpu.step(&mut bus),
        Err(Trap::Syscall {
            pc: BASE + 4,
            number: 0x3C
        })
    );
    assert_eq!(cpu.pc, BASE + 4);
}

#[test]
fn unknown_opcode_reports_unimplemented() {
    let mut bus = Bus::new();
    bus.write32(BASE, 0x3B << 26);
    let mut cpu = Cpu::new(BASE);
    assert_eq!(
        cpu.step(&mut bus),
        Err(Trap::Unimplemented {
            pc: BASE,
            opcode: 0x3B << 26
        })
    );
}

#[test]
fn unaligned_lwl_lwr_pair_reads_word() {
    let mut bus = Bus::new();
    bus.write_bytes(0x1000, &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
    // lwr t0, 1(r0) ; lwl t0, 4(r0) -> palavra em 0x1001
    bus.write32(BASE, i_type(0x26, 0, 8, 0x1001));
    bus.write32(BASE + 4, i_type(0x22, 0, 8, 0x1004));
    let mut cpu = Cpu::new(BASE);
    cpu.step(&mut bus).expect("lwr");
    cpu.step(&mut bus).expect("lwl");
    assert_eq!(cpu.r(8) as u32, 0x5544_3322);
}

#[test]
fn unaligned_swl_swr_pair_writes_word() {
    let mut bus = Bus::new();
    let code = [
        i_type(0x0F, 0, 8, 0xAABB),
        i_type(0x0D, 8, 8, 0xCCDD),
        i_type(0x2E, 0, 8, 0x1001),
        i_type(0x2A, 0, 8, 0x1004),
    ];
    for (i, w) in code.iter().enumerate() {
        bus.write32(BASE + 4 * i as u32, *w);
    }
    let mut cpu = Cpu::new(BASE);
    for _ in 0..4 {
        cpu.step(&mut bus).expect("step");
    }
    assert_eq!(bus.read32(0x1000), 0xBBCC_DD00);
    assert_eq!(bus.read8(0x1004), 0xAA);
}

#[test]
fn fpu_add_and_compare() {
    let mut bus = Bus::new();
    let mut cpu = Cpu::new(BASE);
    cpu.fpr[1] = 1.5f32.to_bits();
    cpu.fpr[2] = 2.0f32.to_bits();
    // add.s f3, f1, f2 ; c.lt.s f1, f2
    bus.write32(
        BASE,
        (0x11 << 26) | (0x10 << 21) | (2 << 16) | (1 << 11) | (3 << 6),
    );
    bus.write32(
        BASE + 4,
        (0x11 << 26) | (0x10 << 21) | (2 << 16) | (1 << 11) | 0x34,
    );
    cpu.step(&mut bus).expect("add.s");
    cpu.step(&mut bus).expect("c.lt.s");
    assert_eq!(f32::from_bits(cpu.fpr[3]), 3.5);
    assert_ne!(cpu.fcr31 & (1 << 23), 0);
}

#[test]
fn padduw_saturates_each_lane() {
    let mut bus = Bus::new();
    let mut cpu = Cpu::new(BASE);
    cpu.gpr[1] = (u128::from(u32::MAX) << 96) | 5;
    cpu.gpr[2] = (1u128 << 96) | 7;
    bus.write32(
        BASE,
        0x7000_0028 | (1 << 21) | (2 << 16) | (3 << 11) | (0x10 << 6),
    );
    cpu.step(&mut bus).expect("padduw");
    assert_eq!(cpu.gpr[3], (u128::from(u32::MAX) << 96) | 12);
}

#[test]
fn por_with_zero_regs_clears_128_bits() {
    let mut bus = Bus::new();
    let mut cpu = Cpu::new(BASE);
    cpu.gpr[4] = u128::MAX;
    bus.write32(BASE, 0x7000_0029 | (4 << 11) | (0x12 << 6));
    cpu.step(&mut bus).expect("por");
    assert_eq!(cpu.gpr[4], 0);
}

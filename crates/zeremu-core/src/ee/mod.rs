//! Emotion Engine: interpretador do núcleo R5900 (MIPS III + parte do MIPS IV e da FPU).
//!
//! Cobre o conjunto inteiro comum, cargas/stores (incluindo `lq`/`sq` de 128 bits), COP0 básico
//! e a FPU de precisão simples. Instruções MMI, VU0 macro e TLB ainda param a execução com
//! [`Trap::Unimplemented`].

mod fpu;
pub mod jit;
mod mmi;
#[cfg(test)]
mod tests;

use crate::bus::Bus;
use crate::tlb::TlbEntry;

/// Motivo pelo qual um passo não terminou normalmente.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trap {
    /// `syscall`; o número fica em `$v1`.
    Syscall {
        pc: u32,
        number: u32,
    },
    Break {
        pc: u32,
    },
    /// Opcode ainda não emulado.
    Unimplemented {
        pc: u32,
        opcode: u32,
    },
    /// Overflow aritmético em `add`/`sub`/`addi`.
    Overflow {
        pc: u32,
    },
}

/// Nomes ABI dos registradores, para logs e depuração.
pub const GPR_NAMES: [&str; 32] = [
    "zero", "at", "v0", "v1", "a0", "a1", "a2", "a3", "t0", "t1", "t2", "t3", "t4", "t5", "t6",
    "t7", "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "t8", "t9", "k0", "k1", "gp", "sp", "fp",
    "ra",
];

/// Estado do R5900.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Cpu {
    /// Registradores de 128 bits (as instruções comuns usam os 64 de baixo).
    pub gpr: [u128; 32],
    pub pc: u32,
    pub next_pc: u32,
    pub hi: u64,
    pub lo: u64,
    /// HI/LO do pipeline 1 (`mult1`, `div1`, `mfhi1`...).
    pub hi1: u64,
    pub lo1: u64,
    /// Registrador SA (deslocamento de `qfsrv`).
    pub sa: u32,
    /// O VU0, usado pelo EE em modo macro (COP2).
    pub vu0: crate::vu::Vu,
    /// A próxima instrução está no slot de atraso de um desvio.
    pub in_slot: bool,
    cur_pc: u32,
    cur_slot: bool,
    pub cop0: [u32; 32],
    pub fpr: [u32; 32],
    pub fcr31: u32,
    pub acc: u32,
    /// Instruções executadas.
    pub cycles: u64,
    /// Instruções macro do VU0 executadas.
    pub vu0_macro_skipped: u64,
    /// Últimos PCs executados (para depuração).
    #[serde(with = "serde_big_array::BigArray")]
    pub history: [u32; 64],
}

impl Default for Cpu {
    fn default() -> Self {
        Self::new(0xBFC0_0000)
    }
}

#[inline]
fn sext16(v: u32) -> u64 {
    i64::from(v as u16 as i16) as u64
}

#[inline]
fn sext32(v: u32) -> u64 {
    i64::from(v as i32) as u64
}

/// Campos de uma instrução.
#[derive(Clone, Copy)]
struct Op(u32);

impl Op {
    fn op(self) -> u32 {
        self.0 >> 26
    }
    fn rs(self) -> usize {
        ((self.0 >> 21) & 31) as usize
    }
    fn rt(self) -> usize {
        ((self.0 >> 16) & 31) as usize
    }
    fn rd(self) -> usize {
        ((self.0 >> 11) & 31) as usize
    }
    fn sa(self) -> u32 {
        (self.0 >> 6) & 31
    }
    fn funct(self) -> u32 {
        self.0 & 63
    }
    fn imm(self) -> u32 {
        self.0 & 0xFFFF
    }
    fn simm(self) -> u64 {
        sext16(self.0)
    }
}

const COP0_INDEX: usize = 0;
const COP0_ENTRYLO0: usize = 2;
const COP0_ENTRYLO1: usize = 3;
const COP0_PAGEMASK: usize = 5;
const COP0_COUNT: usize = 9;
const COP0_ENTRYHI: usize = 10;
const COP0_COMPARE: usize = 11;
const COP0_STATUS: usize = 12;
const COP0_CAUSE: usize = 13;
const COP0_EPC: usize = 14;
const COP0_PRID: usize = 15;
const COP0_ERROREPC: usize = 30;

impl Cpu {
    /// CPU com o PC em `entry`.
    #[must_use]
    pub fn new(entry: u32) -> Self {
        let mut cop0 = [0u32; 32];
        cop0[COP0_PRID] = 0x2E20; // R5900, revisão usada nos PS2 de série
        cop0[COP0_STATUS] = 0x7000_0000; // COP0/1/2 utilizáveis
        Self {
            gpr: [0; 32],
            pc: entry,
            next_pc: entry.wrapping_add(4),
            hi: 0,
            lo: 0,
            hi1: 0,
            lo1: 0,
            sa: 0,
            vu0: crate::vu::Vu::new(0x1000, 0x1000),
            in_slot: false,
            cur_pc: entry,
            cur_slot: false,
            cop0,
            fpr: [0; 32],
            fcr31: 0,
            acc: 0,
            cycles: 0,
            vu0_macro_skipped: 0,
            history: [0; 64],
        }
    }

    /// Salta para `addr` (sem slot de atraso).
    pub fn jump_to(&mut self, addr: u32) {
        self.pc = addr;
        self.next_pc = addr.wrapping_add(4);
    }

    /// Entra no tratador de exceção do kernel pela instrução que acabou de falhar em [`Cpu::step`].
    /// `code` é o ExcCode do registrador Cause (8 = syscall, 9 = break, 12 = overflow).
    pub fn exception(&mut self, code: u32) {
        self.enter_exception(code, self.cur_pc, self.cur_slot);
    }

    /// Atualiza as linhas de interrupção (INT0 = INTC, INT1 = DMAC) e entra no tratador se
    /// a interrupção estiver habilitada. Devolve `true` se entrou.
    pub fn poll_interrupts(&mut self, int0: bool, int1: bool) -> bool {
        let cause =
            (self.cop0[COP0_CAUSE] & !0xC00) | (u32::from(int0) << 10) | (u32::from(int1) << 11);
        self.cop0[COP0_CAUSE] = cause;
        let status = self.cop0[COP0_STATUS];
        let enabled = status & 1 != 0 && status & (1 << 16) != 0 && status & 6 == 0;
        if enabled && cause & status & 0xFC00 != 0 {
            self.enter_exception(0, self.pc, self.in_slot);
            true
        } else {
            false
        }
    }

    fn enter_exception(&mut self, code: u32, pc: u32, slot: bool) {
        let status = self.cop0[COP0_STATUS];
        let mut cause = self.cop0[COP0_CAUSE] & !(0x7C | (1 << 31));
        cause |= code << 2;
        if status & 2 == 0 {
            self.cop0[COP0_EPC] = if slot { pc.wrapping_sub(4) } else { pc };
            if slot {
                cause |= 1 << 31;
            }
        }
        self.cop0[COP0_CAUSE] = cause;
        self.cop0[COP0_STATUS] = status | 2;
        let base = if status & (1 << 22) != 0 {
            0xBFC0_0200
        } else {
            0x8000_0000
        };
        self.in_slot = false;
        self.jump_to(base + if code == 0 { 0x200 } else { 0x180 });
    }

    /// Valor de 64 bits de um registrador.
    #[inline]
    #[must_use]
    pub fn r(&self, i: usize) -> u64 {
        self.gpr[i] as u64
    }

    /// Escreve os 64 bits de baixo e preserva os de cima (r0 continua zero).
    #[inline]
    pub fn set(&mut self, i: usize, v: u64) {
        if i != 0 {
            self.gpr[i] = (self.gpr[i] & !u128::from(u64::MAX)) | u128::from(v);
        }
    }

    #[inline]
    fn r32(&self, i: usize) -> u32 {
        self.gpr[i] as u32
    }

    fn branch(&mut self, cond: bool, op: Op) {
        self.in_slot = true;
        if cond {
            self.next_pc = self.pc.wrapping_add((op.simm() as u32) << 2);
        }
    }

    /// Branch "likely": quando não salta, anula o slot de atraso.
    fn branch_likely(&mut self, cond: bool, op: Op) {
        if cond {
            self.branch(true, op);
        } else {
            self.pc = self.next_pc;
            self.next_pc = self.pc.wrapping_add(4);
        }
    }

    /// Executa uma instrução.
    ///
    /// # Errors
    /// [`Trap`] quando a instrução gera exceção ou ainda não é emulada; o PC fica na instrução.
    pub fn step(&mut self, bus: &mut Bus) -> Result<(), Trap> {
        let pc = self.pc;
        self.cur_pc = pc;
        self.cur_slot = std::mem::take(&mut self.in_slot);
        self.history[(self.cycles & 63) as usize] = pc;
        let op = Op(bus.read32(pc));
        self.pc = self.next_pc;
        self.next_pc = self.pc.wrapping_add(4);
        self.cycles += 1;
        let count = self.cop0[COP0_COUNT].wrapping_add(1);
        self.cop0[COP0_COUNT] = count;
        if count == self.cop0[COP0_COMPARE] {
            self.cop0[COP0_CAUSE] |= 1 << 15;
        }
        let res = self.exec(op, pc, bus);
        if res.is_err() {
            // Volta para a instrução que falhou.
            self.pc = pc;
            self.next_pc = pc.wrapping_add(4);
            self.in_slot = self.cur_slot;
        }
        res
    }

    fn unimpl(pc: u32, op: Op) -> Result<(), Trap> {
        Err(Trap::Unimplemented { pc, opcode: op.0 })
    }

    #[allow(
        clippy::too_many_lines,
        reason = "um match por opcode é a forma mais legível de um decodificador"
    )]
    fn exec(&mut self, op: Op, pc: u32, bus: &mut Bus) -> Result<(), Trap> {
        let (rs, rt) = (op.rs(), op.rt());
        let ea = self.r32(rs).wrapping_add(op.simm() as u32);
        match op.op() {
            0x00 => return self.special(op, pc),
            0x01 => return self.regimm(op, pc),
            0x02 => {
                self.in_slot = true;
                self.next_pc = (self.pc & 0xF000_0000) | ((op.0 & 0x03FF_FFFF) << 2);
            }
            0x03 => {
                self.in_slot = true;
                self.set(31, u64::from(pc.wrapping_add(8)));
                self.next_pc = (self.pc & 0xF000_0000) | ((op.0 & 0x03FF_FFFF) << 2);
            }
            0x04 => self.branch(self.r(rs) == self.r(rt), op),
            0x05 => self.branch(self.r(rs) != self.r(rt), op),
            0x06 => self.branch(self.r(rs) as i64 <= 0, op),
            0x07 => self.branch(self.r(rs) as i64 > 0, op),
            0x08 => {
                let (v, o) = (self.r32(rs) as i32).overflowing_add(op.simm() as i32);
                if o {
                    return Err(Trap::Overflow { pc });
                }
                self.set(rt, sext32(v as u32));
            }
            0x09 => self.set(rt, sext32(self.r32(rs).wrapping_add(op.simm() as u32))),
            0x0A => self.set(rt, u64::from((self.r(rs) as i64) < op.simm() as i64)),
            0x0B => self.set(rt, u64::from(self.r(rs) < op.simm())),
            0x0C => self.set(rt, self.r(rs) & u64::from(op.imm())),
            0x0D => self.set(rt, self.r(rs) | u64::from(op.imm())),
            0x0E => self.set(rt, self.r(rs) ^ u64::from(op.imm())),
            0x0F => self.set(rt, sext32(op.imm() << 16)),
            0x10 => return self.cop0_op(op, pc, bus),
            0x12 => return self.cop2_op(op, pc, bus),
            0x36 => {
                bus.vu0_follow(&mut self.vu0, self.cycles);
                let v = bus.read128(ea & !15);
                self.vu0.set_vf_bits(rt, v);
            }
            0x3E => {
                bus.vu0_follow(&mut self.vu0, self.cycles);
                bus.write128(ea & !15, self.vu0.vf_bits(rt));
            }
            0x11 => return self.cop1_op(op, pc),
            0x14 => self.branch_likely(self.r(rs) == self.r(rt), op),
            0x15 => self.branch_likely(self.r(rs) != self.r(rt), op),
            0x16 => self.branch_likely(self.r(rs) as i64 <= 0, op),
            0x17 => self.branch_likely(self.r(rs) as i64 > 0, op),
            0x18 => {
                let (v, o) = (self.r(rs) as i64).overflowing_add(op.simm() as i64);
                if o {
                    return Err(Trap::Overflow { pc });
                }
                self.set(rt, v as u64);
            }
            0x19 => self.set(rt, self.r(rs).wrapping_add(op.simm())),
            0x1A => self.ldl(rt, ea, bus),
            0x1B => self.ldr(rt, ea, bus),
            0x1E => {
                let v = bus.read128(ea & !15);
                if rt != 0 {
                    self.gpr[rt] = v;
                }
            }
            0x1F => bus.write128(ea & !15, self.gpr[rt]),
            0x20 => self.set(rt, i64::from(bus.read8(ea) as i8) as u64),
            0x21 => self.set(rt, sext16(u32::from(bus.read16(ea)))),
            0x22 => self.lwl(rt, ea, bus),
            0x23 => self.set(rt, sext32(bus.read32(ea))),
            0x24 => self.set(rt, u64::from(bus.read8(ea))),
            0x25 => self.set(rt, u64::from(bus.read16(ea))),
            0x26 => self.lwr(rt, ea, bus),
            0x27 => self.set(rt, u64::from(bus.read32(ea))),
            0x28 => bus.write8(ea, self.r(rt) as u8),
            0x29 => bus.write16(ea, self.r(rt) as u16),
            0x2A => self.swl(rt, ea, bus),
            0x2B => bus.write32(ea, self.r32(rt)),
            0x2C => self.sdl(rt, ea, bus),
            0x2D => self.sdr(rt, ea, bus),
            0x2E => self.swr(rt, ea, bus),
            0x2F | 0x33 => {} // cache, pref
            0x31 => self.fpr[rt] = bus.read32(ea),
            0x37 => self.set(rt, bus.read64(ea)),
            0x39 => bus.write32(ea, self.fpr[rt]),
            0x3F => bus.write64(ea, self.r(rt)),
            0x1C => return self.mmi(op, pc),
            _ => return Self::unimpl(pc, op),
        }
        Ok(())
    }

    fn special(&mut self, op: Op, pc: u32) -> Result<(), Trap> {
        let (rs, rt, rd, sa) = (op.rs(), op.rt(), op.rd(), op.sa());
        match op.funct() {
            0x00 => self.set(rd, sext32(self.r32(rt) << sa)),
            0x02 => self.set(rd, sext32(self.r32(rt) >> sa)),
            0x03 => self.set(rd, sext32(((self.r32(rt) as i32) >> sa) as u32)),
            0x04 => self.set(rd, sext32(self.r32(rt) << (self.r32(rs) & 31))),
            0x06 => self.set(rd, sext32(self.r32(rt) >> (self.r32(rs) & 31))),
            0x07 => self.set(
                rd,
                sext32(((self.r32(rt) as i32) >> (self.r32(rs) & 31)) as u32),
            ),
            0x08 => {
                self.in_slot = true;
                self.next_pc = self.r32(rs);
            }
            0x09 => {
                self.in_slot = true;
                let target = self.r32(rs);
                self.set(rd, u64::from(pc.wrapping_add(8)));
                self.next_pc = target;
            }
            0x0A => {
                if self.r(rt) == 0 {
                    self.set(rd, self.r(rs));
                }
            }
            0x0B => {
                if self.r(rt) != 0 {
                    self.set(rd, self.r(rs));
                }
            }
            0x0C => {
                return Err(Trap::Syscall {
                    pc,
                    number: self.r32(3),
                });
            }
            0x0D => return Err(Trap::Break { pc }),
            0x0F => {} // sync
            0x10 => self.set(rd, self.hi),
            0x11 => self.hi = self.r(rs),
            0x12 => self.set(rd, self.lo),
            0x13 => self.lo = self.r(rs),
            0x14 => self.set(rd, self.r(rt) << (self.r(rs) & 63)),
            0x16 => self.set(rd, self.r(rt) >> (self.r(rs) & 63)),
            0x17 => self.set(rd, ((self.r(rt) as i64) >> (self.r(rs) & 63)) as u64),
            0x18 => {
                // No R5900 `mult` também escreve rd.
                let p = i64::from(self.r32(rs) as i32) * i64::from(self.r32(rt) as i32);
                self.lo = sext32(p as u32);
                self.hi = sext32((p >> 32) as u32);
                self.set(rd, self.lo);
            }
            0x19 => {
                let p = u64::from(self.r32(rs)) * u64::from(self.r32(rt));
                self.lo = sext32(p as u32);
                self.hi = sext32((p >> 32) as u32);
                self.set(rd, self.lo);
            }
            0x1A => self.div_signed(rs, rt),
            0x1B => self.div_unsigned(rs, rt),
            0x20 => {
                let (v, o) = (self.r32(rs) as i32).overflowing_add(self.r32(rt) as i32);
                if o {
                    return Err(Trap::Overflow { pc });
                }
                self.set(rd, sext32(v as u32));
            }
            0x21 => self.set(rd, sext32(self.r32(rs).wrapping_add(self.r32(rt)))),
            0x22 => {
                let (v, o) = (self.r32(rs) as i32).overflowing_sub(self.r32(rt) as i32);
                if o {
                    return Err(Trap::Overflow { pc });
                }
                self.set(rd, sext32(v as u32));
            }
            0x23 => self.set(rd, sext32(self.r32(rs).wrapping_sub(self.r32(rt)))),
            0x24 => self.set(rd, self.r(rs) & self.r(rt)),
            0x25 => self.set(rd, self.r(rs) | self.r(rt)),
            0x26 => self.set(rd, self.r(rs) ^ self.r(rt)),
            0x27 => self.set(rd, !(self.r(rs) | self.r(rt))),
            0x28 => self.set(rd, u64::from(self.sa)),
            0x29 => self.sa = self.r32(rs) & 0xF,
            0x2A => self.set(rd, u64::from((self.r(rs) as i64) < (self.r(rt) as i64))),
            0x2B => self.set(rd, u64::from(self.r(rs) < self.r(rt))),
            0x2C | 0x2D => self.set(rd, self.r(rs).wrapping_add(self.r(rt))),
            0x2E | 0x2F => self.set(rd, self.r(rs).wrapping_sub(self.r(rt))),
            0x38 => self.set(rd, self.r(rt) << sa),
            0x3A => self.set(rd, self.r(rt) >> sa),
            0x3B => self.set(rd, ((self.r(rt) as i64) >> sa) as u64),
            0x3C => self.set(rd, self.r(rt) << (sa + 32)),
            0x3E => self.set(rd, self.r(rt) >> (sa + 32)),
            0x3F => self.set(rd, ((self.r(rt) as i64) >> (sa + 32)) as u64),
            _ => return Self::unimpl(pc, op),
        }
        Ok(())
    }

    fn div_signed(&mut self, rs: usize, rt: usize) {
        let (n, d) = (self.r32(rs) as i32, self.r32(rt) as i32);
        if d == 0 {
            self.lo = if n < 0 { 1 } else { u64::MAX };
            self.hi = sext32(n as u32);
        } else {
            self.lo = sext32(n.wrapping_div(d) as u32);
            self.hi = sext32(n.wrapping_rem(d) as u32);
        }
    }

    fn div_unsigned(&mut self, rs: usize, rt: usize) {
        let (n, d) = (self.r32(rs), self.r32(rt));
        if let (Some(q), Some(r)) = (n.checked_div(d), n.checked_rem(d)) {
            self.lo = sext32(q);
            self.hi = sext32(r);
        } else {
            self.lo = u64::MAX;
            self.hi = sext32(n);
        }
    }

    fn regimm(&mut self, op: Op, pc: u32) -> Result<(), Trap> {
        let v = self.r(op.rs()) as i64;
        let link = || u64::from(pc.wrapping_add(8));
        match op.rt() {
            0x00 => self.branch(v < 0, op),
            0x01 => self.branch(v >= 0, op),
            0x02 => self.branch_likely(v < 0, op),
            0x03 => self.branch_likely(v >= 0, op),
            0x10 => {
                self.set(31, link());
                self.branch(v < 0, op);
            }
            0x11 => {
                self.set(31, link());
                self.branch(v >= 0, op);
            }
            0x18 => self.sa = (self.r32(op.rs()) ^ op.imm()) & 0xF, // mtsab
            0x19 => self.sa = ((self.r32(op.rs()) ^ op.imm()) & 0x7) << 1, // mtsah
            _ => return Self::unimpl(pc, op),
        }
        Ok(())
    }

    fn cop0_op(&mut self, op: Op, pc: u32, bus: &mut Bus) -> Result<(), Trap> {
        match op.rs() {
            0x00 => self.set(op.rt(), sext32(self.cop0[op.rd()])),
            0x04 => {
                if op.rd() == COP0_COMPARE {
                    self.cop0[COP0_CAUSE] &= !(1 << 15);
                }
                self.cop0[op.rd()] = self.r32(op.rt());
            }
            0x08 => {
                // bc0f/bc0t: CPCOND0 fica em 1 (DMA ociosa)
                match op.rt() {
                    0 => self.branch(false, op),
                    1 => self.branch(true, op),
                    2 => self.branch_likely(false, op),
                    3 => self.branch_likely(true, op),
                    _ => return Self::unimpl(pc, op),
                }
            }
            0x10 => match op.funct() {
                0x01 => {
                    // tlbr
                    let e = bus.tlb.entries[(self.cop0[COP0_INDEX] & 0x3F) as usize % 48];
                    self.cop0[COP0_PAGEMASK] = e.page_mask;
                    self.cop0[COP0_ENTRYHI] = e.entry_hi;
                    self.cop0[COP0_ENTRYLO0] = e.entry_lo0;
                    self.cop0[COP0_ENTRYLO1] = e.entry_lo1;
                }
                0x02 | 0x06 => {
                    // tlbwi, tlbwr (tlbwr usa Random; aqui o mesmo índice)
                    let i = (self.cop0[COP0_INDEX] & 0x3F) as usize;
                    bus.tlb.write(
                        i,
                        TlbEntry {
                            page_mask: self.cop0[COP0_PAGEMASK],
                            entry_hi: self.cop0[COP0_ENTRYHI],
                            entry_lo0: self.cop0[COP0_ENTRYLO0],
                            entry_lo1: self.cop0[COP0_ENTRYLO1],
                        },
                    );
                }
                0x08 => {
                    // tlbp
                    self.cop0[COP0_INDEX] = match bus.tlb.probe(self.cop0[COP0_ENTRYHI]) {
                        Some(i) => i as u32,
                        None => 0x8000_0000,
                    };
                }
                0x18 => {
                    // eret
                    let status = self.cop0[COP0_STATUS];
                    let target = if status & 0x4 != 0 {
                        self.cop0[COP0_STATUS] &= !0x4;
                        self.cop0[COP0_ERROREPC]
                    } else {
                        self.cop0[COP0_STATUS] &= !0x2;
                        self.cop0[COP0_EPC]
                    };
                    self.jump_to(target);
                }
                0x38 => self.cop0[COP0_STATUS] |= 1 << 16, // ei
                0x39 => self.cop0[COP0_STATUS] &= !(1 << 16), // di
                _ => return Self::unimpl(pc, op),
            },
            _ => return Self::unimpl(pc, op),
        }
        Ok(())
    }

    /// COP2: movimentos entre o EE e o VU0 e as instruções macro do VU0.
    fn cop2_op(&mut self, op: Op, pc: u32, bus: &mut Bus) -> Result<(), Trap> {
        let (rt, rd) = (op.rt(), op.rd());
        // Um microprograma do VU0 roda em paralelo: anda o que o EE andou.
        bus.vu0_follow(&mut self.vu0, self.cycles);
        // Com o bit I (interlock), a transferência espera o VU0 chegar a um bit M.
        if matches!(op.rs(), 0x01 | 0x02 | 0x05 | 0x06) && op.0 & 1 != 0 {
            bus.vu0_sync_m(&mut self.vu0);
        }
        match op.rs() {
            0x01 => {
                if rt != 0 {
                    self.gpr[rt] = self.vu0.vf_bits(rd);
                }
            }
            0x02 => {
                if rd == 29 {
                    // VPU_STAT: quem lê costuma esperar o VU0 parar.
                    bus.vu0_finish(&mut self.vu0);
                }
                self.set(rt, sext32(self.vu0.ctrl_read(rd)));
            }
            0x05 => self.vu0.set_vf_bits(rd, self.gpr[rt]),
            0x06 => {
                let v = self.r32(rt);
                if rd == 31 {
                    // CMSAR1: dispara o microprograma do VU1.
                    bus.vu1_start(Some((v & 0xFFFF) * 8));
                } else {
                    self.vu0.ctrl_write(rd, v);
                }
            }
            // bc2f/bc2t: o EE espera o VU0 terminar, então ele nunca está rodando aqui.
            0x08 => {
                bus.vu0_finish(&mut self.vu0);
                match op.rt() {
                    0 => self.branch(true, op),
                    1 => self.branch(false, op),
                    2 => self.branch_likely(true, op),
                    3 => self.branch_likely(false, op),
                    _ => return Self::unimpl(pc, op),
                }
            }
            0x10..=0x1F => {
                self.vu0_macro_skipped += 1;
                if let Some(addr) = bus.vu0_macro(&mut self.vu0, op.0 & 0x01FF_FFFF) {
                    bus.vu0_call(&mut self.vu0, addr, self.cycles);
                }
            }
            _ => return Self::unimpl(pc, op),
        }
        Ok(())
    }

    fn mmi(&mut self, op: Op, pc: u32) -> Result<(), Trap> {
        let (rs, rt, rd) = (op.rs(), op.rt(), op.rd());
        match op.funct() {
            0x00 | 0x01 | 0x20 | 0x21 => {
                // madd, maddu, madd1, maddu1
                let signed = op.funct() & 1 == 0;
                let p1 = op.funct() >= 0x20;
                let (hi, lo) = if p1 {
                    (self.hi1, self.lo1)
                } else {
                    (self.hi, self.lo)
                };
                let acc = (u64::from(hi as u32) << 32) | u64::from(lo as u32);
                let prod = if signed {
                    (i64::from(self.r32(rs) as i32) * i64::from(self.r32(rt) as i32)) as u64
                } else {
                    u64::from(self.r32(rs)) * u64::from(self.r32(rt))
                };
                let v = acc.wrapping_add(prod);
                let (nlo, nhi) = (sext32(v as u32), sext32((v >> 32) as u32));
                if p1 {
                    (self.lo1, self.hi1) = (nlo, nhi);
                } else {
                    (self.lo, self.hi) = (nlo, nhi);
                }
                self.set(rd, nlo);
            }
            0x04 => {
                // plzcw: zeros/uns à esquerda menos um, por palavra
                let f = |w: u32| {
                    let w = if w & 0x8000_0000 != 0 { !w } else { w };
                    w.leading_zeros().saturating_sub(1)
                };
                let v = self.r(rs);
                self.set(
                    rd,
                    u64::from(f(v as u32)) | (u64::from(f((v >> 32) as u32)) << 32),
                );
            }
            0x10 => self.set(rd, self.hi1),
            0x12 => self.set(rd, self.lo1),
            0x11 => self.hi1 = self.r(rs),
            0x13 => self.lo1 = self.r(rs),
            0x18 | 0x19 => {
                let p = if op.funct() == 0x18 {
                    (i64::from(self.r32(rs) as i32) * i64::from(self.r32(rt) as i32)) as u64
                } else {
                    u64::from(self.r32(rs)) * u64::from(self.r32(rt))
                };
                self.lo1 = sext32(p as u32);
                self.hi1 = sext32((p >> 32) as u32);
                self.set(rd, self.lo1);
            }
            0x1A | 0x1B => {
                let (hi, lo) = (self.hi, self.lo);
                if op.funct() == 0x1A {
                    self.div_signed(rs, rt);
                } else {
                    self.div_unsigned(rs, rt);
                }
                (self.hi1, self.lo1) = (self.hi, self.lo);
                (self.hi, self.lo) = (hi, lo);
            }
            0x08 | 0x09 | 0x28 | 0x29 => return self.mmi_lanes(op, pc),
            0x30..=0x3F => return self.mmi_shift(op, pc),
            _ => return Self::unimpl(pc, op),
        }
        Ok(())
    }

    fn lwl(&mut self, rt: usize, ea: u32, bus: &mut Bus) {
        let shift = (ea & 3) * 8;
        let mem = bus.read32(ea & !3);
        let mask = 0x00FF_FFFFu32 >> shift;
        let v = (self.r32(rt) & mask) | (mem << (24 - shift));
        self.set(rt, sext32(v));
    }

    fn lwr(&mut self, rt: usize, ea: u32, bus: &mut Bus) {
        let shift = (ea & 3) * 8;
        let mem = bus.read32(ea & !3);
        let mask = !(0xFFFF_FFFFu32 >> shift);
        let v = (self.r32(rt) & mask) | (mem >> shift);
        if shift == 0 {
            self.set(rt, sext32(v));
        } else {
            self.set(rt, (self.r(rt) & !0xFFFF_FFFF) | u64::from(v));
        }
    }

    fn swl(&mut self, rt: usize, ea: u32, bus: &mut Bus) {
        let shift = (ea & 3) * 8;
        let mem = bus.read32(ea & !3);
        let mask = 0xFFFF_FF00u32 << shift;
        bus.write32(ea & !3, (mem & mask) | (self.r32(rt) >> (24 - shift)));
    }

    fn swr(&mut self, rt: usize, ea: u32, bus: &mut Bus) {
        let shift = (ea & 3) * 8;
        let mem = bus.read32(ea & !3);
        let mask = (1u32 << shift).wrapping_sub(1);
        bus.write32(ea & !3, (mem & mask) | (self.r32(rt) << shift));
    }

    fn ldl(&mut self, rt: usize, ea: u32, bus: &mut Bus) {
        let shift = u64::from(ea & 7) * 8;
        let mem = bus.read64(ea & !7);
        let keep = if shift == 56 {
            0
        } else {
            u64::MAX >> (shift + 8)
        };
        self.set(rt, (self.r(rt) & keep) | (mem << (56 - shift)));
    }

    fn ldr(&mut self, rt: usize, ea: u32, bus: &mut Bus) {
        let shift = u64::from(ea & 7) * 8;
        let mem = bus.read64(ea & !7);
        let keep = if shift == 0 { 0 } else { !(u64::MAX >> shift) };
        self.set(rt, (self.r(rt) & keep) | (mem >> shift));
    }

    fn sdl(&mut self, rt: usize, ea: u32, bus: &mut Bus) {
        let shift = u64::from(ea & 7) * 8;
        let mem = bus.read64(ea & !7);
        let keep = if shift == 56 {
            0
        } else {
            !(u64::MAX >> (56 - shift))
        };
        bus.write64(ea & !7, (mem & keep) | (self.r(rt) >> (56 - shift)));
    }

    fn sdr(&mut self, rt: usize, ea: u32, bus: &mut Bus) {
        let shift = u64::from(ea & 7) * 8;
        let mem = bus.read64(ea & !7);
        let keep = if shift == 0 {
            0
        } else {
            u64::MAX >> (64 - shift)
        };
        bus.write64(ea & !7, (mem & keep) | (self.r(rt) << shift));
    }
}

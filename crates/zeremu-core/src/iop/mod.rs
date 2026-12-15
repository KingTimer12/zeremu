//! IOP: interpretador do R3000A (MIPS I) que cuida de E/S, disco, som e controles no PS2.
//!
//! Atrasos de load não são emulados; GTE não existe no IOP do PS2.

#[cfg(test)]
mod tests;

use crate::bus::Bus;

/// Instrução que o IOP não sabe executar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IopTrap {
    pub pc: u32,
    pub opcode: u32,
}

const COP0_BADVADDR: usize = 8;
const COP0_STATUS: usize = 12;
const COP0_CAUSE: usize = 13;
const COP0_EPC: usize = 14;
const COP0_PRID: usize = 15;

/// Status.IsC: com o cache isolado, stores não chegam à memória.
const STATUS_ISC: u32 = 1 << 16;
const STATUS_BEV: u32 = 1 << 22;

/// Estado do R3000A.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Iop {
    pub gpr: [u32; 32],
    pub pc: u32,
    next_pc: u32,
    pub hi: u32,
    pub lo: u32,
    pub cop0: [u32; 32],
    in_slot: bool,
    cur_pc: u32,
    cur_slot: bool,
    /// Instruções executadas.
    pub cycles: u64,
}

impl Default for Iop {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn sext16(v: u32) -> u32 {
    i32::from(v as u16 as i16) as u32
}

impl Iop {
    /// IOP no vetor de reset da BIOS.
    #[must_use]
    pub fn new() -> Self {
        let mut cop0 = [0u32; 32];
        cop0[COP0_PRID] = 0x1F;
        cop0[COP0_STATUS] = STATUS_BEV;
        Self {
            gpr: [0; 32],
            pc: 0xBFC0_0000,
            next_pc: 0xBFC0_0004,
            hi: 0,
            lo: 0,
            cop0,
            in_slot: false,
            cur_pc: 0xBFC0_0000,
            cur_slot: false,
            cycles: 0,
        }
    }

    #[inline]
    fn set(&mut self, i: usize, v: u32) {
        if i != 0 {
            self.gpr[i] = v;
        }
    }

    /// Salta para `addr` (sem slot de atraso).
    pub fn jump_to(&mut self, addr: u32) {
        self.pc = addr;
        self.next_pc = addr.wrapping_add(4);
    }

    /// Atualiza a linha de interrupção do INTC do IOP e entra no tratador se habilitada.
    pub fn poll_interrupts(&mut self, line: bool) -> bool {
        let cause = (self.cop0[COP0_CAUSE] & !0x400) | (u32::from(line) << 10);
        self.cop0[COP0_CAUSE] = cause;
        let status = self.cop0[COP0_STATUS];
        if status & 1 != 0 && cause & status & 0xFF00 != 0 {
            self.enter_exception(0, self.pc, self.in_slot);
            true
        } else {
            false
        }
    }

    fn enter_exception(&mut self, code: u32, pc: u32, slot: bool) {
        let mut cause = self.cop0[COP0_CAUSE] & !(0x7C | (1 << 31));
        cause |= code << 2;
        if slot {
            cause |= 1 << 31;
        }
        self.cop0[COP0_CAUSE] = cause;
        self.cop0[COP0_EPC] = if slot { pc.wrapping_sub(4) } else { pc };
        let status = self.cop0[COP0_STATUS];
        // Empilha KU/IE: os bits 0-3 sobem para 2-5.
        self.cop0[COP0_STATUS] = (status & !0x3F) | ((status << 2) & 0x3F);
        self.in_slot = false;
        self.jump_to(if status & STATUS_BEV != 0 {
            0xBFC0_0180
        } else {
            0x8000_0080
        });
    }

    fn fault(&mut self, code: u32) {
        self.enter_exception(code, self.cur_pc, self.cur_slot);
    }

    fn branch(&mut self, cond: bool, imm: u32) {
        self.in_slot = true;
        if cond {
            self.next_pc = self.pc.wrapping_add(sext16(imm) << 2);
        }
    }

    /// Copia para o TTY do IOP o que os módulos escrevem na saída padrão.
    ///
    /// Num console de varejo o `printf` do IOP vai para um dispositivo que não sai em lugar
    /// nenhum; aqui o stub de import `ioman` nº 7 (`write`) com `fd` 1 ou 2 é interceptado.
    /// Um stub é `j alvo` seguido de `addiu $0, $0, índice`, dentro de uma tabela que começa
    /// com 0x41E00000 e tem o nome da biblioteca 12 bytes depois.
    fn capture_stdout(&self, pc: u32, bus: &mut Bus) {
        const STUB_WRITE: u32 = 0x2400_0007;
        const IMPORT_MAGIC: u32 = 0x41E0_0000;
        let fd = self.gpr[4];
        if !(1..=2).contains(&fd) || bus.iop_ram32(pc.wrapping_add(4)) != STUB_WRITE {
            return;
        }
        let Some(table) = (1..64u32)
            .map(|k| pc.wrapping_sub(4 * k))
            .find(|&a| bus.iop_ram32(a) == IMPORT_MAGIC)
        else {
            return;
        };
        let name = [bus.iop_ram32(table + 12), bus.iop_ram32(table + 16)];
        if name
            != [
                u32::from_le_bytes(*b"ioma"),
                u32::from_le_bytes(*b"n\0\0\0"),
            ]
        {
            return;
        }
        let (buf, len) = (self.gpr[5], self.gpr[6].min(4096));
        for i in 0..len {
            let b = bus.iop_read8(buf.wrapping_add(i));
            bus.hw.iop_tty.push(b);
        }
    }

    /// Executa uma instrução.
    ///
    /// # Errors
    /// [`IopTrap`] para opcodes ainda não emulados; o PC fica na instrução.
    pub fn step(&mut self, bus: &mut Bus) -> Result<(), IopTrap> {
        let pc = self.pc;
        self.cur_pc = pc;
        self.cur_slot = std::mem::take(&mut self.in_slot);
        let op = bus.iop_read32(pc);
        if op >> 26 == 2 {
            self.capture_stdout(pc, bus);
        }
        self.pc = self.next_pc;
        self.next_pc = self.pc.wrapping_add(4);
        self.cycles += 1;
        let res = self.exec(op, pc, bus);
        if res.is_err() {
            self.jump_to(pc);
            self.in_slot = self.cur_slot;
        }
        res
    }

    #[expect(
        clippy::too_many_lines,
        reason = "um match por opcode é a forma mais legível de um decodificador"
    )]
    fn exec(&mut self, op: u32, pc: u32, bus: &mut Bus) -> Result<(), IopTrap> {
        let rs = ((op >> 21) & 31) as usize;
        let rt = ((op >> 16) & 31) as usize;
        let rd = ((op >> 11) & 31) as usize;
        let sa = (op >> 6) & 31;
        let imm = op & 0xFFFF;
        let simm = sext16(imm);
        let (vs, vt) = (self.gpr[rs], self.gpr[rt]);
        let ea = vs.wrapping_add(simm);
        let unimpl = Err(IopTrap { pc, opcode: op });
        let store_ok = self.cop0[COP0_STATUS] & STATUS_ISC == 0;
        match op >> 26 {
            0x00 => match op & 63 {
                0x00 => self.set(rd, vt << sa),
                0x02 => self.set(rd, vt >> sa),
                0x03 => self.set(rd, ((vt as i32) >> sa) as u32),
                0x04 => self.set(rd, vt << (vs & 31)),
                0x06 => self.set(rd, vt >> (vs & 31)),
                0x07 => self.set(rd, ((vt as i32) >> (vs & 31)) as u32),
                0x08 => {
                    self.in_slot = true;
                    self.next_pc = vs;
                }
                0x09 => {
                    self.in_slot = true;
                    self.set(rd, pc.wrapping_add(8));
                    self.next_pc = vs;
                }
                0x0C => self.fault(8),
                0x0D => self.fault(9),
                0x10 => self.set(rd, self.hi),
                0x11 => self.hi = vs,
                0x12 => self.set(rd, self.lo),
                0x13 => self.lo = vs,
                0x18 => {
                    let p = i64::from(vs as i32) * i64::from(vt as i32);
                    (self.hi, self.lo) = ((p >> 32) as u32, p as u32);
                }
                0x19 => {
                    let p = u64::from(vs) * u64::from(vt);
                    (self.hi, self.lo) = ((p >> 32) as u32, p as u32);
                }
                0x1A => {
                    let (n, d) = (vs as i32, vt as i32);
                    if d == 0 {
                        (self.hi, self.lo) = (vs, if n < 0 { 1 } else { u32::MAX });
                    } else {
                        (self.hi, self.lo) = (n.wrapping_rem(d) as u32, n.wrapping_div(d) as u32);
                    }
                }
                0x1B => {
                    if let (Some(q), Some(r)) = (vs.checked_div(vt), vs.checked_rem(vt)) {
                        (self.hi, self.lo) = (r, q);
                    } else {
                        (self.hi, self.lo) = (vs, u32::MAX);
                    }
                }
                0x20 => match (vs as i32).checked_add(vt as i32) {
                    Some(v) => self.set(rd, v as u32),
                    None => self.fault(12),
                },
                0x21 => self.set(rd, vs.wrapping_add(vt)),
                0x22 => match (vs as i32).checked_sub(vt as i32) {
                    Some(v) => self.set(rd, v as u32),
                    None => self.fault(12),
                },
                0x23 => self.set(rd, vs.wrapping_sub(vt)),
                0x24 => self.set(rd, vs & vt),
                0x25 => self.set(rd, vs | vt),
                0x26 => self.set(rd, vs ^ vt),
                0x27 => self.set(rd, !(vs | vt)),
                0x2A => self.set(rd, u32::from((vs as i32) < (vt as i32))),
                0x2B => self.set(rd, u32::from(vs < vt)),
                _ => return unimpl,
            },
            0x01 => {
                let lt = (vs as i32) < 0;
                let cond = if rt & 1 == 0 { lt } else { !lt };
                if rt & 0x1E == 0x10 {
                    self.set(31, pc.wrapping_add(8));
                }
                self.branch(cond, imm);
            }
            0x02 | 0x03 => {
                if op >> 26 == 3 {
                    self.set(31, pc.wrapping_add(8));
                }
                self.in_slot = true;
                self.next_pc = (self.pc & 0xF000_0000) | ((op & 0x03FF_FFFF) << 2);
            }
            0x04 => self.branch(vs == vt, imm),
            0x05 => self.branch(vs != vt, imm),
            0x06 => self.branch((vs as i32) <= 0, imm),
            0x07 => self.branch((vs as i32) > 0, imm),
            0x08 => match (vs as i32).checked_add(simm as i32) {
                Some(v) => self.set(rt, v as u32),
                None => self.fault(12),
            },
            0x09 => self.set(rt, vs.wrapping_add(simm)),
            0x0A => self.set(rt, u32::from((vs as i32) < (simm as i32))),
            0x0B => self.set(rt, u32::from(vs < simm)),
            0x0C => self.set(rt, vs & imm),
            0x0D => self.set(rt, vs | imm),
            0x0E => self.set(rt, vs ^ imm),
            0x0F => self.set(rt, imm << 16),
            0x10 => match rs {
                0x00 | 0x02 => self.set(rt, self.cop0[rd]),
                0x04 | 0x06 => {
                    if rd != COP0_PRID && rd != COP0_BADVADDR {
                        self.cop0[rd] = vt;
                    }
                }
                0x10 if op & 63 == 0x10 => {
                    // rfe: desempilha KU/IE
                    let s = self.cop0[COP0_STATUS];
                    self.cop0[COP0_STATUS] = (s & !0xF) | ((s >> 2) & 0xF);
                }
                _ => return unimpl,
            },
            0x20 => self.set(rt, bus.iop_read8(ea) as i8 as i32 as u32),
            0x21 => self.set(rt, sext16(u32::from(bus.iop_read16(ea)))),
            0x22 => {
                let shift = (ea & 3) * 8;
                let mem = bus.iop_read32(ea & !3);
                self.set(rt, (vt & (0x00FF_FFFF >> shift)) | (mem << (24 - shift)));
            }
            0x23 => self.set(rt, bus.iop_read32(ea)),
            0x24 => self.set(rt, u32::from(bus.iop_read8(ea))),
            0x25 => self.set(rt, u32::from(bus.iop_read16(ea))),
            0x26 => {
                let shift = (ea & 3) * 8;
                let mem = bus.iop_read32(ea & !3);
                self.set(rt, (vt & !(0xFFFF_FFFF >> shift)) | (mem >> shift));
            }
            0x28 if store_ok => bus.iop_write8(ea, vt as u8),
            0x29 if store_ok => bus.iop_write16(ea, vt as u16),
            0x2A if store_ok => {
                let shift = (ea & 3) * 8;
                let mem = bus.iop_read32(ea & !3);
                bus.iop_write32(
                    ea & !3,
                    (mem & (0xFFFF_FF00 << shift)) | (vt >> (24 - shift)),
                );
            }
            0x2B if store_ok => bus.iop_write32(ea, vt),
            0x2E if store_ok => {
                let shift = (ea & 3) * 8;
                let mem = bus.iop_read32(ea & !3);
                let keep = (1u32 << shift).wrapping_sub(1);
                bus.iop_write32(ea & !3, (mem & keep) | (vt << shift));
            }
            0x28 | 0x29 | 0x2A | 0x2B | 0x2E => {} // cache isolado
            _ => return unimpl,
        }
        Ok(())
    }
}

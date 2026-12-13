//! COP1: FPU de precisão simples do R5900.
//!
//! O R5900 não segue IEEE 754 à risca (sem infinitos/NaN, satura no maior valor). Por ora
//! usa-se `f32` do host e satura infinitos/NaN no resultado.

use super::{Cpu, Op, Trap, sext32};

const FCR31_C: u32 = 1 << 23;
const MAX: f32 = f32::MAX;

fn clamp(v: f32) -> f32 {
    if v.is_nan() {
        MAX
    } else if v.is_infinite() {
        MAX.copysign(v)
    } else {
        v
    }
}

impl Cpu {
    fn f(&self, i: usize) -> f32 {
        f32::from_bits(self.fpr[i])
    }

    fn set_f(&mut self, i: usize, v: f32) {
        self.fpr[i] = clamp(v).to_bits();
    }

    pub(super) fn cop1_op(&mut self, op: Op, pc: u32) -> Result<(), Trap> {
        let (ft, fs, fd) = (op.rt(), op.rd(), op.sa() as usize);
        match op.rs() {
            0x00 => self.set(op.rt(), sext32(self.fpr[fs])), // mfc1
            0x02 => self.set(op.rt(), sext32(if fs == 31 { self.fcr31 } else { 0x2E30 })), // cfc1
            0x04 => self.fpr[fs] = self.r32(op.rt()),        // mtc1
            0x06 => {
                if fs == 31 {
                    self.fcr31 = self.r32(op.rt());
                }
            }
            0x08 => {
                // bc1f / bc1t / bc1fl / bc1tl
                let c = self.fcr31 & FCR31_C != 0;
                match op.rt() {
                    0 => self.branch(!c, op),
                    1 => self.branch(c, op),
                    2 => self.branch_likely(!c, op),
                    3 => self.branch_likely(c, op),
                    _ => return Self::unimpl(pc, op),
                }
            }
            0x10 => match op.funct() {
                0x00 => self.set_f(fd, self.f(fs) + self.f(ft)),
                0x01 => self.set_f(fd, self.f(fs) - self.f(ft)),
                0x02 => self.set_f(fd, self.f(fs) * self.f(ft)),
                0x03 => {
                    let d = self.f(ft);
                    self.set_f(
                        fd,
                        if d == 0.0 {
                            MAX.copysign(self.f(fs))
                        } else {
                            self.f(fs) / d
                        },
                    );
                }
                0x04 => self.set_f(fd, self.f(ft).abs().sqrt()),
                0x05 => self.set_f(fd, self.f(fs).abs()),
                0x06 => self.fpr[fd] = self.fpr[fs],
                0x07 => self.set_f(fd, -self.f(fs)),
                0x16 => {
                    // rsqrt: fs / sqrt(|ft|); divisão por zero satura como no div.
                    let d = self.f(ft).abs().sqrt();
                    self.set_f(
                        fd,
                        if d == 0.0 {
                            MAX.copysign(self.f(fs))
                        } else {
                            self.f(fs) / d
                        },
                    );
                }
                0x18 => self.acc = (self.f(fs) + self.f(ft)).to_bits(), // adda
                0x19 => self.acc = (self.f(fs) - self.f(ft)).to_bits(), // suba
                0x1E => {
                    // madda
                    self.acc = (f32::from_bits(self.acc) + self.f(fs) * self.f(ft)).to_bits();
                }
                0x1F => {
                    // msuba
                    self.acc = (f32::from_bits(self.acc) - self.f(fs) * self.f(ft)).to_bits();
                }
                0x1A => self.acc = (self.f(fs) * self.f(ft)).to_bits(), // mula
                0x1C => self.set_f(fd, f32::from_bits(self.acc) + self.f(fs) * self.f(ft)), // madd
                0x1D => self.set_f(fd, f32::from_bits(self.acc) - self.f(fs) * self.f(ft)), // msub
                0x24 => self.fpr[fd] = (self.f(fs) as i32) as u32,      // cvt.w.s (trunca)
                0x28 => self.set_f(fd, self.f(fs).max(self.f(ft))),
                0x29 => self.set_f(fd, self.f(fs).min(self.f(ft))),
                0x30 => self.fcr31 &= !FCR31_C, // c.f
                0x32 => self.set_cond(self.f(fs) == self.f(ft)),
                0x34 => self.set_cond(self.f(fs) < self.f(ft)),
                0x36 => self.set_cond(self.f(fs) <= self.f(ft)),
                _ => return Self::unimpl(pc, op),
            },
            0x14 if op.funct() == 0x20 => self.set_f(fd, self.fpr[fs] as i32 as f32), // cvt.s.w
            _ => return Self::unimpl(pc, op),
        }
        Ok(())
    }

    fn set_cond(&mut self, c: bool) {
        if c {
            self.fcr31 |= FCR31_C;
        } else {
            self.fcr31 &= !FCR31_C;
        }
    }
}

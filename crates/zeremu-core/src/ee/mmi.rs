//! Instruções multimídia (MMI) de 128 bits do R5900: operações em faixas de 8, 16 e 32 bits.

use super::{Cpu, Op, Trap, sext32};

/// Aplica `f` em cada faixa de `BITS` bits de `a` e `b`.
fn lanes<const BITS: u32>(a: u128, b: u128, f: impl Fn(u32, u32) -> u32) -> u128 {
    let mask = if BITS == 32 {
        u128::from(u32::MAX)
    } else {
        (1u128 << BITS) - 1
    };
    (0..128 / BITS).fold(0u128, |acc, i| {
        let x = ((a >> (BITS * i)) & mask) as u32;
        let y = ((b >> (BITS * i)) & mask) as u32;
        acc | ((u128::from(f(x, y)) & mask) << (BITS * i))
    })
}

fn s8(v: u32) -> i32 {
    i32::from(v as u8 as i8)
}
fn s16(v: u32) -> i32 {
    i32::from(v as u16 as i16)
}

fn sat_i(v: i64, bits: u32) -> u32 {
    let max = (1i64 << (bits - 1)) - 1;
    let min = -(1i64 << (bits - 1));
    v.clamp(min, max) as u32
}

fn sat_u(v: i64, bits: u32) -> u32 {
    v.clamp(0, (1i64 << bits) - 1) as u32
}

/// Faixa `i` de `BITS` bits.
fn lane<const BITS: u32>(v: u128, i: u32) -> u128 {
    (v >> (BITS * i)) & ((1u128 << BITS) - 1)
}

/// Intercala as faixas: resultado = b0 a0 b1 a1 ... das faixas `from..from+n`.
fn interleave<const BITS: u32>(a: u128, b: u128, from: u32) -> u128 {
    let n = 64 / BITS;
    (0..n).fold(0u128, |acc, i| {
        acc | (lane::<BITS>(b, from + i) << (BITS * 2 * i))
            | (lane::<BITS>(a, from + i) << (BITS * (2 * i + 1)))
    })
}

/// Empacota as faixas pares de `b` (metade baixa) e de `a` (metade alta).
fn pack<const BITS: u32>(a: u128, b: u128) -> u128 {
    let n = 64 / BITS;
    (0..n).fold(0u128, |acc, i| {
        acc | (lane::<BITS>(b, 2 * i) << (BITS * i)) | (lane::<BITS>(a, 2 * i) << (BITS * (n + i)))
    })
}

impl Cpu {
    #[expect(
        clippy::too_many_lines,
        reason = "tabela de decodificação das MMI; dividir só espalharia o match"
    )]
    pub(super) fn mmi_lanes(&mut self, op: Op, pc: u32) -> Result<(), Trap> {
        let (rs, rt, rd, sa) = (op.rs(), op.rt(), op.rd(), op.sa());
        let (a, b) = (self.gpr[rs], self.gpr[rt]);
        let v = match (op.funct(), sa) {
            // MMI0
            (0x08, 0x00) => lanes::<32>(a, b, u32::wrapping_add),
            (0x08, 0x01) => lanes::<32>(a, b, u32::wrapping_sub),
            (0x08, 0x02) => lanes::<32>(a, b, |x, y| if (x as i32) > (y as i32) { !0 } else { 0 }),
            (0x08, 0x03) => lanes::<32>(a, b, |x, y| (x as i32).max(y as i32) as u32),
            (0x08, 0x04) => lanes::<16>(a, b, u32::wrapping_add),
            (0x08, 0x05) => lanes::<16>(a, b, u32::wrapping_sub),
            (0x08, 0x06) => lanes::<16>(a, b, |x, y| if s16(x) > s16(y) { !0 } else { 0 }),
            (0x08, 0x07) => lanes::<16>(a, b, |x, y| s16(x).max(s16(y)) as u32),
            (0x08, 0x08) => lanes::<8>(a, b, u32::wrapping_add),
            (0x08, 0x09) => lanes::<8>(a, b, u32::wrapping_sub),
            (0x08, 0x0A) => lanes::<8>(a, b, |x, y| if s8(x) > s8(y) { !0 } else { 0 }),
            (0x08, 0x10) => lanes::<32>(a, b, |x, y| {
                sat_i(i64::from(x as i32) + i64::from(y as i32), 32)
            }),
            (0x08, 0x11) => lanes::<32>(a, b, |x, y| {
                sat_i(i64::from(x as i32) - i64::from(y as i32), 32)
            }),
            (0x08, 0x12) => interleave::<32>(a, b, 0),
            (0x08, 0x13) => pack::<32>(a, b),
            (0x08, 0x14) => lanes::<16>(a, b, |x, y| {
                sat_i(i64::from(s16(x)) + i64::from(s16(y)), 16)
            }),
            (0x08, 0x15) => lanes::<16>(a, b, |x, y| {
                sat_i(i64::from(s16(x)) - i64::from(s16(y)), 16)
            }),
            (0x08, 0x16) => interleave::<16>(a, b, 0),
            (0x08, 0x17) => pack::<16>(a, b),
            (0x08, 0x18) => lanes::<8>(a, b, |x, y| sat_i(i64::from(s8(x)) + i64::from(s8(y)), 8)),
            (0x08, 0x19) => lanes::<8>(a, b, |x, y| sat_i(i64::from(s8(x)) - i64::from(s8(y)), 8)),
            (0x08, 0x1A) => interleave::<8>(a, b, 0),
            (0x08, 0x1B) => pack::<8>(a, b),
            (0x08, 0x1E) => lanes::<32>(0, b, |_, y| {
                // pext5: 1-5-5-5 -> 8-8-8-8
                ((y & 0x1F) << 3)
                    | (((y >> 5) & 0x1F) << 11)
                    | (((y >> 10) & 0x1F) << 19)
                    | (((y >> 15) & 1) << 31)
            }),
            (0x08, 0x1F) => lanes::<32>(0, b, |_, y| {
                // ppac5: 8-8-8-8 -> 1-5-5-5
                ((y >> 3) & 0x1F)
                    | (((y >> 11) & 0x1F) << 5)
                    | (((y >> 19) & 0x1F) << 10)
                    | (((y >> 31) & 1) << 15)
            }),
            // MMI1
            (0x28, 0x01) => lanes::<32>(0, b, |_, y| sat_i(i64::from(y as i32).abs(), 32)),
            (0x28, 0x02) => lanes::<32>(a, b, |x, y| if x == y { !0 } else { 0 }),
            (0x28, 0x03) => lanes::<32>(a, b, |x, y| (x as i32).min(y as i32) as u32),
            (0x28, 0x04) => {
                // padsbh: halfs baixas subtraem, altas somam
                let lo = lanes::<16>(a, b, u32::wrapping_sub) & ((1u128 << 64) - 1);
                let hi = lanes::<16>(a, b, u32::wrapping_add) & !((1u128 << 64) - 1);
                lo | hi
            }
            (0x28, 0x05) => lanes::<16>(0, b, |_, y| sat_i(i64::from(s16(y)).abs(), 16)),
            (0x28, 0x06) => lanes::<16>(a, b, |x, y| if x == y { !0 } else { 0 }),
            (0x28, 0x07) => lanes::<16>(a, b, |x, y| s16(x).min(s16(y)) as u32),
            (0x28, 0x0A) => lanes::<8>(a, b, |x, y| if x == y { !0 } else { 0 }),
            (0x28, 0x10) => lanes::<32>(a, b, u32::saturating_add),
            (0x28, 0x11) => lanes::<32>(a, b, u32::saturating_sub),
            (0x28, 0x12) => interleave::<32>(a, b, 2),
            (0x28, 0x14) => lanes::<16>(a, b, |x, y| sat_u(i64::from(x) + i64::from(y), 16)),
            (0x28, 0x15) => lanes::<16>(a, b, |x, y| sat_u(i64::from(x) - i64::from(y), 16)),
            (0x28, 0x16) => interleave::<16>(a, b, 4),
            (0x28, 0x18) => lanes::<8>(a, b, |x, y| sat_u(i64::from(x) + i64::from(y), 8)),
            (0x28, 0x19) => lanes::<8>(a, b, |x, y| sat_u(i64::from(x) - i64::from(y), 8)),
            (0x28, 0x1A) => interleave::<8>(a, b, 8),
            (0x28, 0x1B) => {
                // qfsrv: desloca o par rs:rt (256 bits) SA bytes para a direita
                let sh = self.sa * 8;
                if sh == 0 {
                    b
                } else {
                    (b >> sh) | (a << (128 - sh))
                }
            }
            // MMI2
            (0x09, 0x02) => {
                // psllvw
                let f = |i: u32| {
                    let x = lane::<64>(b, i) as u32;
                    let s = (lane::<64>(a, i) as u32) & 31;
                    u128::from(sext32(x << s))
                };
                f(0) | (f(1) << 64)
            }
            (0x09, 0x03) => {
                let f = |i: u32| {
                    let x = lane::<64>(b, i) as u32;
                    let s = (lane::<64>(a, i) as u32) & 31;
                    u128::from(sext32(x >> s))
                };
                f(0) | (f(1) << 64)
            }
            (0x09, 0x08) => u128::from(self.hi) | (u128::from(self.hi1) << 64), // pmfhi
            (0x09, 0x09) => u128::from(self.lo) | (u128::from(self.lo1) << 64), // pmflo
            (0x09, 0x0A) => {
                // pinth: intercala as meias palavras baixas de rt com as altas de rs
                (0..4).fold(0u128, |acc, i| {
                    acc | (lane::<16>(b, i) << (32 * i)) | (lane::<16>(a, i + 4) << (32 * i + 16))
                })
            }
            (0x09, 0x0C) | (0x29, 0x0C) => {
                // pmultw / pmultuw: palavras 0 e 2
                let signed = op.funct() == 0x09;
                let mut out = 0u128;
                for (k, i) in [0u32, 2].into_iter().enumerate() {
                    let (x, y) = (lane::<32>(a, i) as u32, lane::<32>(b, i) as u32);
                    let p = if signed {
                        (i64::from(x as i32) * i64::from(y as i32)) as u64
                    } else {
                        u64::from(x) * u64::from(y)
                    };
                    let (lo, hi) = (sext32(p as u32), sext32((p >> 32) as u32));
                    if k == 0 {
                        (self.lo, self.hi) = (lo, hi);
                    } else {
                        (self.lo1, self.hi1) = (lo, hi);
                    }
                    out |= u128::from(p) << (64 * k);
                }
                out
            }
            (0x09, 0x0E) => (u128::from(a as u64) << 64) | u128::from(b as u64), // pcpyld
            (0x09, 0x12) => a & b,
            (0x09, 0x13) => a ^ b,
            (0x09, 0x1A) => {
                // pexeh: troca as meias palavras 0 e 2 de cada metade
                let f = |q: u128| {
                    lane::<16>(q, 2)
                        | (lane::<16>(q, 1) << 16)
                        | (lane::<16>(q, 0) << 32)
                        | (lane::<16>(q, 3) << 48)
                };
                f(b) | (f(b >> 64) << 64)
            }
            (0x09, 0x1B) => {
                // prevh: inverte as meias palavras de cada metade
                let f = |q: u128| {
                    lane::<16>(q, 3)
                        | (lane::<16>(q, 2) << 16)
                        | (lane::<16>(q, 1) << 32)
                        | (lane::<16>(q, 0) << 48)
                };
                f(b) | (f(b >> 64) << 64)
            }
            (0x09, 0x1E) => {
                // pexew: troca as palavras 0 e 2
                lane::<32>(b, 2)
                    | (lane::<32>(b, 1) << 32)
                    | (lane::<32>(b, 0) << 64)
                    | (lane::<32>(b, 3) << 96)
            }
            (0x09, 0x1F) => {
                // prot3w: gira as palavras 0..2
                lane::<32>(b, 1)
                    | (lane::<32>(b, 2) << 32)
                    | (lane::<32>(b, 0) << 64)
                    | (lane::<32>(b, 3) << 96)
            }
            // MMI3
            (0x29, 0x03) => {
                // psravw
                let f = |i: u32| {
                    let x = lane::<64>(b, i) as u32 as i32;
                    let s = (lane::<64>(a, i) as u32) & 31;
                    u128::from(sext32((x >> s) as u32))
                };
                f(0) | (f(1) << 64)
            }
            (0x29, 0x08) => {
                (self.hi, self.hi1) = (a as u64, (a >> 64) as u64); // pmthi
                return Ok(());
            }
            (0x29, 0x09) => {
                (self.lo, self.lo1) = (a as u64, (a >> 64) as u64); // pmtlo
                return Ok(());
            }
            (0x29, 0x0A) => {
                // pinteh: meias palavras pares de rt e rs intercaladas
                (0..4).fold(0u128, |acc, i| {
                    acc | (lane::<16>(b, 2 * i) << (32 * i))
                        | (lane::<16>(a, 2 * i) << (32 * i + 16))
                })
            }
            (0x29, 0x0E) => (a >> 64) | ((b >> 64) << 64), // pcpyud
            (0x29, 0x12) => a | b,
            (0x29, 0x13) => !(a | b),
            (0x29, 0x1A) => {
                // pexch: troca as meias palavras 1 e 2 de cada metade
                let f = |q: u128| {
                    lane::<16>(q, 0)
                        | (lane::<16>(q, 2) << 16)
                        | (lane::<16>(q, 1) << 32)
                        | (lane::<16>(q, 3) << 48)
                };
                f(b) | (f(b >> 64) << 64)
            }
            (0x29, 0x1B) => {
                // pcpyh: replica a meia palavra baixa de cada metade
                let f = |q: u128| {
                    let h = q & 0xFFFF;
                    h | (h << 16) | (h << 32) | (h << 48)
                };
                f(b) | (f(b >> 64) << 64)
            }
            (0x29, 0x1E) => {
                // pexcw: troca as palavras 1 e 2
                lane::<32>(b, 0)
                    | (lane::<32>(b, 2) << 32)
                    | (lane::<32>(b, 1) << 64)
                    | (lane::<32>(b, 3) << 96)
            }
            _ => return Self::unimpl(pc, op),
        };
        if rd != 0 {
            self.gpr[rd] = v;
        }
        Ok(())
    }

    /// Deslocamentos em faixas e `pmfhl`/`pmthl` (funções 0x30..0x3F da MMI).
    pub(super) fn mmi_shift(&mut self, op: Op, pc: u32) -> Result<(), Trap> {
        let (rt, rd, sa) = (op.rt(), op.rd(), op.sa());
        let b = self.gpr[rt];
        let v = match op.funct() {
            0x30 => match sa {
                // pmfhl.lw: palavras baixas de lo/hi intercaladas
                0x00 => {
                    let w = |x: u64| u128::from(x as u32);
                    w(self.lo) | (w(self.hi) << 32) | (w(self.lo1) << 64) | (w(self.hi1) << 96)
                }
                // pmfhl.uw: palavras altas
                0x01 => {
                    let w = |x: u64| u128::from((x >> 32) as u32);
                    w(self.lo) | (w(self.hi) << 32) | (w(self.lo1) << 64) | (w(self.hi1) << 96)
                }
                _ => return Self::unimpl(pc, op),
            },
            0x31 if sa == 0 => {
                // pmthl.lw
                let a = self.gpr[op.rs()];
                let set =
                    |r: &mut u64, w: u128| *r = (*r & !0xFFFF_FFFF) | (w as u64 & 0xFFFF_FFFF);
                set(&mut self.lo, lane::<32>(a, 0));
                set(&mut self.hi, lane::<32>(a, 1));
                set(&mut self.lo1, lane::<32>(a, 2));
                set(&mut self.hi1, lane::<32>(a, 3));
                return Ok(());
            }
            0x34 => lanes::<16>(0, b, |_, y| y << (sa & 15)),
            0x36 => lanes::<16>(0, b, |_, y| y >> (sa & 15)),
            0x37 => lanes::<16>(0, b, |_, y| (s16(y) >> (sa & 15)) as u32),
            0x3C => lanes::<32>(0, b, |_, y| y << sa),
            0x3E => lanes::<32>(0, b, |_, y| y >> sa),
            0x3F => lanes::<32>(0, b, |_, y| ((y as i32) >> sa) as u32),
            _ => return Self::unimpl(pc, op),
        };
        if rd != 0 {
            self.gpr[rd] = v;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_lanes_wrap_independently() {
        let a = 0x0000_0000_0000_0000_0000_0000_0000_01FF_u128;
        let b = 0x0000_0000_0000_0000_0000_0000_0000_0101_u128;
        assert_eq!(lanes::<8>(a, b, u32::wrapping_add), 0x0200);
        assert_eq!(lanes::<8>(b, a, u32::wrapping_sub), 0x0002);
    }

    #[test]
    fn pextlw_and_ppacw_shapes() {
        let a = 0xA3A3_A3A3_A2A2_A2A2_A1A1_A1A1_A0A0_A0A0_u128;
        let b = 0xB3B3_B3B3_B2B2_B2B2_B1B1_B1B1_B0B0_B0B0_u128;
        assert_eq!(
            interleave::<32>(a, b, 0),
            0xA1A1_A1A1_B1B1_B1B1_A0A0_A0A0_B0B0_B0B0
        );
        assert_eq!(pack::<32>(a, b), 0xA2A2_A2A2_A0A0_A0A0_B2B2_B2B2_B0B0_B0B0);
    }
}

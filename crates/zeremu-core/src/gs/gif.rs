//! GIF: lê as GIFtags e distribui os dados para os registradores do GS.
//!
//! Cada caminho (PATH1 = VU1, PATH2 = VIF1, PATH3 = DMA/FIFO do GIF) guarda o próprio estado
//! de pacote, já que pacotes de caminhos diferentes não se misturam no meio.

use super::{FOG, Gs, HWREG, PRIM, RGBAQ, ST, UV, XYZ2, XYZ3, XYZF2, XYZF3, bits};

/// Estado de um caminho do GIF.
#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct GifPath {
    /// Repetições que faltam no pacote atual (0 = esperando uma tag).
    nloop: u32,
    nreg: u32,
    regs: u64,
    flg: u32,
    /// Registrador atual dentro de uma repetição.
    cur: u32,
    /// A tag atual tinha EOP.
    pub eop: bool,
    /// Q guardado por um ST em modo PACKED, para o próximo RGBAQ.
    q: u32,
}

impl GifPath {
    /// Nenhum pacote em andamento.
    pub fn idle(&self) -> bool {
        self.nloop == 0
    }
}

impl Gs {
    /// Entrega um quadword ao GIF pelo caminho `path` (0, 1 ou 2).
    pub fn gif_write(&mut self, path: usize, q: u128) {
        let mut p = self.paths[path];
        if p.nloop == 0 {
            // Nova GIFtag.
            let lo = q as u64;
            p.nloop = bits(lo, 0, 15);
            p.eop = lo >> 15 & 1 != 0;
            let pre = lo >> 46 & 1 != 0;
            p.flg = bits(lo, 58, 2);
            p.nreg = match bits(lo, 60, 4) {
                0 => 16,
                n => n,
            };
            p.regs = (q >> 64) as u64;
            p.cur = 0;
            if pre && p.flg == 0 {
                self.write_reg(PRIM, u64::from(bits(lo, 47, 11)));
            }
            self.paths[path] = p;
            return;
        }
        match p.flg {
            0 => {
                self.packed(&mut p, q);
                p.cur += 1;
                if p.cur >= p.nreg {
                    p.cur = 0;
                    p.nloop -= 1;
                }
            }
            1 => {
                for half in [q as u64, (q >> 64) as u64] {
                    if p.nloop == 0 {
                        break;
                    }
                    let reg = ((p.regs >> (p.cur * 4)) & 0xF) as u32;
                    self.reglist(reg, half);
                    p.cur += 1;
                    if p.cur >= p.nreg {
                        p.cur = 0;
                        p.nloop -= 1;
                    }
                }
            }
            _ => {
                self.write_reg(HWREG, q as u64);
                self.write_reg(HWREG, (q >> 64) as u64);
                p.nloop -= 1;
            }
        }
        self.paths[path] = p;
    }

    fn packed(&mut self, p: &mut GifPath, q: u128) {
        let reg = ((p.regs >> (p.cur * 4)) & 0xF) as u32;
        let lo = q as u64;
        let hi = (q >> 64) as u64;
        let w = |i: u32| (q >> (32 * i)) as u32;
        match reg {
            0x0 => self.write_reg(PRIM, lo & 0x7FF),
            0x1 => {
                let v = u64::from(w(0) & 0xFF)
                    | (u64::from(w(1) & 0xFF) << 8)
                    | (u64::from(w(2) & 0xFF) << 16)
                    | (u64::from(w(3) & 0xFF) << 24)
                    | (u64::from(p.q) << 32);
                self.write_reg(RGBAQ, v);
            }
            0x2 => {
                p.q = w(2);
                self.write_reg(ST, lo);
            }
            0x3 => self.write_reg(
                UV,
                u64::from(w(0) & 0x3FFF) | (u64::from(w(1) & 0x3FFF) << 16),
            ),
            0x4 | 0xC => {
                let v = u64::from(w(0) & 0xFFFF)
                    | (u64::from(w(1) & 0xFFFF) << 16)
                    | (u64::from((w(2) >> 4) & 0xFF_FFFF) << 32)
                    | (u64::from((w(3) >> 4) & 0xFF) << 56);
                let adc = reg == 0xC || hi >> 47 & 1 != 0;
                self.write_reg(if adc { XYZF3 } else { XYZF2 }, v);
            }
            0x5 | 0xD => {
                let v = u64::from(w(0) & 0xFFFF)
                    | (u64::from(w(1) & 0xFFFF) << 16)
                    | (u64::from(w(2)) << 32);
                let adc = reg == 0xD || hi >> 47 & 1 != 0;
                self.write_reg(if adc { XYZ3 } else { XYZ2 }, v);
            }
            0xA => self.write_reg(FOG, u64::from((w(3) >> 4) & 0xFF) << 56),
            0xE => self.write_reg((hi & 0xFF) as usize, lo),
            0xF => {}
            r => self.write_reg(r as usize, lo),
        }
    }

    fn reglist(&mut self, reg: u32, v: u64) {
        match reg {
            0xE | 0xF => {}
            r => self.write_reg(r as usize, v),
        }
    }
}

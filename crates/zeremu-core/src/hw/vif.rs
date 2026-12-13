//! VIF1: decodifica os códigos VIF que chegam pelo DMA 1 (ou pela FIFO em 0x10005000).
//!
//! DIRECT/DIRECTHL repassam dados ao GIF (PATH2); UNPACK descompacta vetores na memória de
//! dados do VU1; MPG carrega microprograma; MSCAL/MSCNT disparam o VU1.

use crate::bus::Bus;

/// Deslocamentos dentro da área do VU no barramento.
const VU0_DATA: usize = 0x4000;
const VU0_SIZE: usize = 0x1000;
pub(crate) const VU1_CODE: usize = 0x8000;
pub(crate) const VU1_DATA: usize = 0xC000;
const VU1_CODE_SIZE: usize = 0x4000;
const VU1_DATA_SIZE: usize = 0x4000;

#[derive(Debug, Default)]
pub(crate) struct Vif {
    /// Comando em andamento (código completo) e os dados que ele ainda espera.
    code: u32,
    need: usize,
    buf: Vec<u32>,
    cl: u32,
    wl: u32,
    mode: u32,
    mask: u32,
    row: [u32; 4],
    col: [u32; 4],
    base: u32,
    ofst: u32,
    tops: u32,
    top: u32,
    itops: u32,
    pub itop: u32,
    dbf: bool,
    pub mark: u32,
    /// Palavras da FIFO (0x10005000) esperando completar um quadword.
    pub fifo: [u32; 4],
    // Estatísticas
    pub direct_qw: u64,
    pub unpacks: u64,
    pub mscals: u64,
    pub mpgs: u64,
    /// Contagem de cada comando (depuração).
    pub cmds: Vec<u64>,
}

/// Palavras de dados de um UNPACK com `num` vetores escritos.
fn unpack_words(cmd: u32, num: u32, cl: u32, wl: u32) -> usize {
    let vn = (cmd >> 2) & 3;
    let vl = cmd & 3;
    let inputs = if wl <= cl || wl == 0 {
        num
    } else {
        (num / wl) * cl + (num % wl).min(cl)
    };
    let bits = if vn == 3 && vl == 3 {
        16
    } else {
        (vn + 1) * (32 >> vl)
    };
    (inputs * bits).div_ceil(32) as usize
}

impl Bus {
    /// Recebe palavras para o VIF1 (DMA ou FIFO).
    pub(crate) fn vif1_feed(&mut self, words: &[u32]) {
        for &w in words {
            let v = &mut self.hw.vif1;
            if v.need > 0 {
                v.buf.push(w);
                v.need -= 1;
                if v.need == 0 {
                    self.vif1_run();
                }
                continue;
            }
            self.vif1_command(w);
        }
    }

    fn vif1_command(&mut self, w: u32) {
        let cmd = (w >> 24) & 0x7F;
        let imm = w & 0xFFFF;
        let num = (w >> 16) & 0xFF;
        let v = &mut self.hw.vif1;
        if v.cmds.is_empty() {
            v.cmds = vec![0; 128];
        }
        v.cmds[cmd as usize] += 1;
        v.code = w;
        v.buf.clear();
        v.need = 0;
        match cmd {
            0x00 => {}
            0x01 => {
                v.cl = imm & 0xFF;
                v.wl = imm >> 8;
            }
            0x02 => {
                v.ofst = imm & 0x3FF;
                v.dbf = false;
                v.tops = v.base;
            }
            0x03 => v.base = imm & 0x3FF,
            0x04 => v.itops = imm & 0x3FF,
            0x05 => v.mode = imm & 3,
            0x06 => {}
            0x07 => v.mark = imm,
            0x10 | 0x11 | 0x13 => {}
            0x14 | 0x15 | 0x17 => {
                let addr = if cmd == 0x17 { None } else { Some(imm * 8) };
                let v = &mut self.hw.vif1;
                v.mscals += 1;
                v.top = v.tops;
                v.itop = v.itops;
                v.dbf = !v.dbf;
                v.tops = if v.dbf { v.base + v.ofst } else { v.base };
                self.vu1_start(addr);
            }
            0x20 => v.need = 1,
            0x30 | 0x31 => v.need = 4,
            0x4A => v.need = (if num == 0 { 256 } else { num as usize }) * 2,
            0x50 | 0x51 => v.need = (if imm == 0 { 65536 } else { imm as usize }) * 4,
            0x60..=0x7F => {
                let n = if num == 0 { 256 } else { num };
                v.need = unpack_words(cmd, n, v.cl, v.wl);
            }
            _ => {}
        }
        if self.hw.vif1.need == 0 && matches!(cmd, 0x60..=0x7F) {
            self.vif1_run();
        }
    }

    /// Executa o comando atual com todos os dados recebidos.
    fn vif1_run(&mut self) {
        let code = self.hw.vif1.code;
        let cmd = (code >> 24) & 0x7F;
        let imm = code & 0xFFFF;
        let buf = std::mem::take(&mut self.hw.vif1.buf);
        match cmd {
            0x20 => self.hw.vif1.mask = buf[0],
            0x30 => self.hw.vif1.row.copy_from_slice(&buf[..4]),
            0x31 => self.hw.vif1.col.copy_from_slice(&buf[..4]),
            0x4A => {
                self.hw.vif1.mpgs += 1;
                let mut a = (imm as usize * 8) % VU1_CODE_SIZE;
                for w in &buf {
                    let o = VU1_CODE + a;
                    self.vu[o..o + 4].copy_from_slice(&w.to_le_bytes());
                    a = (a + 4) % VU1_CODE_SIZE;
                }
            }
            0x50 | 0x51 => {
                for q in buf.as_chunks::<4>().0 {
                    let v = q
                        .iter()
                        .rev()
                        .fold(0u128, |acc, &w| (acc << 32) | u128::from(w));
                    self.hw.vif1.direct_qw += 1;
                    self.hw.gs.gif_write(1, v);
                }
                self.gs_irq();
            }
            0x60..=0x7F => self.vif1_unpack(code, &buf),
            _ => {}
        }
        self.hw.vif1.buf = buf;
        self.hw.vif1.buf.clear();
    }

    fn vif1_unpack(&mut self, code: u32, data: &[u32]) {
        let v = &mut self.hw.vif1;
        v.unpacks += 1;
        let cmd = (code >> 24) & 0x7F;
        let vn = (cmd >> 2) & 3;
        let vl = cmd & 3;
        let masked = cmd & 0x10 != 0;
        let usn = code & (1 << 14) != 0;
        let flg = code & (1 << 15) != 0;
        let num = match (code >> 16) & 0xFF {
            0 => 256,
            n => n,
        };
        let mut addr = code & 0x3FF;
        if flg {
            addr += v.tops;
        }
        let (cl, wl) = (v.cl.max(1), v.wl.max(1));
        let bits = if vn == 3 && vl == 3 { 16 } else { 32 >> vl };
        let comps = (vn + 1) as usize;
        // Leitor de campos de `bits` bits do fluxo de entrada.
        let mut bitpos = 0usize;
        let mut read = |n: u32| -> u32 {
            let w = data.get(bitpos / 32).copied().unwrap_or(0);
            let x = if n == 32 {
                w
            } else {
                (w >> (bitpos % 32)) & ((1 << n) - 1)
            };
            bitpos += n as usize;
            x
        };
        let ext = |x: u32, n: u32| -> u32 {
            if usn || n == 32 {
                x
            } else {
                ((x << (32 - n)) as i32 >> (32 - n)) as u32
            }
        };
        let (mode, mask, mut row, col) = (v.mode, v.mask, v.row, v.col);
        let mut out: Vec<(u32, [Option<u32>; 4])> = Vec::with_capacity(num as usize);
        for i in 0..num {
            let cycle = i % wl;
            let dst = addr + (i / wl) * cl + cycle;
            let fill = wl > cl && cycle >= cl;
            let mut comp = [0u32; 4];
            if !fill {
                if vn == 3 && vl == 3 {
                    let c = read(16);
                    comp = [
                        (c & 0x1F) << 3,
                        ((c >> 5) & 0x1F) << 3,
                        ((c >> 10) & 0x1F) << 3,
                        ((c >> 15) & 1) << 7,
                    ];
                } else {
                    let mut raw = [0u32; 4];
                    for r in raw.iter_mut().take(comps) {
                        *r = ext(read(bits), bits);
                    }
                    comp = match comps {
                        1 => [raw[0]; 4],
                        2 => [raw[0], raw[1], raw[0], raw[1]],
                        3 => [raw[0], raw[1], raw[2], 0],
                        _ => raw,
                    };
                }
            }
            let mut res = [None; 4];
            for (k, r) in res.iter_mut().enumerate() {
                let sel = if masked || fill {
                    let m = (mask >> ((cycle.min(3) * 8) + k as u32 * 2)) & 3;
                    if fill && m == 0 { 1 } else { m }
                } else {
                    0
                };
                *r = match sel {
                    0 => Some(match mode {
                        1 => comp[k].wrapping_add(row[k]),
                        2 => {
                            row[k] = row[k].wrapping_add(comp[k]);
                            row[k]
                        }
                        _ => comp[k],
                    }),
                    1 => Some(row[k]),
                    2 => Some(col[cycle.min(3) as usize]),
                    _ => None,
                };
            }
            out.push((dst, res));
        }
        v.row = row;
        for (dst, res) in out {
            let base = VU1_DATA + ((dst as usize * 16) % VU1_DATA_SIZE);
            for (k, r) in res.iter().enumerate() {
                if let Some(x) = r {
                    let o = base + k * 4;
                    self.vu[o..o + 4].copy_from_slice(&x.to_le_bytes());
                }
            }
        }
    }

    /// Executa uma instrução macro do VU0 com acesso à memória de dados dele.
    pub(crate) fn vu0_macro(&mut self, vu0: &mut crate::vu::Vu, ins: u32) -> Option<u32> {
        let (code, data) = self.vu[..VU0_DATA + VU0_SIZE].split_at_mut(VU0_DATA);
        let mut io = crate::vu::VuIo {
            code: &code[..VU0_SIZE],
            data,
            gs: None,
            top: 0,
            itop: 0,
        };
        vu0.macro_op(ins, &mut io)
    }

    /// Roda um microprograma do VU0 (VCALLMS) até o bit E.
    pub(crate) fn vu0_run(&mut self, vu0: &mut crate::vu::Vu, addr: u32) {
        let (code, data) = self.vu[..VU0_DATA + VU0_SIZE].split_at_mut(VU0_DATA);
        let mut io = crate::vu::VuIo {
            code: &code[..VU0_SIZE],
            data,
            gs: None,
            top: 0,
            itop: 0,
        };
        vu0.run(Some(addr), &mut io);
    }

    /// Dispara o microprograma do VU1 (`None` = continua de onde parou).
    pub(crate) fn vu1_start(&mut self, addr: Option<u32>) {
        let Bus { vu, hw, .. } = self;
        let (code, data) = vu[VU1_CODE..VU1_DATA + VU1_DATA_SIZE].split_at_mut(VU1_CODE_SIZE);
        let mut io = crate::vu::VuIo {
            code,
            data,
            gs: Some(&mut hw.gs),
            top: hw.vif1.top,
            itop: hw.vif1.itop,
        };
        hw.vu1.run(addr, &mut io);
        self.gs_irq();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpack_v4_32_copies_quadwords_to_vu1_data() {
        let mut bus = Bus::new();
        // STCYCL cl=1 wl=1, UNPACK V4-32 num=2 addr=3
        let words = [0x0100_0101, 0x6C02_0003, 1, 2, 3, 4, 5, 6, 7, 8];
        bus.vif1_feed(&words);
        let at = |q: usize, k: usize| {
            let o = VU1_DATA + q * 16 + k * 4;
            u32::from_le_bytes(bus.vu[o..o + 4].try_into().unwrap())
        };
        assert_eq!([at(3, 0), at(3, 3), at(4, 0), at(4, 3)], [1, 4, 5, 8]);
    }

    #[test]
    fn unpack_v2_16_sign_extends() {
        let mut bus = Bus::new();
        let words = [0x0100_0101, 0x6501_0000, 0x0002_FFFF];
        bus.vif1_feed(&words);
        let o = VU1_DATA;
        let x = u32::from_le_bytes(bus.vu[o..o + 4].try_into().unwrap());
        let y = u32::from_le_bytes(bus.vu[o + 4..o + 8].try_into().unwrap());
        assert_eq!((x, y), (u32::MAX, 2));
    }

    #[test]
    fn direct_feeds_gif_path2() {
        let mut bus = Bus::new();
        // DIRECT 2 qwords: GIFtag NLOOP=1 A+D, e FINISH
        let tag = [1 | (1 << 15), 1 << 28, 0xE, 0];
        let ad = [0, 0, 0x61, 0];
        let mut words = vec![0x5000_0002];
        words.extend(tag);
        words.extend(ad);
        bus.hw.gs.imr = 0;
        bus.vif1_feed(&words);
        assert_eq!(bus.hw.vif1.direct_qw, 2);
        assert_ne!(bus.hw.gs.csr & 2, 0);
    }
}

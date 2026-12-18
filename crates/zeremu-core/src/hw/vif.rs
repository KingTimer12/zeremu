//! VIF0 e VIF1: decodificam os códigos VIF que chegam pelos DMA 0 e 1 (ou pelas FIFOs em
//! 0x10004000 e 0x10005000).
//!
//! UNPACK descompacta vetores na memória de dados do VU; MPG carrega microprograma;
//! MSCAL/MSCNT disparam o VU. Só o VIF1 tem DIRECT/DIRECTHL (dados ao GIF pelo PATH2) e
//! buffer duplo (BASE/OFFSET).

use crate::bus::Bus;

/// Deslocamentos dentro da área do VU no barramento.
const VU0_DATA: usize = 0x4000;
const VU0_SIZE: usize = 0x1000;
const VU0_CODE: usize = 0;
pub(crate) const VU1_CODE: usize = 0x8000;
pub(crate) const VU1_DATA: usize = 0xC000;
const VU1_CODE_SIZE: usize = 0x4000;
const VU1_DATA_SIZE: usize = 0x4000;

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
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

/// Memória de código e de dados (início, tamanho) do VU de cada VIF.
const fn vu_mem(u: usize) -> ((usize, usize), (usize, usize)) {
    if u == 0 {
        ((VU0_CODE, VU0_SIZE), (VU0_DATA, VU0_SIZE))
    } else {
        ((VU1_CODE, VU1_CODE_SIZE), (VU1_DATA, VU1_DATA_SIZE))
    }
}

impl super::Hw {
    pub(crate) fn vif(&mut self, u: usize) -> &mut Vif {
        if u == 0 {
            &mut self.vif0
        } else {
            &mut self.vif1
        }
    }
}

impl Bus {
    /// Recebe palavras para o VIF1 (DMA ou FIFO).
    pub(crate) fn vif1_feed(&mut self, words: &[u32]) {
        self.vif_feed(1, words);
    }

    /// Recebe palavras para o VIF `u` (0 ou 1).
    pub(crate) fn vif_feed(&mut self, u: usize, words: &[u32]) {
        for &w in words {
            let v = self.hw.vif(u);
            if v.need > 0 {
                v.buf.push(w);
                v.need -= 1;
                if v.need == 0 {
                    self.vif_run(u);
                }
                continue;
            }
            self.vif_command(u, w);
        }
    }

    fn vif_command(&mut self, u: usize, w: u32) {
        let cmd = (w >> 24) & 0x7F;
        let imm = w & 0xFFFF;
        let num = (w >> 16) & 0xFF;
        let v = self.hw.vif(u);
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
                let v = self.hw.vif(u);
                v.mscals += 1;
                v.top = v.tops;
                v.itop = v.itops;
                if u == 0 {
                    // O VU0 é do EE: a máquina o dispara no próximo passo do hardware.
                    self.hw.vu0_start = Some(addr);
                } else {
                    v.dbf = !v.dbf;
                    v.tops = if v.dbf { v.base + v.ofst } else { v.base };
                    self.vu1_start(addr);
                }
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
        if self.hw.vif(u).need == 0 && matches!(cmd, 0x60..=0x7F) {
            self.vif_run(u);
        }
    }

    /// Executa o comando atual com todos os dados recebidos.
    fn vif_run(&mut self, u: usize) {
        let code = self.hw.vif(u).code;
        let cmd = (code >> 24) & 0x7F;
        let imm = code & 0xFFFF;
        let buf = std::mem::take(&mut self.hw.vif(u).buf);
        let ((code_base, code_size), _) = vu_mem(u);
        match cmd {
            0x20 => self.hw.vif(u).mask = buf[0],
            0x30 => self.hw.vif(u).row.copy_from_slice(&buf[..4]),
            0x31 => self.hw.vif(u).col.copy_from_slice(&buf[..4]),
            0x4A => {
                self.hw.vif(u).mpgs += 1;
                let mut a = (imm as usize * 8) % code_size;
                for w in &buf {
                    let o = code_base + a;
                    self.vu[o..o + 4].copy_from_slice(&w.to_le_bytes());
                    a = (a + 4) % code_size;
                }
            }
            0x50 | 0x51 if u == 1 => {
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
            0x60..=0x7F => self.vif_unpack(u, code, &buf),
            _ => {}
        }
        let v = self.hw.vif(u);
        v.buf = buf;
        v.buf.clear();
    }

    fn vif_unpack(&mut self, u: usize, code: u32, data: &[u32]) {
        let (_, (data_base, data_size)) = vu_mem(u);
        let v = self.hw.vif(u);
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
            // Pula (CL > WL) ou preenche (WL > CL): cada ciclo ocupa max(CL, WL) quadwords.
            let dst = addr + (i / wl) * cl.max(wl) + cycle;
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
            let base = data_base + ((dst as usize * 16) % data_size);
            for (k, r) in res.iter().enumerate() {
                if let Some(x) = r {
                    let o = base + k * 4;
                    self.vu[o..o + 4].copy_from_slice(&x.to_le_bytes());
                }
            }
        }
    }

    /// Dá ao VU0 acesso à memória de código e de dados dele.
    fn with_vu0<R>(
        &mut self,
        vu0: &mut crate::vu::Vu,
        f: impl FnOnce(&mut crate::vu::Vu, &mut crate::vu::VuIo) -> R,
    ) -> R {
        let (code, data) = self.vu[..VU0_DATA + VU0_SIZE].split_at_mut(VU0_DATA);
        let mut io = crate::vu::VuIo {
            code: &code[..VU0_SIZE],
            data,
            gs: None,
            top: 0,
            itop: 0,
        };
        f(vu0, &mut io)
    }

    /// Executa uma instrução macro do VU0 (antes, termina o microprograma em andamento).
    pub(crate) fn vu0_macro(&mut self, vu0: &mut crate::vu::Vu, ins: u32) -> Option<u32> {
        self.with_vu0(vu0, |vu, io| {
            vu.resume(io, false);
            vu.macro_op(ins, io)
        })
    }

    /// VCALLMS: termina o microprograma anterior e começa outro, que roda até o
    /// primeiro bit M (onde o EE pode trocar dados com ele) ou até o fim. Dali em
    /// diante ele acompanha o EE ciclo a ciclo (`vu0_follow`).
    pub(crate) fn vu0_call(&mut self, vu0: &mut crate::vu::Vu, addr: u32, ee_cycles: u64) {
        self.with_vu0(vu0, |vu, io| {
            vu.resume(io, false);
            vu.start(Some(addr));
            vu.resume(io, true);
            vu.follow(io, ee_cycles);
        });
    }

    /// Deixa o VU0 andar o tanto que o EE andou.
    pub(crate) fn vu0_follow(&mut self, vu0: &mut crate::vu::Vu, ee_cycles: u64) {
        self.with_vu0(vu0, |vu, io| vu.follow(io, ee_cycles));
    }

    /// Roda um microprograma do VU0 até o bit E.
    pub(crate) fn vu0_run(&mut self, vu0: &mut crate::vu::Vu, addr: u32) {
        self.with_vu0(vu0, |vu, io| {
            vu.resume(io, false);
            vu.run(Some(addr), io);
        });
    }

    /// Transferência com interlock: o VU0 anda até o próximo bit M.
    pub(crate) fn vu0_sync_m(&mut self, vu0: &mut crate::vu::Vu) {
        self.with_vu0(vu0, |vu, io| vu.sync_m(io));
    }

    /// Termina o microprograma em andamento do VU0.
    pub(crate) fn vu0_finish(&mut self, vu0: &mut crate::vu::Vu) {
        self.with_vu0(vu0, |vu, io| vu.resume(io, false));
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
    fn vif0_loads_vu0_code_and_data_and_queues_mscal() {
        let mut bus = Bus::new();
        // MPG 1 instrução em 0, STCYCL 1/1, UNPACK V4-32 num=1 addr=2, MSCAL 0
        let words = [
            0x4A01_0000,
            0xAAAA_AAAA,
            0xBBBB_BBBB,
            0x0100_0101,
            0x6C01_0002,
            9,
            8,
            7,
            6,
            0x1400_0000,
        ];
        bus.vif_feed(0, &words);
        let w = |o: usize| u32::from_le_bytes(bus.vu[o..o + 4].try_into().unwrap());
        assert_eq!((w(VU0_CODE), w(VU0_CODE + 4)), (0xAAAA_AAAA, 0xBBBB_BBBB));
        assert_eq!(w(VU0_DATA + 2 * 16), 9);
        assert_eq!(w(VU1_DATA + 2 * 16), 0, "não vaza para o VU1");
        assert_eq!(bus.hw.vu0_start, Some(Some(0)));
    }

    #[test]
    fn fill_mode_writes_each_cycle_contiguously() {
        let mut bus = Bus::new();
        // STROW 9,9,9,9; STCYCL cl=1 wl=2; UNPACK V4-32 num=4 addr=0 (2 quadwords de dados)
        let words = [
            0x3000_0000, 9, 9, 9, 9, 0x0100_0201, 0x6C04_0000, 1, 2, 3, 4, 5, 6, 7, 8,
        ];
        bus.vif1_feed(&words);
        let at = |q: usize| {
            let o = VU1_DATA + q * 16;
            u32::from_le_bytes(bus.vu[o..o + 4].try_into().unwrap())
        };
        assert_eq!([at(0), at(1), at(2), at(3)], [1, 9, 5, 9]);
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

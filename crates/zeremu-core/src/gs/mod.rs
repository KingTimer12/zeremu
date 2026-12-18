//! Graphics Synthesizer: memória local de 4 MiB, registradores, transferências de imagem,
//! o GIF que entrega pacotes ao GS e a leitura do quadro exibido.
//!
//! O desenho é feito em software, direto na memória local, no formato do hardware, ou na placa
//! de vídeo (`gpu.rs`) com a mesma memória num buffer da GPU.

mod draw;
mod gif;
mod gpu;
pub mod swizzle;

use swizzle::*;

pub use gif::GifPath;

/// Bytes da memória local.
const VRAM: usize = 4 << 20;

// Endereços dos registradores gerais.
pub const PRIM: usize = 0x00;
pub const RGBAQ: usize = 0x01;
pub const ST: usize = 0x02;
pub const UV: usize = 0x03;
pub const XYZF2: usize = 0x04;
pub const XYZ2: usize = 0x05;
pub const TEX0_1: usize = 0x06;
pub const CLAMP_1: usize = 0x08;
pub const FOG: usize = 0x0A;
pub const XYZF3: usize = 0x0C;
pub const XYZ3: usize = 0x0D;
pub const TEX1_1: usize = 0x14;
pub const TEX2_1: usize = 0x16;
pub const XYOFFSET_1: usize = 0x18;
pub const PRMODECONT: usize = 0x1A;
pub const PRMODE: usize = 0x1B;
pub const TEXCLUT: usize = 0x1C;
pub const TEXA: usize = 0x3B;
pub const FOGCOL: usize = 0x3D;
pub const SCISSOR_1: usize = 0x40;
pub const ALPHA_1: usize = 0x42;
pub const DTHE: usize = 0x45;
pub const COLCLAMP: usize = 0x46;
pub const TEST_1: usize = 0x47;
pub const PABE: usize = 0x49;
pub const FBA_1: usize = 0x4A;
pub const FRAME_1: usize = 0x4C;
pub const ZBUF_1: usize = 0x4E;
pub const BITBLTBUF: usize = 0x50;
pub const TRXPOS: usize = 0x51;
pub const TRXREG: usize = 0x52;
pub const TRXDIR: usize = 0x53;
pub const HWREG: usize = 0x54;
pub const SIGNAL: usize = 0x60;
pub const FINISH: usize = 0x61;
pub const LABEL: usize = 0x62;

/// Campo de bits `[lo, lo+len)` de um registrador.
#[inline]
pub(crate) fn bits(v: u64, lo: u32, len: u32) -> u32 {
    ((v >> lo) & ((1u64 << len) - 1)) as u32
}

/// Um quadro pronto para a tela, em RGBA8.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Um vértice já decodificado.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Vertex {
    /// Posição em pixels de janela (com 4 bits de fração).
    pub x: i32,
    pub y: i32,
    pub z: u32,
    pub rgba: [u8; 4],
    pub s: f32,
    pub t: f32,
    pub q: f32,
    /// Coordenadas de texel com 4 bits de fração.
    pub u: u32,
    pub v: u32,
    pub fog: u8,
}

/// Transferência de imagem em andamento (host -> memória local).
#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Transfer {
    active: bool,
    x: u32,
    y: u32,
    /// Nibbles que sobraram do último dado para formatos de 24 bits.
    pending: u64,
    pending_bits: u32,
}

/// O GS inteiro.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Gs {
    pub(crate) vram: Vec<u8>,
    #[serde(with = "serde_big_array::BigArray")]
    pub(crate) regs: [u64; 0x63],
    /// Registradores privilegiados de PMODE a BGCOLOR (0x12000000 + i * 0x10).
    pub(crate) pregs: [u64; 15],
    pub csr: u64,
    pub imr: u64,
    siglblid: u64,
    /// Campo do entrelaçado (alterna por quadro).
    pub field: bool,
    /// Uma interrupção do GS ficou pendente (o INTC do EE a recolhe).
    pub irq: bool,
    pub(crate) queue: [Vertex; 3],
    pub(crate) queued: usize,
    /// Vértices de leque guardam o primeiro.
    pub(crate) fan_first: Option<Vertex>,
    #[serde(with = "serde_big_array::BigArray")]
    pub(crate) clut: [u32; 256],
    /// A CLUT carregada está em PSMCT16 (os valores são 16 bits).
    pub(crate) clut16: bool,
    clut_cbp: [u32; 2],
    xfer: Transfer,
    pub(crate) paths: [GifPath; 3],
    /// Pixels desenhados desde o boot (estatística).
    pub pixels: u64,
    pub prims: u64,
    /// GS na placa de vídeo; quando ligado, a memória local de verdade está lá e `vram`/`clut`
    /// só valem depois de [`Gs::sync`].
    #[serde(skip)]
    pub(crate) gpu: Option<Box<gpu::GpuGs>>,
}

impl std::fmt::Debug for Gs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gs")
            .field("csr", &self.csr)
            .field("prims", &self.prims)
            .finish_non_exhaustive()
    }
}

impl Default for Gs {
    fn default() -> Self {
        Self {
            vram: vec![0; VRAM],
            regs: [0; 0x63],
            pregs: [0; 15],
            csr: 0,
            imr: 0x7F00,
            siglblid: 0,
            field: false,
            irq: false,
            queue: [Vertex::default(); 3],
            queued: 0,
            fan_first: None,
            clut: [0; 256],
            clut16: false,
            clut_cbp: [u32::MAX; 2],
            xfer: Transfer::default(),
            paths: Default::default(),
            pixels: 0,
            prims: 0,
            gpu: None,
        }
    }
}

impl Gs {
    // ---------- placa de vídeo ----------

    /// Passa a desenhar na placa de vídeo. Devolve o nome do adaptador, ou `None` se não houver
    /// GPU utilizável (o GS continua em software).
    pub fn enable_gpu(&mut self) -> Option<String> {
        let mut g = gpu::GpuGs::new()?;
        g.upload(&self.vram, &self.clut);
        let name = g.adapter.clone();
        self.gpu = Some(Box::new(g));
        Some(name)
    }

    /// Traz a memória local e a CLUT da GPU para a CPU (no-op em software).
    pub fn sync(&mut self) {
        if let Some(g) = self.gpu.as_deref_mut() {
            g.read_back(&mut self.vram, &mut self.clut);
        }
    }

    // ---------- memória local ----------

    #[inline]
    pub(crate) fn rd32(&self, word: usize) -> u32 {
        let i = (word * 4) & (VRAM - 1);
        u32::from_le_bytes([
            self.vram[i],
            self.vram[i + 1],
            self.vram[i + 2],
            self.vram[i + 3],
        ])
    }

    #[inline]
    pub(crate) fn wr32(&mut self, word: usize, v: u32) {
        let i = (word * 4) & (VRAM - 1);
        self.vram[i..i + 4].copy_from_slice(&v.to_le_bytes());
    }

    #[inline]
    fn rd16(&self, half: usize) -> u16 {
        let i = (half * 2) & (VRAM - 1);
        u16::from_le_bytes([self.vram[i], self.vram[i + 1]])
    }

    #[inline]
    fn wr16(&mut self, half: usize, v: u16) {
        let i = (half * 2) & (VRAM - 1);
        self.vram[i..i + 2].copy_from_slice(&v.to_le_bytes());
    }

    #[inline]
    fn rd4(&self, nib: usize) -> u32 {
        let b = self.vram[(nib >> 1) & (VRAM - 1)];
        u32::from(if nib & 1 != 0 { b >> 4 } else { b & 0xF })
    }

    #[inline]
    fn wr4(&mut self, nib: usize, v: u32) {
        let i = (nib >> 1) & (VRAM - 1);
        let b = &mut self.vram[i];
        *b = if nib & 1 != 0 {
            (*b & 0x0F) | ((v as u8 & 0xF) << 4)
        } else {
            (*b & 0xF0) | (v as u8 & 0xF)
        };
    }

    /// Lê o valor bruto de um pixel num formato (sem conversão de cor).
    pub(crate) fn read_pixel(&self, psm: u32, bp: u32, bw: u32, x: u32, y: u32) -> u32 {
        match psm {
            PSMCT32 | PSMZ32 => self.rd32(addr32(bp, bw, x, y)),
            PSMCT24 | PSMZ24 => self.rd32(addr32(bp, bw, x, y)) & 0xFF_FFFF,
            PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => u32::from(self.rd16(addr16(bp, bw, x, y))),
            PSMT8 => u32::from(self.vram[addr8(bp, bw, x, y) & (VRAM - 1)]),
            PSMT4 => self.rd4(addr4(bp, bw, x, y)),
            PSMT8H => self.rd32(addr32(bp, bw, x, y)) >> 24,
            PSMT4HL => (self.rd32(addr32(bp, bw, x, y)) >> 24) & 0xF,
            PSMT4HH => self.rd32(addr32(bp, bw, x, y)) >> 28,
            _ => self.rd32(addr32(bp, bw, x, y)),
        }
    }

    /// Escreve o valor bruto de um pixel; `mask` tem 1 nos bits que não mudam.
    #[expect(
        clippy::too_many_arguments,
        reason = "endereço completo de um pixel do GS"
    )]
    pub(crate) fn write_pixel(
        &mut self,
        psm: u32,
        bp: u32,
        bw: u32,
        x: u32,
        y: u32,
        v: u32,
        mask: u32,
    ) {
        match psm {
            PSMCT32 | PSMZ32 => {
                let a = addr32(bp, bw, x, y);
                let old = self.rd32(a);
                self.wr32(a, (old & mask) | (v & !mask));
            }
            PSMCT24 | PSMZ24 => {
                let a = addr32(bp, bw, x, y);
                let old = self.rd32(a);
                let m = mask | 0xFF00_0000;
                self.wr32(a, (old & m) | (v & !m));
            }
            PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => {
                let a = addr16(bp, bw, x, y);
                let old = u32::from(self.rd16(a));
                self.wr16(a, ((old & mask) | (v & !mask)) as u16);
            }
            PSMT8 => {
                let a = addr8(bp, bw, x, y) & (VRAM - 1);
                self.vram[a] = v as u8;
            }
            PSMT4 => self.wr4(addr4(bp, bw, x, y), v),
            PSMT8H => {
                let a = addr32(bp, bw, x, y);
                let old = self.rd32(a);
                self.wr32(a, (old & 0x00FF_FFFF) | (v << 24));
            }
            PSMT4HL => {
                let a = addr32(bp, bw, x, y);
                let old = self.rd32(a);
                self.wr32(a, (old & !0x0F00_0000) | ((v & 0xF) << 24));
            }
            PSMT4HH => {
                let a = addr32(bp, bw, x, y);
                let old = self.rd32(a);
                self.wr32(a, (old & !0xF000_0000) | ((v & 0xF) << 28));
            }
            _ => {}
        }
    }

    // ---------- registradores privilegiados ----------

    pub(crate) fn priv_read(&self, p: u32) -> u32 {
        let high = p & 4 != 0;
        let v = if p >= 0x1200_1000 {
            match p & 0xF8 {
                // FIFO vazia, revisão 0x1B, id 0x55
                0x00 => self.csr | (u64::from(self.field) << 13) | 0x551B_4000,
                0x10 => self.imr,
                0x40 => self.siglblid,
                _ => 0,
            }
        } else {
            self.pregs
                .get(((p >> 4) & 0xF) as usize)
                .copied()
                .unwrap_or(0)
        };
        if high { (v >> 32) as u32 } else { v as u32 }
    }

    pub(crate) fn priv_write(&mut self, p: u32, v: u32) {
        let high = p & 4 != 0;
        let put = |r: &mut u64| {
            *r = if high {
                (*r & 0xFFFF_FFFF) | (u64::from(v) << 32)
            } else {
                (*r & !0xFFFF_FFFF) | u64::from(v)
            };
        };
        if p >= 0x1200_1000 {
            match p & 0xF8 {
                0x00 if !high => {
                    if v & 0x200 != 0 {
                        self.csr = 0;
                        for path in &mut self.paths {
                            *path = GifPath::default();
                        }
                    }
                    // SIGNAL/FINISH/HSINT/VSINT/EDWINT: escrever 1 limpa
                    self.csr &= !u64::from(v & 0x1F);
                }
                0x10 => put(&mut self.imr),
                0x40 => put(&mut self.siglblid),
                _ => {}
            }
        } else if let Some(r) = self.pregs.get_mut(((p >> 4) & 0xF) as usize) {
            put(r);
        }
    }

    /// Sinaliza um evento do CSR (bit) e a interrupção se a máscara do IMR (bit+8) deixar.
    pub(crate) fn raise(&mut self, bit: u32) {
        self.csr |= 1 << bit;
        if self.imr & (1 << (bit + 8)) == 0 {
            self.irq = true;
        }
    }

    // ---------- registradores gerais ----------

    /// Escreve um registrador geral do GS (vindo do GIF).
    pub fn write_reg(&mut self, reg: usize, v: u64) {
        match reg {
            PRIM => {
                self.regs[PRIM] = v;
                self.queued = 0;
                self.fan_first = None;
            }
            RGBAQ => {
                self.regs[RGBAQ] = v;
            }
            ST => {
                self.regs[ST] = v;
            }
            XYZF2 | XYZ2 | XYZF3 | XYZ3 => {
                self.regs[reg] = v;
                let fog = reg == XYZF2 || reg == XYZF3;
                let kick = reg == XYZF2 || reg == XYZ2;
                self.vertex(v, fog, kick);
            }
            FOG => self.regs[FOG] = v,
            0x06 | 0x07 => {
                // TEX0: os campos de CLUT só mudam o buffer; TEX2 é igual sem o endereço.
                self.regs[reg] = v;
                self.load_clut(v);
            }
            0x16 | 0x17 => {
                // TEX2: troca formato e CLUT do TEX0 do mesmo contexto.
                let t0 = reg - 0x10;
                let keep = self.regs[t0] & !(0xFFFF_FFE0_0000_0000 | (0x3F << 20));
                let nv = keep | (v & (0xFFFF_FFE0_0000_0000 | (0x3F << 20)));
                self.regs[t0] = nv;
                self.load_clut(nv);
            }
            TRXDIR => {
                self.regs[TRXDIR] = v;
                self.start_transfer();
            }
            HWREG => self.hwreg(v),
            SIGNAL => {
                let id = v as u32;
                let mask = (v >> 32) as u32;
                let lo = self.siglblid as u32;
                self.siglblid =
                    (self.siglblid & !0xFFFF_FFFF) | u64::from((lo & !mask) | (id & mask));
                self.raise(0);
            }
            FINISH => self.raise(1),
            LABEL => {
                let id = v as u32;
                let mask = (v >> 32) as u32;
                let hi = (self.siglblid >> 32) as u32;
                self.siglblid =
                    (self.siglblid & 0xFFFF_FFFF) | (u64::from((hi & !mask) | (id & mask)) << 32);
            }
            r if r < self.regs.len() => self.regs[r] = v,
            _ => {}
        }
    }

    /// Recebe as coordenadas de um vértice e desenha quando a primitiva fica completa.
    fn vertex(&mut self, v: u64, with_fog: bool, kick: bool) {
        let ctx = self.ctx();
        let off = self.regs[XYOFFSET_1 + ctx];
        let (ofx, ofy) = (bits(off, 0, 16) as i32, bits(off, 32, 16) as i32);
        let rgbaq = self.regs[RGBAQ];
        let st = self.regs[ST];
        let uv = self.regs[UV];
        let vert = Vertex {
            x: bits(v, 0, 16) as i32 - ofx,
            y: bits(v, 16, 16) as i32 - ofy,
            z: if with_fog {
                bits(v, 32, 24)
            } else {
                (v >> 32) as u32
            },
            rgba: [
                rgbaq as u8,
                (rgbaq >> 8) as u8,
                (rgbaq >> 16) as u8,
                (rgbaq >> 24) as u8,
            ],
            q: f32::from_bits((rgbaq >> 32) as u32),
            s: f32::from_bits(st as u32),
            t: f32::from_bits((st >> 32) as u32),
            u: bits(uv, 0, 14),
            v: bits(uv, 16, 14),
            fog: if with_fog {
                (v >> 56) as u8
            } else {
                bits(self.regs[FOG], 56, 8) as u8
            },
        };
        let prim = bits(self.regs[PRIM], 0, 3);
        let need = match prim {
            0 => 1,
            1 | 2 | 6 => 2,
            7 => 0,
            _ => 3,
        };
        if need == 0 {
            return;
        }
        if self.queued >= 3 {
            self.queued = 2;
            self.queue[0] = self.queue[1];
            self.queue[1] = self.queue[2];
        }
        self.queue[self.queued] = vert;
        self.queued += 1;
        if prim == 5 && self.fan_first.is_none() {
            self.fan_first = Some(vert);
        }
        if self.queued < need {
            return;
        }
        let q = self.queue;
        match prim {
            0 => {
                if kick {
                    self.draw_point(q[0]);
                }
                self.queued = 0;
            }
            1 => {
                if kick {
                    self.draw_line(q[0], q[1]);
                }
                self.queued = 0;
            }
            2 => {
                if kick {
                    self.draw_line(q[0], q[1]);
                }
                self.queue[0] = q[1];
                self.queued = 1;
            }
            3 => {
                if kick {
                    self.draw_triangle(q[0], q[1], q[2]);
                }
                self.queued = 0;
            }
            4 => {
                if kick {
                    self.draw_triangle(q[0], q[1], q[2]);
                }
                self.queue[0] = q[1];
                self.queue[1] = q[2];
                self.queued = 2;
            }
            5 => {
                let first = self.fan_first.unwrap_or(q[0]);
                if kick {
                    self.draw_triangle(first, q[1], q[2]);
                }
                self.queue[0] = first;
                self.queue[1] = q[2];
                self.queued = 2;
            }
            _ => {
                if kick {
                    self.draw_sprite(q[0], q[1]);
                }
                self.queued = 0;
            }
        }
    }

    /// Contexto (0 ou 1) usado pela primitiva atual.
    pub(crate) fn ctx(&self) -> usize {
        let src = if self.regs[PRMODECONT] & 1 != 0 {
            self.regs[PRIM]
        } else {
            self.regs[PRMODE]
        };
        bits(src, 9, 1) as usize
    }

    /// Atributos da primitiva atual (IIP, TME, FGE, ABE, AA1, FST, CTXT, FIX).
    pub(crate) fn attrs(&self) -> u64 {
        if self.regs[PRMODECONT] & 1 != 0 {
            self.regs[PRIM]
        } else {
            self.regs[PRMODE]
        }
    }

    // ---------- CLUT ----------

    fn load_clut(&mut self, tex0: u64) {
        let psm = bits(tex0, 20, 6);
        if psm != PSMT8 && psm != PSMT4 && psm != PSMT8H && psm != PSMT4HL && psm != PSMT4HH {
            return;
        }
        let cbp = bits(tex0, 37, 14);
        let cpsm = bits(tex0, 51, 4);
        let csm = bits(tex0, 55, 1);
        let csa = bits(tex0, 56, 5);
        let cld = bits(tex0, 61, 3);
        let load = match cld {
            1 => true,
            2 => {
                self.clut_cbp[0] = cbp;
                true
            }
            3 => {
                self.clut_cbp[1] = cbp;
                true
            }
            4 if self.clut_cbp[0] != cbp => {
                self.clut_cbp[0] = cbp;
                true
            }
            5 if self.clut_cbp[1] != cbp => {
                self.clut_cbp[1] = cbp;
                true
            }
            _ => false,
        };
        if !load {
            return;
        }
        let eight = psm == PSMT8 || psm == PSMT8H;
        let n = if eight { 256 } else { 16 };
        let base = if eight { 0 } else { (csa as usize * 16) & 0xFF };
        let texclut = self.regs[TEXCLUT];
        if let Some(g) = self.gpu.as_deref_mut() {
            let fmt = if cpsm == PSMCT32 || cpsm == PSMCT24 {
                PSMCT32
            } else {
                PSMCT16
            };
            g.load_clut(cbp, fmt, csm, texclut as u32, eight, base as u32, n as u32);
            self.clut16 = fmt == PSMCT16;
            return;
        }
        for i in 0..n {
            let (x, y) = if csm == 1 {
                // CSM2: uma linha a partir de TEXCLUT.
                (bits(texclut, 6, 6) * 16 + i as u32, bits(texclut, 12, 10))
            } else if eight {
                let j = (i & 0xE7) | ((i & 8) << 1) | ((i & 0x10) >> 1);
                ((j % 16) as u32, (j / 16) as u32)
            } else {
                ((i % 8) as u32, (i / 8) as u32)
            };
            let bw = if csm == 1 { bits(texclut, 0, 6) } else { 1 };
            let fmt = if cpsm == PSMCT32 || cpsm == PSMCT24 {
                PSMCT32
            } else {
                PSMCT16
            };
            self.clut[(base + i) & 0xFF] = self.read_pixel(fmt, cbp, bw.max(1), x, y);
        }
        self.clut16 = !(cpsm == PSMCT32 || cpsm == PSMCT24);
    }

    // ---------- transferências ----------

    fn start_transfer(&mut self) {
        let dir = bits(self.regs[TRXDIR], 0, 2);
        self.xfer = Transfer::default();
        if let Some(g) = self.gpu.as_deref_mut() {
            g.begin_write();
        }
        match dir {
            0 => self.xfer.active = true,
            2 => self.local_copy(),
            _ => {}
        }
    }

    fn local_copy(&mut self) {
        let b = self.regs[BITBLTBUF];
        let (sbp, sbw, spsm) = (bits(b, 0, 14), bits(b, 16, 6), bits(b, 24, 6));
        let (dbp, dbw, dpsm) = (bits(b, 32, 14), bits(b, 48, 6), bits(b, 56, 6));
        let p = self.regs[TRXPOS];
        let (sx, sy, dx, dy) = (
            bits(p, 0, 11),
            bits(p, 16, 11),
            bits(p, 32, 11),
            bits(p, 48, 11),
        );
        let r = self.regs[TRXREG];
        let (w, h) = (bits(r, 0, 12), bits(r, 32, 12));
        if let Some(g) = self.gpu.as_deref_mut() {
            g.local_copy([spsm, sbp, sbw, sx, sy], [dpsm, dbp, dbw, dx, dy], w, h);
            return;
        }
        for y in 0..h {
            for x in 0..w {
                let v = self.read_pixel(spsm, sbp, sbw, (sx + x) & 2047, (sy + y) & 2047);
                self.write_pixel(dpsm, dbp, dbw, (dx + x) & 2047, (dy + y) & 2047, v, 0);
            }
        }
    }

    /// Recebe 64 bits de dados de imagem (HWREG ou modo IMAGE do GIF).
    pub fn hwreg(&mut self, data: u64) {
        if !self.xfer.active {
            return;
        }
        let b = self.regs[BITBLTBUF];
        let (dbp, dbw, dpsm) = (bits(b, 32, 14), bits(b, 48, 6), bits(b, 56, 6));
        let bpp = bpp(dpsm);
        if bpp == 24 {
            // Três bytes por pixel: junta com a sobra do dado anterior.
            let mut acc =
                u128::from(self.xfer.pending) | (u128::from(data) << self.xfer.pending_bits);
            let mut n = self.xfer.pending_bits + 64;
            while n >= 24 && self.xfer.active {
                self.put_xfer_pixel(dpsm, dbp, dbw, (acc & 0xFF_FFFF) as u32);
                acc >>= 24;
                n -= 24;
            }
            self.xfer.pending = acc as u64;
            self.xfer.pending_bits = n;
            return;
        }
        let per = 64 / bpp;
        let mask = if bpp == 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << bpp) - 1
        };
        for i in 0..per {
            if !self.xfer.active {
                break;
            }
            let v = ((data >> (i * bpp)) & mask) as u32;
            self.put_xfer_pixel(dpsm, dbp, dbw, v);
        }
    }

    fn put_xfer_pixel(&mut self, psm: u32, bp: u32, bw: u32, v: u32) {
        let p = self.regs[TRXPOS];
        let (dx, dy) = (bits(p, 32, 11), bits(p, 48, 11));
        let r = self.regs[TRXREG];
        let (w, h) = (bits(r, 0, 12), bits(r, 32, 12));
        if w == 0 || h == 0 {
            self.xfer.active = false;
            return;
        }
        let (x, y) = ((dx + self.xfer.x) & 2047, (dy + self.xfer.y) & 2047);
        match self.gpu.as_deref_mut() {
            Some(g) => g.write_pixel(psm, bp, bw, x, y, v),
            None => self.write_pixel(psm, bp, bw, x, y, v, 0),
        }
        self.xfer.x += 1;
        if self.xfer.x >= w {
            self.xfer.x = 0;
            self.xfer.y += 1;
            if self.xfer.y >= h {
                self.xfer.active = false;
            }
        }
    }

    // ---------- saída de vídeo ----------

    /// Lê o quadro que o circuito de leitura ativo está mostrando.
    ///
    /// Na GPU o quadro é montado lá e só ele volta; a memória local da CPU não é atualizada.
    /// Com GPU, devolve o quadro do vblank anterior para não esperar a placa (veja
    /// [`Self::display_frame_now`]).
    pub fn display_frame(&mut self) -> Option<Frame> {
        self.display_frame_inner(false)
    }

    /// Como [`Self::display_frame`], mas sempre o quadro de agora (espera a GPU).
    pub fn display_frame_now(&mut self) -> Option<Frame> {
        self.display_frame_inner(true)
    }

    fn display_frame_inner(&mut self, latest: bool) -> Option<Frame> {
        let pmode = self.pregs[0];
        let circuit = if pmode & 1 != 0 {
            0
        } else if pmode & 2 != 0 {
            1
        } else {
            return None;
        };
        let dispfb = self.pregs[7 + circuit * 2];
        let display = self.pregs[8 + circuit * 2];
        let fbp = bits(dispfb, 0, 9) * 32;
        let fbw = bits(dispfb, 9, 6);
        let psm = bits(dispfb, 15, 5);
        let (dbx, dby) = (bits(dispfb, 32, 11), bits(dispfb, 43, 11));
        let magh = bits(display, 23, 4) + 1;
        let magv = bits(display, 27, 2) + 1;
        let dw = bits(display, 32, 12) + 1;
        let dh = bits(display, 44, 11) + 1;
        let width = (dw / magh).clamp(1, 1024);
        let mut height = (dh / magv).clamp(1, 1024);
        let smode2 = self.pregs[2];
        if smode2 & 3 == 3 {
            height = (height / 2).max(1);
        }
        if let Some(g) = self.gpu.as_deref_mut() {
            let (width, height, rgba) =
                g.display([fbp, fbw.max(1), psm, dbx, dby], width, height, latest);
            return Some(Frame {
                width,
                height,
                rgba,
            });
        }
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let (px, py) = ((dbx + x) & 2047, (dby + y) & 2047);
                let c = match psm {
                    PSMCT16 | PSMCT16S => {
                        let v = self.read_pixel(psm, fbp, fbw.max(1), px, py);
                        expand16(v)
                    }
                    _ => self.read_pixel(PSMCT32, fbp, fbw.max(1), px, py),
                };
                let i = ((y * width + x) * 4) as usize;
                rgba[i] = c as u8;
                rgba[i + 1] = (c >> 8) as u8;
                rgba[i + 2] = (c >> 16) as u8;
                rgba[i + 3] = 255;
            }
        }
        Some(Frame {
            width,
            height,
            rgba,
        })
    }
}

/// Converte RGBA5551 para RGBA8888 (alfa 0x80 se o bit A estiver ligado).
#[inline]
pub(crate) fn expand16(v: u32) -> u32 {
    let r = (v & 0x1F) << 3;
    let g = ((v >> 5) & 0x1F) << 3;
    let b = ((v >> 10) & 0x1F) << 3;
    let a = if v & 0x8000 != 0 { 0x80 } else { 0 };
    r | (g << 8) | (b << 16) | (a << 24)
}

#[cfg(test)]
mod tests;

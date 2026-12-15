//! DMAC do EE, DMA do IOP e as duas filas da SIF que os ligam.
//!
//! As transferências acontecem de uma vez (sem contar ciclos). SIF0 leva dados do IOP para o EE
//! (canal 9 do IOP -> canal 5 do EE) e SIF1 do EE para o IOP (canal 6 do EE -> canal 10 do IOP).

use crate::bus::Bus;
use std::collections::VecDeque;

/// Bases dos 10 canais do EE (endereço físico).
const EE_BASES: [u32; 10] = [
    0x1000_8000,
    0x1000_9000,
    0x1000_A000,
    0x1000_B000,
    0x1000_B400,
    0x1000_C000,
    0x1000_C400,
    0x1000_C800,
    0x1000_D000,
    0x1000_D400,
];

pub(crate) const EE_VIF0: usize = 0;
pub(crate) const EE_VIF1: usize = 1;
pub(crate) const EE_GIF: usize = 2;
const EE_IPU_FROM: usize = 3;
const EE_IPU_TO: usize = 4;
pub(crate) const EE_SIF0: usize = 5;
pub(crate) const EE_SIF1: usize = 6;
const EE_SPR_FROM: usize = 8;
const EE_SPR_TO: usize = 9;
pub(crate) const IOP_CDVD: usize = 3;
const IOP_SPU2_CORE0: usize = 4;
const IOP_SPU2_CORE1: usize = 7;
const IOP_SIF0: usize = 9;
const IOP_SIF1: usize = 10;
const IOP_SIO2_IN: usize = 11;
pub(crate) const IOP_SIO2_OUT: usize = 12;

const CHCR_STR: u32 = 1 << 8;
const CHCR_TIE: u32 = 1 << 7;
const CHCR_TTE: u32 = 1 << 6;
const IOP_CHCR_START: u32 = 1 << 24;
/// Limite de tags por transferência, contra listas em laço.
const MAX_TAGS: usize = 1 << 16;

#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct EeChan {
    pub chcr: u32,
    pub madr: u32,
    pub qwc: u32,
    pub tadr: u32,
    pub asr: [u32; 2],
    pub sadr: u32,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Dmac {
    pub ctrl: u32,
    pub stat: u32,
    pub pcr: u32,
    pub sqwc: u32,
    pub rbsr: u32,
    pub rbor: u32,
    pub stadr: u32,
    pub enabler: u32,
    pub chans: [EeChan; 10],
    /// A última tag lida pelo SIF0 do EE terminava a lista.
    sif0_end: bool,
}

impl Default for Dmac {
    fn default() -> Self {
        Self {
            ctrl: 0,
            stat: 0,
            pcr: 0,
            sqwc: 0,
            rbsr: 0,
            rbor: 0,
            stadr: 0,
            enabler: 0x1201,
            chans: [EeChan::default(); 10],
            sif0_end: false,
        }
    }
}

impl Dmac {
    /// INT1 do EE: algum canal terminou com a máscara ligada.
    pub fn irq(&self) -> bool {
        let flags = self.stat & 0xE3FF;
        let masks = (self.stat >> 16) & 0x63FF;
        flags & masks != 0
    }

    fn chan_of(p: u32) -> Option<(usize, u32)> {
        let base = p & !0xFF;
        EE_BASES
            .iter()
            .position(|&b| b == base)
            .map(|i| (i, p & 0xFF))
    }

    pub fn read(&self, p: u32) -> Option<u32> {
        let v = match p {
            0x1000_E000 => self.ctrl,
            0x1000_E010 => self.stat,
            0x1000_E020 => self.pcr,
            0x1000_E030 => self.sqwc,
            0x1000_E040 => self.rbsr,
            0x1000_E050 => self.rbor,
            0x1000_E060 => self.stadr,
            0x1000_F520 => self.enabler,
            _ => {
                let (i, off) = Self::chan_of(p)?;
                let c = &self.chans[i];
                match off {
                    0x00 => c.chcr,
                    0x10 => c.madr,
                    0x20 => c.qwc,
                    0x30 => c.tadr,
                    0x40 => c.asr[0],
                    0x50 => c.asr[1],
                    0x80 => c.sadr,
                    _ => return None,
                }
            }
        };
        Some(v)
    }

    /// Escreve um registrador. Devolve `Some(Some(canal))` quando um canal foi disparado,
    /// `Some(None)` quando o endereço é da DMAC, `None` quando não é.
    pub fn write(&mut self, p: u32, v: u32) -> Option<Option<usize>> {
        match p {
            0x1000_E000 => self.ctrl = v,
            // bits baixos: escrever 1 limpa; bits altos (máscaras): escrever 1 inverte
            0x1000_E010 => self.stat = (self.stat & !(v & 0xFFFF)) ^ (v & 0xFFFF_0000),
            0x1000_E020 => self.pcr = v,
            0x1000_E030 => self.sqwc = v,
            0x1000_E040 => self.rbsr = v,
            0x1000_E050 => self.rbor = v,
            0x1000_E060 => self.stadr = v,
            0x1000_F590 => self.enabler = v,
            _ => {
                let (i, off) = Self::chan_of(p)?;
                let c = &mut self.chans[i];
                match off {
                    0x00 => {
                        let start = v & CHCR_STR != 0 && c.chcr & CHCR_STR == 0;
                        c.chcr = v;
                        if start {
                            return Some(Some(i));
                        }
                    }
                    0x10 => c.madr = v & !0xF,
                    0x20 => c.qwc = v & 0xFFFF,
                    0x30 => c.tadr = v & !0xF,
                    0x40 => c.asr[0] = v & !0xF,
                    0x50 => c.asr[1] = v & !0xF,
                    0x80 => c.sadr = v & 0x3FF0,
                    _ => return None,
                }
            }
        }
        Some(None)
    }
}

#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct IopChan {
    pub madr: u32,
    pub bcr: u32,
    pub chcr: u32,
    pub tadr: u32,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct IopDma {
    pub chans: [IopChan; 14],
    pub dpcr: u32,
    pub dicr: u32,
    pub dpcr2: u32,
    pub dicr2: u32,
    pub dmacen: u32,
    pub dmacinten: u32,
    /// Palavras que faltam do pacote atual do SIF1 e se ele é o último.
    sif1_left: u32,
    sif1_end: bool,
}

impl IopDma {
    fn chan_of(p: u32) -> Option<(usize, u32)> {
        match p {
            0x1F80_1080..0x1F80_10F0 => Some((((p - 0x1F80_1080) >> 4) as usize, p & 0xF)),
            0x1F80_1500..0x1F80_1570 => Some((7 + ((p - 0x1F80_1500) >> 4) as usize, p & 0xF)),
            _ => None,
        }
    }

    pub fn read(&self, p: u32) -> Option<u32> {
        let v = match p {
            0x1F80_10F0 => self.dpcr,
            0x1F80_10F4 => self.dicr,
            0x1F80_1570 => self.dpcr2,
            0x1F80_1574 => self.dicr2,
            0x1F80_1578 => self.dmacen,
            0x1F80_157C => self.dmacinten,
            _ => {
                let (i, off) = Self::chan_of(p)?;
                let c = &self.chans[i];
                match off {
                    0x0 => c.madr,
                    0x4 => c.bcr,
                    0x6 => c.bcr >> 16,
                    0x8 => c.chcr,
                    0xC => c.tadr,
                    _ => return None,
                }
            }
        };
        Some(v)
    }

    /// Recalcula o flag geral (bit 31 do DICR). Devolve `true` na borda de subida, quando o
    /// IOP deve receber a interrupção de DMA.
    pub fn update_master(&mut self) -> bool {
        let pending = |r: u32| (r >> 24) & (r >> 16) & 0x7F != 0;
        let on = self.dicr & (1 << 15) != 0
            || (self.dicr & (1 << 23) != 0 && (pending(self.dicr) || pending(self.dicr2)));
        let was = self.dicr & (1 << 31) != 0;
        if on {
            self.dicr |= 1 << 31;
        } else {
            self.dicr &= !(1 << 31);
        }
        on && !was
    }

    /// Como [`Dmac::write`], para o IOP. `width` em bytes.
    pub fn write(&mut self, p: u32, v: u32, width: usize) -> Option<Option<usize>> {
        match p {
            0x1F80_10F0 => self.dpcr = v,
            0x1F80_10F4 => self.dicr = (v & 0x00FF_FFFF) | (!v & self.dicr & 0x7F00_0000),
            0x1F80_1570 => self.dpcr2 = v,
            0x1F80_1574 => self.dicr2 = (v & 0x00FF_FFFF) | (!v & self.dicr2 & 0x7F00_0000),
            0x1F80_1578 => self.dmacen = v,
            0x1F80_157C => self.dmacinten = v,
            _ => {
                let (i, off) = Self::chan_of(p)?;
                let c = &mut self.chans[i];
                match off {
                    0x0 => c.madr = v & 0x00FF_FFFF,
                    0x4 if width == 2 => c.bcr = (c.bcr & 0xFFFF_0000) | (v & 0xFFFF),
                    0x4 => c.bcr = v,
                    0x6 => c.bcr = (c.bcr & 0xFFFF) | (v << 16),
                    0x8 => {
                        let start = v & IOP_CHCR_START != 0 && c.chcr & IOP_CHCR_START == 0;
                        c.chcr = v;
                        if start {
                            return Some(Some(i));
                        }
                    }
                    0xC => c.tadr = v & 0x00FF_FFFF,
                    _ => return None,
                }
            }
        }
        Some(None)
    }
}

/// Registradores e filas da SIF.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Sif {
    pub mscom: u32,
    pub smcom: u32,
    pub msflg: u32,
    pub smflg: u32,
    pub ctrl: u32,
    pub bd6: u32,
    /// IOP -> EE.
    pub fifo0: VecDeque<u32>,
    /// EE -> IOP.
    pub fifo1: VecDeque<u32>,
}

impl Sif {
    pub fn ee_read(&self, p: u32) -> Option<u32> {
        Some(match p {
            0x1000_F200 => self.mscom,
            0x1000_F210 => self.smcom,
            0x1000_F220 => self.msflg,
            0x1000_F230 => self.smflg,
            0x1000_F240 => self.ctrl,
            0x1000_F260 => self.bd6,
            _ => return None,
        })
    }

    pub fn ee_write(&mut self, p: u32, v: u32) -> bool {
        match p {
            0x1000_F200 => self.mscom = v,
            0x1000_F220 => self.msflg |= v,
            0x1000_F230 => self.smflg &= !v,
            0x1000_F240 => {
                if v & 0x100 == 0 {
                    self.ctrl &= !0x100;
                } else {
                    self.ctrl |= 0x100;
                }
            }
            0x1000_F210 | 0x1000_F260 => {}
            _ => return false,
        }
        true
    }

    pub fn iop_read(&self, p: u32) -> Option<u32> {
        Some(match p {
            0x1D00_0000 => self.mscom,
            0x1D00_0010 => self.smcom,
            0x1D00_0020 => self.msflg,
            0x1D00_0030 => self.smflg,
            0x1D00_0040 => self.ctrl | 0xF000_0102,
            0x1D00_0060 => self.bd6,
            _ => return None,
        })
    }

    pub fn iop_write(&mut self, p: u32, v: u32) -> bool {
        match p {
            0x1D00_0010 => self.smcom = v,
            0x1D00_0020 => self.msflg &= !v,
            0x1D00_0030 => self.smflg |= v,
            0x1D00_0040 => {
                let t = v & 0xF0;
                if v & 0xA0 != 0 {
                    self.ctrl = (self.ctrl & !0xF000) | 0x2000;
                }
                if self.ctrl & t != 0 {
                    self.ctrl &= !t;
                } else {
                    self.ctrl |= t;
                }
            }
            0x1D00_0060 => self.bd6 = v,
            0x1D00_0000 => {}
            _ => return false,
        }
        true
    }
}

/// Endereço de MADR/TADR como o EE o lê: o bit 31 seleciona a scratchpad.
fn dma_addr(a: u32) -> u32 {
    if a & 0x8000_0000 != 0 {
        0x7000_0000 | (a & 0x3FF0)
    } else {
        a
    }
}

/// Uma tag de DMA do EE.
#[derive(Clone, Copy)]
struct Tag {
    qwc: u32,
    id: u32,
    irq: bool,
    addr: u32,
}

impl Tag {
    fn parse(lo: u64) -> Self {
        let spr = lo >> 63 != 0;
        let addr = ((lo >> 32) as u32) & 0x7FFF_FFF0;
        Self {
            qwc: (lo & 0xFFFF) as u32,
            id: ((lo >> 28) & 7) as u32,
            irq: lo >> 31 & 1 != 0,
            addr: if spr {
                0x7000_0000 | (addr & 0x3FF0)
            } else {
                addr
            },
        }
    }
}

impl Bus {
    /// Um canal do EE foi disparado.
    pub(crate) fn ee_dma_start(&mut self, ch: usize) {
        let c = self.hw.dmac.chans[ch];
        let frames = self.hw.frames;
        self.hw.event(|| {
            format!(
                "f{frames} EE ch{ch} início chcr={:x} madr={:x} qwc={:x} tadr={:x}",
                c.chcr, c.madr, c.qwc, c.tadr
            )
        });
        match ch {
            EE_SIF0 => {
                self.hw.dmac.sif0_end = false;
                self.sif0_ee_pump();
            }
            EE_SIF1 => self.sif1_ee_transfer(),
            EE_IPU_FROM => self.ipu_pump(),
            EE_IPU_TO if (c.chcr >> 2) & 3 == 1 => {
                // lista de tags: entregue de uma vez, sem controle de fluxo
                let words = self.source_words(EE_IPU_TO, false);
                self.hw.ipu.feed(&words);
                self.ee_dma_finish(EE_IPU_TO);
                self.ipu_pump();
            }
            EE_IPU_TO => self.ipu_pump(),
            EE_SPR_FROM | EE_SPR_TO => self.spr_transfer(ch),
            EE_VIF0 | EE_VIF1 => {
                let words = self.source_words(ch, true);
                self.vif_feed(ch, &words);
                self.ee_dma_finish(ch);
            }
            EE_GIF => {
                let words = self.source_words(EE_GIF, false);
                for q in words.as_chunks::<4>().0 {
                    let v = q
                        .iter()
                        .rev()
                        .fold(0u128, |acc, &w| (acc << 32) | u128::from(w));
                    self.hw.gs.gif_write(2, v);
                }
                self.gs_irq();
                self.ee_dma_finish(ch);
            }

            _ => self.ee_dma_finish(ch),
        }
    }

    /// Roda o comando pendente da IPU e leva a saída que houver ao DMA3, se estiver ligado.
    pub(crate) fn ipu_pump(&mut self) {
        loop {
            self.hw.ipu.run();
            // DMA4 (modo normal): só entrega o que cabe na FIFO da IPU
            let c = self.hw.dmac.chans[EE_IPU_TO];
            if c.chcr & CHCR_STR == 0 || (c.chcr >> 2) & 3 != 0 || c.qwc == 0 {
                break;
            }
            let n = (self.hw.ipu.space_qwords() as u32).min(c.qwc);
            if n == 0 {
                break;
            }
            let mut words = Vec::with_capacity(n as usize * 4);
            for i in 0..n {
                let q = self.read128(dma_addr(c.madr.wrapping_add(i * 16)));
                words.extend((0..4).map(|w| (q >> (32 * w)) as u32));
            }
            self.hw.ipu.feed(&words);
            let c = &mut self.hw.dmac.chans[EE_IPU_TO];
            c.madr = c.madr.wrapping_add(n * 16);
            c.qwc -= n;
            if c.qwc == 0 {
                self.ee_dma_finish(EE_IPU_TO);
                // O último qword entregue ainda tem de ser consumido.
                self.hw.ipu.run();
                break;
            }
        }
        let c = self.hw.dmac.chans[EE_IPU_FROM];
        if c.chcr & CHCR_STR == 0 {
            return;
        }
        let (mut madr, mut qwc) = (c.madr, c.qwc);
        while qwc > 0 {
            let Some(q) = self.hw.ipu.pop_qword() else {
                break;
            };
            self.write128(dma_addr(madr), q);
            madr = madr.wrapping_add(16);
            qwc -= 1;
        }
        let c = &mut self.hw.dmac.chans[EE_IPU_FROM];
        c.madr = madr;
        c.qwc = qwc;
        if qwc == 0 {
            self.ee_dma_finish(EE_IPU_FROM);
        }
    }

    fn ee_dma_finish(&mut self, ch: usize) {
        let frames = self.hw.frames;
        self.hw.event(|| format!("f{frames} EE ch{ch} fim"));
        let d = &mut self.hw.dmac;
        d.chans[ch].chcr &= !CHCR_STR;
        d.chans[ch].qwc = 0;
        d.stat |= 1 << ch;
    }

    /// DMA do scratchpad: modo normal, chain (origem no toSPR, destino no fromSPR) e
    /// interleave (no lado da RAM, TQWC qwords copiados e SQWC pulados de cada vez).
    fn spr_transfer(&mut self, ch: usize) {
        let c = self.hw.dmac.chans[ch];
        let mode = (c.chcr >> 2) & 3;
        let spr_at = |sadr: u32| 0x7000_0000 | (sadr & 0x3FF0);
        let mut sadr = c.sadr;
        if mode == 1 && ch == EE_SPR_TO {
            let words = self.source_words(ch, true);
            for q in words.as_chunks::<4>().0 {
                let v = q
                    .iter()
                    .rev()
                    .fold(0u128, |acc, &w| (acc << 32) | u128::from(w));
                self.write128(spr_at(sadr), v);
                sadr = sadr.wrapping_add(16);
            }
        } else if mode == 1 {
            // destino em chain: as tags vêm do próprio scratchpad
            for _ in 0..MAX_TAGS {
                let raw = self.read128(spr_at(sadr));
                sadr = sadr.wrapping_add(16);
                let tag = Tag::parse(raw as u64);
                {
                    let c = &mut self.hw.dmac.chans[ch];
                    c.chcr = (c.chcr & 0xFFFF) | ((raw as u32) & 0xFFFF_0000);
                }
                for i in 0..tag.qwc {
                    let v = self.read128(spr_at(sadr));
                    self.write128(dma_addr(tag.addr.wrapping_add(i * 16)), v);
                    sadr = sadr.wrapping_add(16);
                }
                self.hw.dmac.chans[ch].madr = tag.addr.wrapping_add(tag.qwc * 16);
                if tag.id == 7 || (tag.irq && c.chcr & CHCR_TIE != 0) {
                    break;
                }
            }
        } else {
            let sqwc = self.hw.dmac.sqwc;
            let (skip, run) = if mode == 2 {
                (sqwc & 0xFF, (sqwc >> 16) & 0xFF)
            } else {
                (0, 0)
            };
            let mut madr = c.madr;
            for i in 0..c.qwc {
                let mem = dma_addr(madr);
                if ch == EE_SPR_FROM {
                    let v = self.read128(spr_at(sadr));
                    self.write128(mem, v);
                } else {
                    let v = self.read128(mem);
                    self.write128(spr_at(sadr), v);
                }
                sadr = sadr.wrapping_add(16);
                madr = madr.wrapping_add(16);
                if run != 0 && (i + 1) % run == 0 {
                    madr = madr.wrapping_add(skip * 16);
                }
            }
            self.hw.dmac.chans[ch].madr = madr;
        }
        self.hw.dmac.chans[ch].sadr = sadr & 0x3FF0;
        self.ee_dma_finish(ch);
    }

    /// Lê todos os dados de um canal de origem (modo normal ou chain). Com `tte`, a metade de
    /// cima de cada tag também é entregue (o VIF a lê como códigos).
    fn source_words(&mut self, ch: usize, tte: bool) -> Vec<u32> {
        let mut out = Vec::new();
        let chcr = self.hw.dmac.chans[ch].chcr;
        let chain = (chcr >> 2) & 3 == 1;
        let mut end = !chain;
        for _ in 0..MAX_TAGS {
            let c = self.hw.dmac.chans[ch];
            for i in 0..c.qwc {
                let q = self.read128(dma_addr(c.madr.wrapping_add(i * 16)));
                out.extend((0..4).map(|w| (q >> (32 * w)) as u32));
            }
            {
                let c = &mut self.hw.dmac.chans[ch];
                c.madr = c.madr.wrapping_add(c.qwc * 16);
                c.qwc = 0;
            }
            if end {
                break;
            }
            let raw = self.read128(dma_addr(c.tadr));
            let tag = Tag::parse(raw as u64);
            if tte && chcr & CHCR_TTE != 0 {
                if ch == EE_SPR_TO {
                    // o scratchpad recebe a tag inteira
                    out.push(raw as u32);
                    out.push((raw >> 32) as u32);
                }
                out.push((raw >> 64) as u32);
                out.push((raw >> 96) as u32);
            }
            let c = &mut self.hw.dmac.chans[ch];
            c.chcr = (c.chcr & 0xFFFF) | ((raw as u32) & 0xFFFF_0000);
            c.qwc = tag.qwc;
            let after = c.tadr.wrapping_add(16);
            let asp = ((c.chcr >> 4) & 3) as usize;
            match tag.id {
                0 => {
                    c.madr = tag.addr;
                    c.tadr = after;
                    end = true;
                }
                1 => {
                    c.madr = after;
                    c.tadr = after.wrapping_add(tag.qwc * 16);
                }
                2 => {
                    c.madr = after;
                    c.tadr = tag.addr;
                }
                3 | 4 => {
                    c.madr = tag.addr;
                    c.tadr = after;
                }
                5 => {
                    c.madr = after;
                    if asp < 2 {
                        c.asr[asp] = after.wrapping_add(tag.qwc * 16);
                        c.chcr = (c.chcr & !0x30) | (((asp as u32) + 1) << 4);
                    }
                    c.tadr = tag.addr;
                }
                6 => {
                    c.madr = after;
                    if asp > 0 {
                        c.tadr = c.asr[asp - 1];
                        c.chcr = (c.chcr & !0x30) | (((asp as u32) - 1) << 4);
                    } else {
                        c.tadr = after;
                        end = true;
                    }
                }
                _ => {
                    c.madr = after;
                    end = true;
                }
            }
            if tag.irq && chcr & CHCR_TIE != 0 {
                end = true;
            }
        }
        out
    }

    fn push_qwords_sif1(&mut self, madr: u32, qwc: u32) {
        for i in 0..qwc {
            let q = self.read128(dma_addr(madr.wrapping_add(i * 16)));
            for w in 0..4 {
                self.hw.sif.fifo1.push_back((q >> (32 * w)) as u32);
            }
        }
    }

    /// SIF1 no EE: percorre a lista de tags (modo chain de origem) e enche a fila.
    fn sif1_ee_transfer(&mut self) {
        let chcr = self.hw.dmac.chans[EE_SIF1].chcr;
        let chain = (chcr >> 2) & 3 == 1;
        let mut end = !chain;
        for _ in 0..MAX_TAGS {
            let c = self.hw.dmac.chans[EE_SIF1];
            if c.qwc > 0 {
                self.push_qwords_sif1(c.madr, c.qwc);
                let c = &mut self.hw.dmac.chans[EE_SIF1];
                c.madr = c.madr.wrapping_add(c.qwc * 16);
                c.qwc = 0;
            }
            if end {
                break;
            }
            let raw = self.read128(dma_addr(c.tadr));
            let tag = Tag::parse(raw as u64);
            if chcr & CHCR_TTE != 0 {
                self.hw.sif.fifo1.push_back((raw >> 64) as u32);
                self.hw.sif.fifo1.push_back((raw >> 96) as u32);
            }
            let c = &mut self.hw.dmac.chans[EE_SIF1];
            c.chcr = (c.chcr & 0xFFFF) | ((raw as u32) & 0xFFFF_0000);
            c.qwc = tag.qwc;
            let after = c.tadr.wrapping_add(16);
            let asp = ((c.chcr >> 4) & 3) as usize;
            match tag.id {
                0 => {
                    c.madr = tag.addr;
                    c.tadr = after;
                    end = true;
                }
                1 => {
                    c.madr = after;
                    c.tadr = after.wrapping_add(tag.qwc * 16);
                }
                2 => {
                    c.madr = after;
                    c.tadr = tag.addr;
                }
                3 | 4 => {
                    c.madr = tag.addr;
                    c.tadr = after;
                }
                5 => {
                    c.madr = after;
                    if asp < 2 {
                        c.asr[asp] = after.wrapping_add(tag.qwc * 16);
                        c.chcr = (c.chcr & !0x30) | (((asp as u32) + 1) << 4);
                    }
                    c.tadr = tag.addr;
                }
                6 => {
                    c.madr = after;
                    if asp > 0 {
                        c.tadr = c.asr[asp - 1];
                        c.chcr = (c.chcr & !0x30) | (((asp as u32) - 1) << 4);
                    } else {
                        end = true;
                    }
                }
                _ => {
                    c.madr = after;
                    end = true;
                }
            }
            if tag.irq && chcr & CHCR_TIE != 0 {
                end = true;
            }
        }
        self.ee_dma_finish(EE_SIF1);
        self.sif1_iop_pump();
    }

    /// SIF0 no EE: consome a fila (modo chain de destino) enquanto houver dados.
    pub(crate) fn sif0_ee_pump(&mut self) {
        loop {
            let c = self.hw.dmac.chans[EE_SIF0];
            if c.chcr & CHCR_STR == 0 {
                return;
            }
            if c.qwc > 0 {
                if self.hw.sif.fifo0.len() < 4 {
                    return;
                }
                let mut q = 0u128;
                for w in 0..4 {
                    q |= u128::from(self.hw.sif.fifo0.pop_front().unwrap_or(0)) << (32 * w);
                }
                self.write128(dma_addr(c.madr), q);
                let c = &mut self.hw.dmac.chans[EE_SIF0];
                c.madr = c.madr.wrapping_add(16);
                c.qwc -= 1;
                continue;
            }
            let chain = (c.chcr >> 2) & 3 == 1;
            if self.hw.dmac.sif0_end || !chain {
                self.hw.dmac.sif0_end = false;
                self.ee_dma_finish(EE_SIF0);
                return;
            }
            if self.hw.sif.fifo0.len() < 4 {
                return;
            }
            let f = &mut self.hw.sif.fifo0;
            let w: [u32; 4] = std::array::from_fn(|_| f.pop_front().unwrap_or(0));
            let lo = u64::from(w[0]) | (u64::from(w[1]) << 32);
            let tag = Tag::parse(lo);
            let c = &mut self.hw.dmac.chans[EE_SIF0];
            c.chcr = (c.chcr & 0xFFFF) | (w[0] & 0xFFFF_0000);
            c.qwc = tag.qwc;
            c.madr = tag.addr;
            if tag.id == 7 || (tag.irq && c.chcr & CHCR_TIE != 0) {
                self.hw.dmac.sif0_end = true;
            }
        }
    }

    /// Um canal do IOP foi disparado.
    pub(crate) fn iop_dma_start(&mut self, ch: usize) {
        let c = self.hw.iop_dma.chans[ch];
        let frames = self.hw.frames;
        self.hw.event(|| {
            format!(
                "f{frames} IOP ch{ch} início chcr={:x} madr={:x} bcr={:x} tadr={:x}",
                c.chcr, c.madr, c.bcr, c.tadr
            )
        });
        match ch {
            IOP_SIF0 => self.sif0_iop_transfer(),
            IOP_SIF1 => {
                self.hw.iop_dma.sif1_left = 0;
                self.hw.iop_dma.sif1_end = false;
                self.sif1_iop_pump();
            }
            IOP_CDVD => self.cdvd_dma(),
            IOP_SPU2_CORE0 | IOP_SPU2_CORE1 => self.spu2_dma_start(ch),
            IOP_SIO2_IN | IOP_SIO2_OUT => {
                let c = self.hw.iop_dma.chans[ch];
                // Um bloco por comando de `SEND3`: o `sio2man` põe cada pacote no começo de um
                // bloco de `bcr & 0xFFFF` palavras e lê cada resposta do mesmo jeito.
                let (size, blocks) = (c.bcr & 0xFFFF, (c.bcr >> 16).max(1));
                if ch == IOP_SIO2_OUT && !self.hw.sio2.has_output() {
                    // O `sio2man` liga o DMA 12 antes de disparar a transferência: fica
                    // esperando as respostas.
                    self.hw.sio2.out_dma_waiting = true;
                    return;
                }
                for b in 0..blocks {
                    let base = c.madr + 4 * size * b;
                    if ch == IOP_SIO2_IN {
                        let block = (0..size)
                            .flat_map(|i| self.iop_ram32(base + 4 * i).to_le_bytes())
                            .collect();
                        self.hw.sio2.push_block(block);
                    } else {
                        let mut reply = self.hw.sio2.pop_reply();
                        reply.resize(4 * size as usize, 0xFF);
                        for (i, w) in reply.as_chunks::<4>().0.iter().enumerate() {
                            self.set_iop_ram32(base + 4 * i as u32, u32::from_le_bytes(*w));
                        }
                    }
                }
                self.iop_dma_finish(ch);
            }
            _ => self.iop_dma_finish(ch),
        }
    }

    pub(crate) fn iop_dma_finish(&mut self, ch: usize) {
        let frames = self.hw.frames;
        let (dicr, dicr2) = (self.hw.iop_dma.dicr, self.hw.iop_dma.dicr2);
        self.hw
            .event(|| format!("f{frames} IOP ch{ch} fim dicr={dicr:x} dicr2={dicr2:x}"));
        let d = &mut self.hw.iop_dma;
        d.chans[ch].chcr &= !IOP_CHCR_START;
        let (reg, bit) = if ch < 7 {
            (&mut d.dicr, ch)
        } else {
            (&mut d.dicr2, ch - 7)
        };
        if *reg & (1 << (16 + bit)) != 0 {
            *reg |= 1 << (24 + bit);
        }
        if d.update_master() {
            self.hw.i_stat |= 1 << 3;
        }
    }

    /// SIF0 no IOP: a lista de tags inteira vai para a fila.
    fn sif0_iop_transfer(&mut self) {
        for _ in 0..MAX_TAGS {
            let tadr = self.hw.iop_dma.chans[IOP_SIF0].tadr;
            let data = self.iop_ram32(tadr);
            let words = self.iop_ram32(tadr + 4);
            // A tag do EE vem logo depois (4 palavras; as 2 de cima são lixo de alinhamento).
            for i in 0..4 {
                let w = self.iop_ram32(tadr + 8 + 4 * i);
                self.hw.sif.fifo0.push_back(w);
            }
            let madr = data & 0x00FF_FFFF;
            for i in 0..((words + 3) & !3) {
                let w = self.iop_ram32(madr + 4 * i);
                self.hw.sif.fifo0.push_back(w);
            }
            let c = &mut self.hw.iop_dma.chans[IOP_SIF0];
            c.tadr = tadr + 16;
            c.madr = madr + 4 * words;
            if data & 0xC000_0000 != 0 {
                break;
            }
        }
        self.iop_dma_finish(IOP_SIF0);
        self.sif0_ee_pump();
    }

    /// SIF1 no IOP: tira pacotes da fila e copia para a RAM do IOP.
    pub(crate) fn sif1_iop_pump(&mut self) {
        loop {
            if self.hw.iop_dma.chans[IOP_SIF1].chcr & IOP_CHCR_START == 0 {
                return;
            }
            let d = &mut self.hw.iop_dma;
            if d.sif1_left > 0 {
                let Some(w) = self.hw.sif.fifo1.pop_front() else {
                    return;
                };
                let madr = d.chans[IOP_SIF1].madr;
                d.chans[IOP_SIF1].madr = madr + 4;
                d.sif1_left -= 1;
                self.set_iop_ram32(madr, w);
                continue;
            }
            if d.sif1_end {
                d.sif1_end = false;
                self.iop_dma_finish(IOP_SIF1);
                return;
            }
            let f = &mut self.hw.sif.fifo1;
            if f.len() < 4 {
                return;
            }
            let w: [u32; 4] = std::array::from_fn(|_| f.pop_front().unwrap_or(0));
            d.chans[IOP_SIF1].madr = w[0] & 0x00FF_FFFF;
            d.sif1_left = (w[1] + 3) & !3;
            d.sif1_end = w[0] & 0xC000_0000 != 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dstat_clears_flags_and_toggles_masks() {
        let mut d = Dmac {
            stat: 0x0000_0020,
            ..Dmac::default()
        };
        d.write(0x1000_E010, 0x0020_0020);
        assert_eq!(d.stat, 0x0020_0000);
        d.write(0x1000_E010, 0x0020_0000);
        assert_eq!(d.stat, 0);
    }

    #[test]
    fn sif1_moves_packet_from_ee_to_iop() {
        let mut bus = Bus::new();
        // tag "end" do EE com 2 qwords; a primeira qword de dados leva a tag do IOP
        let tag: u128 = (7 << 28) | 2;
        bus.write128(0x1000, tag);
        // tag do IOP: destino 0x2000, 4 palavras, fim
        bus.write128(0x1010, 0x8000_2000 | (4u128 << 32));
        bus.write128(0x1020, 0x4444_3333_2222_1111_u128);
        // IOP espera no canal 10 em modo chain
        bus.iop_write32(0x1F80_1538, 0x0100_0201);
        // EE dispara o canal 6 em chain
        bus.write32(0x1000_C430, 0x1000);
        bus.write32(0x1000_C400, 0x0000_0104);
        assert_eq!(bus.iop_ram32(0x2000), 0x2222_1111);
        assert_eq!(bus.iop_ram32(0x2004), 0x4444_3333);
        assert_eq!(bus.hw.dmac.stat & (1 << 6), 1 << 6);
        assert_eq!(bus.hw.iop_dma.chans[10].chcr & IOP_CHCR_START, 0);
    }

    #[test]
    fn sif0_moves_packet_from_iop_to_ee() {
        let mut bus = Bus::new();
        // tag do IOP em 0x100: dados em 0x200, 4 palavras, fim; tag do EE "end" 1 qword p/ 0x3000
        bus.set_iop_ram32(0x100, 0x8000_0200);
        bus.set_iop_ram32(0x104, 4);
        bus.set_iop_ram32(0x108, (7 << 28) | 1);
        bus.set_iop_ram32(0x10C, 0x3000);
        for i in 0..4 {
            bus.set_iop_ram32(0x200 + 4 * i, 0xA0 + i);
        }
        bus.write32(0x1000_C000, 0x0000_0104 & !0x100); // modo chain, parado
        bus.write32(0x1000_C000, 0x0000_0104);
        bus.iop_write32(0x1F80_152C, 0x100);
        bus.iop_write32(0x1F80_1528, 0x0100_0401);
        assert_eq!(bus.read32(0x3000), 0xA0);
        assert_eq!(bus.read32(0x300C), 0xA3);
        assert_eq!(bus.hw.dmac.stat & (1 << 5), 1 << 5);
    }

    #[test]
    fn to_spr_chain_copies_every_tag_into_the_scratchpad() {
        let mut bus = Bus::new();
        // "ref" de 1 qword em 0x2000, depois "end" com 1 qword logo após a tag
        bus.write128(0x1000, (3 << 28) | 1 | (0x2000u128 << 32));
        bus.write128(0x1010, (7 << 28) | 1);
        bus.write128(0x1020, 0xBBBB);
        bus.write128(0x2000, 0xAAAA);
        bus.write32(0x1000_D480, 0x100); // SADR
        bus.write32(0x1000_D430, 0x1000); // TADR
        bus.write32(0x1000_D400, 0x0000_0105); // chain, início
        assert_eq!(bus.read128(0x7000_0100), 0xAAAA);
        assert_eq!(bus.read128(0x7000_0110), 0xBBBB);
        assert_eq!(bus.hw.dmac.stat & (1 << 9), 1 << 9);
    }

    #[test]
    fn from_spr_interleave_skips_sqwc_qwords_in_ram() {
        let mut bus = Bus::new();
        for i in 0..4u32 {
            bus.write128(0x7000_0000 + 16 * i, u128::from(i + 1));
        }
        bus.write32(0x1000_E030, (2 << 16) | 3); // TQWC 2, SQWC 3
        bus.write32(0x1000_D010, 0x4000); // MADR
        bus.write32(0x1000_D020, 4); // QWC
        bus.write32(0x1000_D080, 0);
        bus.write32(0x1000_D000, 0x0000_0108); // interleave, início
        assert_eq!(bus.read128(0x4000), 1);
        assert_eq!(bus.read128(0x4010), 2);
        assert_eq!(bus.read128(0x4020), 0);
        assert_eq!(bus.read128(0x4050), 3);
        assert_eq!(bus.read128(0x4060), 4);
    }
}

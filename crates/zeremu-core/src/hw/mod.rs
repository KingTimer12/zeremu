//! Registradores de hardware do EE e do IOP e o relógio que os faz andar.

pub mod cdvd;
mod dma;
mod ipu;
pub mod memcard;
pub mod pad;
mod sio2;
mod spu2;
mod timers;
pub(crate) mod vif;

use crate::bus::Bus;
use std::collections::HashMap;
use timers::{EeTimer, IOP_TIMER_IRQ, IopTimer};

/// Ciclos do EE por quadro de vídeo (NTSC, ~59,94 Hz).
const FRAME_NTSC: u64 = 4_920_115;
/// Ciclos do EE por quadro de vídeo (PAL, 50 Hz).
const FRAME_PAL: u64 = 5_898_240;
/// O IOP roda a 1/8 do clock do EE.
pub const IOP_DIVIDER: u64 = 8;

// Bits do INTC do EE.
const INTC_GS: u32 = 0;
const INTC_VBLANK_ON: u32 = 2;
const INTC_VBLANK_OFF: u32 = 3;
const INTC_TIMER0: u32 = 9;
// Bits do I_STAT do IOP.
const IOP_VBLANK_ON: u32 = 0;
const IOP_CDVD: u32 = 2;
const IOP_VBLANK_OFF: u32 = 11;
const IOP_SIO2: u32 = 17;

/// Saída de texto de um processador.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Tty {
    buf: Vec<u8>,
}

impl Tty {
    pub(crate) fn push(&mut self, b: u8) {
        // Evita crescer sem limite se ninguém ler.
        if self.buf.len() < 1 << 20 {
            self.buf.push(b);
        }
    }

    pub fn take(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.buf)).into_owned()
    }
}

/// Todo o hardware fora das CPUs e das memórias.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Hw {
    // EE
    pub intc_stat: u32,
    pub intc_mask: u32,
    pub dmac: dma::Dmac,
    ee_timers: [EeTimer; 4],
    mch_ricm: u32,
    mch_drd: u32,
    rdram_sdevid: u32,
    pub gs: crate::gs::Gs,
    pub(crate) vif0: vif::Vif,
    pub(crate) vif1: vif::Vif,
    /// MSCAL/MSCNT do VIF0 esperando a máquina rodar o VU0 (`Some(None)` = continua do PC).
    pub(crate) vu0_start: Option<Option<u32>>,
    pub vu1: crate::vu::Vu,
    /// Palavras escritas na FIFO do GIF (0x10006000) esperando completar um quadword.
    gif_fifo: [u32; 4],
    pub sif: dma::Sif,
    pub(crate) ipu: ipu::Ipu,
    pub ee_tty: Tty,
    // IOP
    pub i_stat: u32,
    pub i_mask: u32,
    pub i_ctrl: u32,
    pub iop_dma: dma::IopDma,
    pub(crate) iop_timers: [IopTimer; 6],
    pub cdvd: cdvd::Cdvd,
    pub sio2: sio2::Sio2,
    pub(crate) spu2: spu2::Spu2,
    pub iop_tty: Tty,
    // Registradores sem comportamento próprio: guardam o que foi escrito.
    ee_regs: HashMap<u32, u32>,
    iop_regs: HashMap<u32, u32>,
    // Relógio
    pub pal: bool,
    frame_pos: u64,
    in_vblank: bool,
    iop_frac: u64,
    /// Quadros completos desde o boot.
    pub frames: u64,
    /// Endereço físico de E/S vigiado: uma escrita nele liga `watch_hit` (depuração).
    pub watch: Option<u32>,
    pub watch_hit: bool,
    pub watch_val: u32,
    /// Ler o quadro exibido a cada vblank (desligado sem tela, para poupar tempo).
    pub video: bool,
    /// Último quadro lido do GS no vblank.
    pub frame: Option<crate::gs::Frame>,
    /// Eventos recentes de DMA/SIF (depuração).
    pub events: std::collections::VecDeque<String>,
}

impl Hw {
    pub(crate) fn event(&mut self, f: impl FnOnce() -> String) {
        if self.events.len() >= 256 {
            self.events.pop_front();
        }
        self.events.push_back(f());
    }
}

impl Hw {
    /// INT0 do EE (INTC).
    pub fn ee_int0(&self) -> bool {
        self.intc_stat & self.intc_mask != 0
    }

    /// INT1 do EE (DMAC).
    pub fn ee_int1(&self) -> bool {
        self.dmac.irq()
    }

    /// Linha de interrupção do IOP.
    pub fn iop_irq(&self) -> bool {
        self.i_ctrl & 1 != 0 && self.i_stat & self.i_mask != 0
    }

    fn mch_read_drd(&mut self) -> u32 {
        if (self.mch_ricm >> 6) & 0xF != 0 {
            return 0;
        }
        match (self.mch_ricm >> 16) & 0xFFF {
            0x21 => {
                // Dois chips de RDRAM = 32 MiB
                if self.rdram_sdevid < 2 {
                    self.rdram_sdevid += 1;
                    0x1F
                } else {
                    0
                }
            }
            0x23 => 0x0D0D,
            0x24 => 0x0090,
            0x40 => self.mch_ricm & 0x1F,
            _ => 0,
        }
    }
}

fn merge(old: u32, v: u32, p: u32, width: usize) -> u32 {
    if width >= 4 {
        return v;
    }
    let sh = (p & 3) * 8;
    let mask = (if width == 1 { 0xFF } else { 0xFFFF }) << sh;
    (old & !mask) | ((v << sh) & mask)
}

impl Bus {
    pub(crate) fn ee_io_read(&mut self, p: u32, width: usize) -> u32 {
        let a = p & !3;
        let sh = (p & 3) * 8;
        let hw = &mut self.hw;
        let v = match a {
            0x1000_0000..0x1000_2000 => hw.ee_timers[((a >> 11) & 3) as usize].read(a & 0x30),
            0x1000_7000..0x1000_7010 => hw.ipu.read_fifo_word((a >> 2) & 3),
            0x1000_2000 => hw.ipu.read_cmd(),
            0x1000_2004 | 0x1000_2034 => u32::from(hw.ipu.busy()) << 31,
            0x1000_2010 => hw.ipu.read_ctrl(),
            0x1000_2020 => hw.ipu.read_bp(),
            0x1000_2030 => hw.ipu.top(),
            0x1000_F000 => hw.intc_stat,
            0x1000_F010 => hw.intc_mask,
            0x1000_F430 => hw.mch_ricm,
            0x1000_F440 => hw.mch_read_drd(),
            0x1200_0000..0x1200_2000 => hw.gs.priv_read(a),
            // ROM1/ROM2 (DVD player, fontes chinesas): ausentes neste modelo
            0x1E00_0000..0x1E40_0000 => 0,
            _ => {
                if let Some(v) = hw.dmac.read(a).or_else(|| hw.sif.ee_read(a)) {
                    v
                } else {
                    let v = hw.ee_regs.get(&a).copied().unwrap_or(0);
                    self.note_unknown(a, false);
                    v
                }
            }
        };
        if width < 4 { v >> sh } else { v }
    }

    pub(crate) fn ee_io_write(&mut self, p: u32, v: u32, width: usize) {
        let a = p & !3;
        if p == 0x1000_F180 {
            self.hw.ee_tty.push(v as u8);
            return;
        }
        let v = merge(0, v, p, width);
        let hw = &mut self.hw;
        if hw.watch == Some(a) && v != 0 {
            hw.watch_hit = true;
            hw.watch_val = v;
        }
        match a {
            0x1000_0000..0x1000_2000 => {
                hw.ee_timers[((a >> 11) & 3) as usize].write(a & 0x30, v);
            }
            0x1000_7010..0x1000_7020 => {
                if let Some(q) = hw.ipu.write_fifo_word((a >> 2) & 3, v) {
                    hw.ipu.feed(&q);
                    self.ipu_pump();
                }
            }
            0x1000_2000 => {
                hw.ipu.command(v);
                self.ipu_pump();
            }
            0x1000_2010 => {
                hw.ipu.write_ctrl(v);
                self.ipu_pump();
            }
            0x1000_F000 => hw.intc_stat &= !v,
            0x1000_F010 => hw.intc_mask ^= v,
            0x1000_F430 => {
                if (v >> 16) & 0xFFF == 0x21 && (v >> 6) & 0xF == 1 && (hw.mch_drd >> 7) & 1 == 0 {
                    hw.rdram_sdevid = 0;
                }
                hw.mch_ricm = v & !0x8000_0000;
            }
            0x1000_F440 => hw.mch_drd = v,
            // MCH: o bit de ocupado termina na hora
            0x1000_F410 => {
                hw.ee_regs.insert(a, v & !0x8000_0000);
            }
            0x1200_0000..0x1200_2000 => {
                hw.gs.priv_write(a, v);
                self.gs_irq();
            }
            0x1000_4000..0x1000_4010 => {
                hw.vif0.fifo[((a >> 2) & 3) as usize] = v;
                if a & 0xF == 0xC {
                    let f = hw.vif0.fifo;
                    self.vif_feed(0, &f);
                }
            }
            0x1000_5000..0x1000_5010 => {
                hw.vif1.fifo[((a >> 2) & 3) as usize] = v;
                if a & 0xF == 0xC {
                    let f = hw.vif1.fifo;
                    self.vif1_feed(&f);
                }
            }
            0x1000_6000..0x1000_6010 => {
                hw.gif_fifo[((a >> 2) & 3) as usize] = v;
                if a & 0xF == 0xC {
                    let f = hw.gif_fifo;
                    let q = f
                        .iter()
                        .rev()
                        .fold(0u128, |acc, &w| (acc << 32) | u128::from(w));
                    hw.gs.gif_write(2, q);
                    self.gs_irq();
                }
            }
            _ => {
                if let Some(started) = hw.dmac.write(a, v) {
                    if let Some(ch) = started {
                        self.ee_dma_start(ch);
                    }
                } else if !hw.sif.ee_write(a, v) {
                    let old = hw.ee_regs.get(&a).copied().unwrap_or(0);
                    hw.ee_regs
                        .insert(a, merge(old, v >> ((p & 3) * 8), p, width));
                    self.note_unknown(a, true);
                }
            }
        }
    }

    pub(crate) fn iop_io_read(&mut self, p: u32, width: usize) -> u32 {
        let hw = &mut self.hw;
        match p {
            0x1F80_1070 => return hw.i_stat,
            0x1F80_1074 => return hw.i_mask,
            0x1F80_1078 => return std::mem::take(&mut hw.i_ctrl),
            0x1F40_2000..0x1F40_2040 => {
                if let Some(b) = hw.cdvd.read(p) {
                    return u32::from(b);
                }
            }
            _ => {}
        }
        if let Some((n, off)) = IopTimer::index(p) {
            return hw.iop_timers[n].read(off);
        }
        if let Some(v) = hw.sio2.read(p) {
            return v;
        }
        if spu2::Spu2::owns(p) {
            return self.spu2_read(p, width);
        }
        if let Some(v) = hw.iop_dma.read(p).or_else(|| hw.sif.iop_read(p)) {
            return v;
        }
        let a = p & !3;
        let v = hw.iop_regs.get(&a).copied().unwrap_or(0) >> ((p & 3) * 8);
        self.note_unknown(p, false);
        if width < 4 {
            v & if width == 1 { 0xFF } else { 0xFFFF }
        } else {
            v
        }
    }

    pub(crate) fn iop_io_write(&mut self, p: u32, v: u32, width: usize) {
        let hw = &mut self.hw;
        match p {
            0x1F80_1070 => {
                hw.i_stat &= v;
                return;
            }
            0x1F80_1074 => {
                hw.i_mask = v;
                return;
            }
            0x1F80_1078 => {
                hw.i_ctrl = v;
                return;
            }
            0x1F80_380C => {
                hw.iop_tty.push(v as u8);
                return;
            }
            0x1F40_2000..0x1F40_2040 => {
                if hw.cdvd.write(p, v as u8).is_some() {
                    return;
                }
            }
            _ => {}
        }
        if spu2::Spu2::owns(p) {
            self.spu2_write(p, v, width);
            return;
        }
        if let Some((n, off)) = IopTimer::index(p) {
            self.hw.iop_timers[n].write(off, v);
            return;
        }
        if let Some(done) = hw.sio2.write(p, v) {
            if done {
                hw.i_stat |= 1 << IOP_SIO2;
                if std::mem::take(&mut hw.sio2.out_dma_waiting) {
                    self.iop_dma_start(dma::IOP_SIO2_OUT);
                }
            }
            return;
        }
        if let Some(started) = hw.iop_dma.write(p, v, width) {
            if hw.iop_dma.update_master() {
                hw.i_stat |= 1 << 3;
            }
            if let Some(ch) = started {
                self.iop_dma_start(ch);
            }
            return;
        }
        if hw.sif.iop_write(p, v) {
            return;
        }
        let a = p & !3;
        let old = hw.iop_regs.get(&a).copied().unwrap_or(0);
        hw.iop_regs.insert(a, merge(old, v, p, width));
        self.note_unknown(p, true);
    }

    /// Avança o hardware `ee_cycles` ciclos do EE: temporizadores, vblank, DMA e disco.
    pub(crate) fn tick(&mut self, ee_cycles: u64) {
        let hw = &mut self.hw;
        let bus_cycles = ee_cycles / 2;
        for (i, t) in hw.ee_timers.iter_mut().enumerate() {
            if t.tick(bus_cycles) {
                hw.intc_stat |= 1 << (INTC_TIMER0 + i as u32);
            }
        }
        hw.iop_frac += ee_cycles;
        let iop = hw.iop_frac / IOP_DIVIDER;
        hw.iop_frac %= IOP_DIVIDER;
        for (i, t) in hw.iop_timers.iter_mut().enumerate() {
            if t.tick(i, iop) {
                hw.i_stat |= 1 << IOP_TIMER_IRQ[i];
            }
        }
        if hw.cdvd.pending > 0 {
            hw.cdvd.pending = hw.cdvd.pending.saturating_sub(iop);
            if hw.cdvd.pending == 0 {
                hw.cdvd.n_complete();
                hw.i_stat |= 1 << IOP_CDVD;
                if std::mem::take(&mut hw.cdvd.dma_waiting) {
                    self.cdvd_dma();
                }
            }
        }
        self.spu2_tick(iop);
        self.vblank_tick(ee_cycles);
        self.sif0_ee_pump();
        self.sif1_iop_pump();
    }

    /// Repassa ao INTC uma interrupção pendente do GS.
    pub(crate) fn gs_irq(&mut self) {
        if std::mem::take(&mut self.hw.gs.irq) {
            self.hw.intc_stat |= 1 << INTC_GS;
        }
    }

    fn vblank_tick(&mut self, ee_cycles: u64) {
        let hw = &mut self.hw;
        let frame = if hw.pal { FRAME_PAL } else { FRAME_NTSC };
        let vblank_at = frame - frame / 12;
        hw.frame_pos += ee_cycles;
        if !hw.in_vblank && hw.frame_pos >= vblank_at {
            hw.in_vblank = true;
            hw.intc_stat |= 1 << INTC_VBLANK_ON;
            hw.i_stat |= 1 << IOP_VBLANK_ON;
            hw.gs.raise(3); // VSINT
            if hw.video {
                hw.gs.sync();
                hw.frame = hw.gs.display_frame();
            }
            if std::mem::take(&mut hw.gs.irq) {
                hw.intc_stat |= 1 << INTC_GS;
            }
        }
        if hw.frame_pos >= frame {
            hw.frame_pos -= frame;
            hw.in_vblank = false;
            hw.frames += 1;
            hw.gs.field = !hw.gs.field;
            hw.intc_stat |= 1 << INTC_VBLANK_OFF;
            hw.i_stat |= 1 << IOP_VBLANK_OFF;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intc_mask_toggles_and_stat_clears() {
        let mut bus = Bus::new();
        bus.write32(0x1000_F010, 0x4);
        assert_eq!(bus.read32(0x1000_F010), 0x4);
        bus.write32(0x1000_F010, 0x4);
        assert_eq!(bus.read32(0x1000_F010), 0);
        bus.hw.intc_stat = 0xC;
        bus.write32(0x1000_F000, 0x4);
        assert_eq!(bus.read32(0x1000_F000), 0x8);
    }

    #[test]
    fn rdram_probe_finds_two_chips() {
        let mut bus = Bus::new();
        bus.write32(0x1000_F430, (0x21 << 16) | (1 << 6));
        bus.write32(0x1000_F430, 0x21 << 16);
        assert_eq!(bus.read32(0x1000_F440), 0x1F);
        assert_eq!(bus.read32(0x1000_F440), 0x1F);
        assert_eq!(bus.read32(0x1000_F440), 0);
    }

    #[test]
    fn vblank_raises_on_both_cpus() {
        let mut bus = Bus::new();
        bus.tick(FRAME_NTSC);
        assert_ne!(bus.hw.intc_stat & (1 << INTC_VBLANK_ON), 0);
        assert_ne!(bus.hw.i_stat & (1 << IOP_VBLANK_ON), 0);
        assert_ne!(bus.hw.intc_stat & (1 << INTC_VBLANK_OFF), 0);
        assert_eq!(bus.hw.frames, 1);
    }

    #[test]
    fn iop_i_ctrl_read_clears() {
        let mut bus = Bus::new();
        bus.iop_write32(0x1F80_1078, 1);
        assert_eq!(bus.iop_read32(0x1F80_1078), 1);
        assert_eq!(bus.iop_read32(0x1F80_1078), 0);
    }

    #[test]
    fn tty_collects_both_sides() {
        let mut bus = Bus::new();
        bus.write8(0x1000_F180, b'E');
        bus.iop_write8(0x1F80_380C, b'I');
        assert_eq!(bus.hw.ee_tty.take(), "E");
        assert_eq!(bus.hw.iop_tty.take(), "I");
    }
}

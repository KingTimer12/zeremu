//! Barramentos do EE e do IOP: memórias e despacho para os registradores de hardware.

use crate::bios::BIOS_SIZE;
use crate::hw::Hw;
use crate::tlb::{Phys, Tlb};
use std::collections::BTreeMap;

/// 32 MiB de RDRAM.
pub const RAM_SIZE: usize = 32 * 1024 * 1024;
/// 16 KiB de scratchpad.
pub const SPR_SIZE: usize = 16 * 1024;
/// 2 MiB de RAM do IOP.
pub const IOP_RAM_SIZE: usize = 2 * 1024 * 1024;
const IOP_SPR_SIZE: usize = 1024;
/// Memórias de micro programa e dados do VU0/VU1 vistas pelo EE.
const VU_SIZE: usize = 0x1_0000;

const BIOS_BASE: u32 = 0x1FC0_0000;
const BIOS_END: u32 = BIOS_BASE + BIOS_SIZE as u32;
const SPR_BASE: u32 = 0x7000_0000;
const IOP_RAM_EE_BASE: u32 = 0x1C00_0000;
const VU_BASE: u32 = 0x1100_0000;
/// Granularidade (log2 bytes) com que o JIT acompanha escritas sobre código.
pub(crate) const CODE_LINE_SHIFT: usize = 7;
/// Quantos endereços de E/S desconhecidos guardar para diagnóstico.
const MAX_UNKNOWN: usize = 512;

/// Contagem de acessos a registradores ainda não emulados.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IoStats {
    pub reads: u64,
    pub writes: u64,
    /// Último endereço físico desconhecido acessado.
    pub last_addr: u32,
}

/// Memórias do EE e do IOP e o hardware que os liga.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Bus {
    pub(crate) ram: Box<[u8]>,
    pub(crate) bios: Box<[u8]>,
    pub(crate) spr: Box<[u8]>,
    pub(crate) iop_ram: Box<[u8]>,
    iop_spr: Box<[u8]>,
    pub(crate) vu: Box<[u8]>,
    pub(crate) hw: Hw,
    /// TLB do EE (escrita pelo kernel com `tlbwi`).
    pub tlb: Tlb,
    pub io: IoStats,
    /// Registradores desconhecidos acessados (endereço físico -> acessos).
    pub unknown_io: BTreeMap<u32, u64>,
    /// Linhas de 128 bytes da RAM com código compilado pelo JIT (1 = tem bloco).
    #[serde(skip)]
    pub(crate) code_lines: Vec<u8>,
    /// Linhas com código que foram escritas desde a última checagem do JIT.
    #[serde(skip)]
    pub(crate) dirty_lines: Vec<u32>,
}

impl std::fmt::Debug for Bus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bus")
            .field("io", &self.io)
            .finish_non_exhaustive()
    }
}

impl Default for Bus {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy)]
enum Target {
    Ram(usize),
    Bios(usize),
    Spr(usize),
    IopRam(usize),
    IopSpr(usize),
    Vu(usize),
    Io(u32),
    None,
}

fn region(mem: &[u8], off: usize, n: usize) -> Option<&[u8]> {
    mem.get(off..off + n)
}

impl Bus {
    #[must_use]
    pub fn new() -> Self {
        Self {
            ram: vec![0; RAM_SIZE].into_boxed_slice(),
            bios: vec![0; BIOS_SIZE].into_boxed_slice(),
            spr: vec![0; SPR_SIZE].into_boxed_slice(),
            iop_ram: vec![0; IOP_RAM_SIZE].into_boxed_slice(),
            iop_spr: vec![0; IOP_SPR_SIZE].into_boxed_slice(),
            vu: vec![0; VU_SIZE].into_boxed_slice(),
            hw: Hw::default(),
            tlb: Tlb::default(),
            io: IoStats::default(),
            unknown_io: BTreeMap::new(),
            code_lines: Vec::new(),
            dirty_lines: Vec::new(),
        }
    }

    /// Copia uma BIOS para a região de ROM (corta ou completa com zeros).
    pub fn load_bios(&mut self, rom: &[u8]) {
        let n = rom.len().min(BIOS_SIZE);
        self.bios[..n].copy_from_slice(&rom[..n]);
    }

    /// Escreve bytes a partir de um endereço virtual do EE (para carregar ELFs).
    pub fn write_bytes(&mut self, vaddr: u32, data: &[u8]) {
        for (i, b) in data.iter().enumerate() {
            self.write8(vaddr.wrapping_add(i as u32), *b);
        }
    }

    /// Zera `len` bytes a partir de `vaddr`.
    pub fn fill_zero(&mut self, vaddr: u32, len: u32) {
        for i in 0..len {
            self.write8(vaddr.wrapping_add(i), 0);
        }
    }

    pub(crate) fn note_unknown(&mut self, p: u32, write: bool) {
        if write {
            self.io.writes += 1;
        } else {
            self.io.reads += 1;
        }
        self.io.last_addr = p;
        if self.unknown_io.len() < MAX_UNKNOWN || self.unknown_io.contains_key(&p) {
            *self.unknown_io.entry(p).or_default() += 1;
        }
    }

    // ---- EE ----

    /// kseg0/kseg1 são fixos; o resto passa pela TLB. Sem entrada na TLB (boot direto do
    /// ELF, sem kernel), usa o mapeamento padrão que o kernel montaria.
    fn ee_map(&self, vaddr: u32) -> Target {
        let p = if (0x8000_0000..0xC000_0000).contains(&vaddr) {
            vaddr & 0x1FFF_FFFF
        } else {
            match self.tlb.lookup(vaddr) {
                Some(Phys::Mem(p)) => p,
                Some(Phys::Scratchpad(o)) => return Target::Spr(o as usize),
                None if vaddr & 0xF000_0000 == SPR_BASE => {
                    return Target::Spr((vaddr as usize) & (SPR_SIZE - 1));
                }
                None => vaddr & 0x1FFF_FFFF,
            }
        };
        match p {
            _ if (p as usize) < RAM_SIZE => Target::Ram(p as usize),
            BIOS_BASE..BIOS_END => Target::Bios((p - BIOS_BASE) as usize),
            IOP_RAM_EE_BASE..0x1C20_0000 => Target::IopRam((p - IOP_RAM_EE_BASE) as usize),
            VU_BASE..0x1101_0000 => Target::Vu((p - VU_BASE) as usize),
            _ => Target::Io(p),
        }
    }

    /// Onde fica o código de `vaddr` para o JIT: `Some(Some(off))` na RAM, `Some(None)` na
    /// BIOS (nunca muda) e `None` fora delas (o JIT não compila).
    pub(crate) fn code_location(&self, vaddr: u32) -> Option<Option<usize>> {
        match self.ee_map(vaddr) {
            Target::Ram(o) => Some(Some(o)),
            Target::Bios(_) => Some(None),
            _ => None,
        }
    }

    /// Marca a linha de RAM `off` como contendo código compilado.
    pub(crate) fn mark_code(&mut self, off: usize) {
        if self.code_lines.is_empty() {
            self.code_lines = vec![0; RAM_SIZE >> CODE_LINE_SHIFT];
        }
        if let Some(c) = self.code_lines.get_mut(off >> CODE_LINE_SHIFT) {
            *c = 1;
        }
    }

    fn mem(&self, t: Target, n: usize) -> Option<&[u8]> {
        match t {
            Target::Ram(o) => region(&self.ram, o, n),
            Target::Bios(o) => region(&self.bios, o, n),
            Target::Spr(o) => region(&self.spr, o, n),
            Target::IopRam(o) => region(&self.iop_ram, o, n),
            Target::IopSpr(o) => region(&self.iop_spr, o, n),
            Target::Vu(o) => region(&self.vu, o, n),
            Target::Io(_) | Target::None => None,
        }
    }

    fn mem_mut(&mut self, t: Target, n: usize) -> Option<&mut [u8]> {
        let (m, o): (&mut [u8], usize) = match t {
            Target::Ram(o) => {
                let line = o >> CODE_LINE_SHIFT;
                if let Some(c) = self.code_lines.get_mut(line)
                    && *c != 0
                {
                    *c = 0;
                    self.dirty_lines.push(line as u32);
                }
                (&mut self.ram, o)
            }
            Target::Spr(o) => (&mut self.spr, o),
            Target::IopRam(o) => (&mut self.iop_ram, o),
            Target::IopSpr(o) => (&mut self.iop_spr, o),
            Target::Vu(o) => (&mut self.vu, o),
            Target::Bios(_) | Target::Io(_) | Target::None => return None,
        };
        m.get_mut(o..o + n)
    }

    fn ee_read<const N: usize>(&mut self, a: u32) -> [u8; N] {
        let mut out = [0u8; N];
        let t = self.ee_map(a);
        if let Target::Io(p) = t {
            for (i, chunk) in out.chunks_mut(4).enumerate() {
                let v = self.ee_io_read(p + 4 * i as u32, N.min(4));
                chunk.copy_from_slice(&v.to_le_bytes()[..chunk.len()]);
            }
        } else if let Some(s) = self.mem(t, N) {
            out.copy_from_slice(s);
        }
        out
    }

    fn ee_write<const N: usize>(&mut self, a: u32, v: [u8; N]) {
        let t = self.ee_map(a);
        if let Target::Io(p) = t {
            for (i, chunk) in v.chunks(4).enumerate() {
                let mut w = [0u8; 4];
                w[..chunk.len()].copy_from_slice(chunk);
                self.ee_io_write(p + 4 * i as u32, u32::from_le_bytes(w), N.min(4));
            }
        } else if let Some(s) = self.mem_mut(t, N) {
            s.copy_from_slice(&v);
        }
    }

    #[must_use]
    pub fn read8(&mut self, a: u32) -> u8 {
        self.ee_read::<1>(a)[0]
    }
    #[must_use]
    pub fn read16(&mut self, a: u32) -> u16 {
        u16::from_le_bytes(self.ee_read(a))
    }
    #[must_use]
    pub fn read32(&mut self, a: u32) -> u32 {
        u32::from_le_bytes(self.ee_read(a))
    }
    #[must_use]
    pub fn read64(&mut self, a: u32) -> u64 {
        u64::from_le_bytes(self.ee_read(a))
    }
    #[must_use]
    pub fn read128(&mut self, a: u32) -> u128 {
        u128::from_le_bytes(self.ee_read(a))
    }
    pub fn write8(&mut self, a: u32, v: u8) {
        self.ee_write(a, [v]);
    }
    pub fn write16(&mut self, a: u32, v: u16) {
        self.ee_write(a, v.to_le_bytes());
    }
    pub fn write32(&mut self, a: u32, v: u32) {
        self.ee_write(a, v.to_le_bytes());
    }
    pub fn write64(&mut self, a: u32, v: u64) {
        self.ee_write(a, v.to_le_bytes());
    }
    pub fn write128(&mut self, a: u32, v: u128) {
        self.ee_write(a, v.to_le_bytes());
    }

    // ---- IOP ----

    fn iop_map(a: u32) -> Target {
        if a >= 0xFFFE_0000 {
            return Target::None; // controle de cache
        }
        let p = a & 0x1FFF_FFFF;
        match p {
            0..0x0080_0000 => Target::IopRam((p as usize) & (IOP_RAM_SIZE - 1)),
            0x1F80_0000..0x1F80_0400 => Target::IopSpr((p & 0x3FF) as usize),
            BIOS_BASE..BIOS_END => Target::Bios((p - BIOS_BASE) as usize),
            _ => Target::Io(p),
        }
    }

    fn iop_read<const N: usize>(&mut self, a: u32) -> [u8; N] {
        let t = Self::iop_map(a);
        let mut out = [0u8; N];
        if let Target::Io(p) = t {
            let v = self.iop_io_read(p, N);
            out.copy_from_slice(&v.to_le_bytes()[..N]);
        } else if let Some(s) = self.mem(t, N) {
            out.copy_from_slice(s);
        }
        out
    }

    fn iop_write<const N: usize>(&mut self, a: u32, v: [u8; N]) {
        let t = Self::iop_map(a);
        if let Target::Io(p) = t {
            let mut w = [0u8; 4];
            w[..N].copy_from_slice(&v);
            self.iop_io_write(p, u32::from_le_bytes(w), N);
        } else if let Some(s) = self.mem_mut(t, N) {
            s.copy_from_slice(&v);
        }
    }

    #[must_use]
    pub fn iop_read8(&mut self, a: u32) -> u8 {
        self.iop_read::<1>(a)[0]
    }
    #[must_use]
    pub fn iop_read16(&mut self, a: u32) -> u16 {
        u16::from_le_bytes(self.iop_read(a))
    }
    #[must_use]
    pub fn iop_read32(&mut self, a: u32) -> u32 {
        u32::from_le_bytes(self.iop_read(a))
    }
    pub fn iop_write8(&mut self, a: u32, v: u8) {
        self.iop_write(a, [v]);
    }
    pub fn iop_write16(&mut self, a: u32, v: u16) {
        self.iop_write(a, v.to_le_bytes());
    }
    pub fn iop_write32(&mut self, a: u32, v: u32) {
        self.iop_write(a, v.to_le_bytes());
    }

    /// Palavra da RAM do IOP (para DMA; `a` é físico).
    pub(crate) fn iop_ram32(&self, a: u32) -> u32 {
        let o = (a as usize) & (IOP_RAM_SIZE - 1) & !3;
        let mut w = [0u8; 4];
        w.copy_from_slice(&self.iop_ram[o..o + 4]);
        u32::from_le_bytes(w)
    }

    pub(crate) fn set_iop_ram32(&mut self, a: u32, v: u32) {
        let o = (a as usize) & (IOP_RAM_SIZE - 1) & !3;
        self.iop_ram[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kseg_mirrors_hit_same_ram() {
        let mut bus = Bus::new();
        bus.write32(0x8010_0000, 0xDEAD_BEEF);
        assert_eq!(bus.read32(0x0010_0000), 0xDEAD_BEEF);
        assert_eq!(bus.read32(0xA010_0000), 0xDEAD_BEEF);
    }

    #[test]
    fn bios_is_read_only_and_shared_with_iop() {
        let mut bus = Bus::new();
        bus.load_bios(&[1, 2, 3, 4]);
        bus.write32(0xBFC0_0000, 0);
        assert_eq!(bus.read32(0xBFC0_0000), 0x0403_0201);
        assert_eq!(bus.iop_read32(0xBFC0_0000), 0x0403_0201);
    }

    #[test]
    fn unknown_io_is_counted() {
        let mut bus = Bus::new();
        bus.write32(0x1000_7F00, 1);
        let _ = bus.read32(0x1000_7F10);
        assert_eq!(bus.io.writes, 1);
        assert_eq!(bus.io.reads, 1);
        assert_eq!(bus.io.last_addr, 0x1000_7F10);
    }

    #[test]
    fn ee_sees_iop_ram() {
        let mut bus = Bus::new();
        bus.iop_write32(0x8000_1000, 0x1234_5678);
        assert_eq!(bus.read32(0xBC00_1000), 0x1234_5678);
    }
}

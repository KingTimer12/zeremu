//! Barramento do EE: RAM principal, BIOS, scratchpad e registradores de E/S (ainda inertes).

use crate::bios::BIOS_SIZE;

/// 32 MiB de RDRAM.
pub const RAM_SIZE: usize = 32 * 1024 * 1024;
/// 16 KiB de scratchpad.
pub const SPR_SIZE: usize = 16 * 1024;

const BIOS_BASE: u32 = 0x1FC0_0000;
const SPR_BASE: u32 = 0x7000_0000;

/// Contagem de acessos a regiões ainda não emuladas.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct IoStats {
    pub reads: u64,
    pub writes: u64,
    /// Último endereço físico acessado fora da memória.
    pub last_addr: u32,
}

/// Memória do EE.
pub struct Bus {
    ram: Box<[u8]>,
    bios: Box<[u8]>,
    spr: Box<[u8]>,
    pub io: IoStats,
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

enum Target {
    Ram(usize),
    Bios(usize),
    Spr(usize),
    Io(u32),
}

impl Bus {
    #[must_use]
    pub fn new() -> Self {
        Self {
            ram: vec![0; RAM_SIZE].into_boxed_slice(),
            bios: vec![0; BIOS_SIZE].into_boxed_slice(),
            spr: vec![0; SPR_SIZE].into_boxed_slice(),
            io: IoStats::default(),
        }
    }

    /// Copia uma BIOS para a região de ROM (corta ou completa com zeros).
    pub fn load_bios(&mut self, rom: &[u8]) {
        let n = rom.len().min(BIOS_SIZE);
        self.bios[..n].copy_from_slice(&rom[..n]);
    }

    /// Escreve bytes a partir de um endereço virtual (para carregar ELFs).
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

    fn map(vaddr: u32) -> Target {
        if vaddr & 0xF000_0000 == SPR_BASE {
            return Target::Spr((vaddr as usize) & (SPR_SIZE - 1));
        }
        let p = vaddr & 0x1FFF_FFFF;
        if (p as usize) < RAM_SIZE {
            Target::Ram(p as usize)
        } else if (BIOS_BASE..BIOS_BASE + BIOS_SIZE as u32).contains(&p) {
            Target::Bios((p - BIOS_BASE) as usize)
        } else {
            Target::Io(p)
        }
    }

    fn slice<const N: usize>(&mut self, vaddr: u32, write: bool) -> Option<&mut [u8; N]> {
        let (mem, off): (&mut [u8], usize) = match Self::map(vaddr) {
            Target::Ram(o) => (&mut self.ram, o),
            Target::Bios(o) if !write => (&mut self.bios, o),
            Target::Spr(o) => (&mut self.spr, o),
            Target::Bios(_) => return None,
            Target::Io(p) => {
                if write {
                    self.io.writes += 1;
                } else {
                    self.io.reads += 1;
                }
                self.io.last_addr = p;
                return None;
            }
        };
        mem.get_mut(off..off + N).and_then(|s| s.try_into().ok())
    }

    #[must_use]
    pub fn read8(&mut self, a: u32) -> u8 {
        self.slice::<1>(a, false).map_or(0, |s| s[0])
    }
    #[must_use]
    pub fn read16(&mut self, a: u32) -> u16 {
        self.slice::<2>(a, false)
            .map_or(0, |s| u16::from_le_bytes(*s))
    }
    #[must_use]
    pub fn read32(&mut self, a: u32) -> u32 {
        self.slice::<4>(a, false)
            .map_or(0, |s| u32::from_le_bytes(*s))
    }
    #[must_use]
    pub fn read64(&mut self, a: u32) -> u64 {
        self.slice::<8>(a, false)
            .map_or(0, |s| u64::from_le_bytes(*s))
    }
    #[must_use]
    pub fn read128(&mut self, a: u32) -> u128 {
        self.slice::<16>(a, false)
            .map_or(0, |s| u128::from_le_bytes(*s))
    }
    pub fn write8(&mut self, a: u32, v: u8) {
        if let Some(s) = self.slice::<1>(a, true) {
            s[0] = v;
        }
    }
    pub fn write16(&mut self, a: u32, v: u16) {
        if let Some(s) = self.slice::<2>(a, true) {
            *s = v.to_le_bytes();
        }
    }
    pub fn write32(&mut self, a: u32, v: u32) {
        if let Some(s) = self.slice::<4>(a, true) {
            *s = v.to_le_bytes();
        }
    }
    pub fn write64(&mut self, a: u32, v: u64) {
        if let Some(s) = self.slice::<8>(a, true) {
            *s = v.to_le_bytes();
        }
    }
    pub fn write128(&mut self, a: u32, v: u128) {
        if let Some(s) = self.slice::<16>(a, true) {
            *s = v.to_le_bytes();
        }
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
    fn bios_is_read_only() {
        let mut bus = Bus::new();
        bus.load_bios(&[1, 2, 3, 4]);
        bus.write32(0xBFC0_0000, 0);
        assert_eq!(bus.read32(0xBFC0_0000), 0x0403_0201);
    }

    #[test]
    fn io_access_is_counted() {
        let mut bus = Bus::new();
        bus.write32(0x1000_F000, 1);
        assert_eq!(bus.read32(0x1200_1000), 0);
        assert_eq!(bus.io.writes, 1);
        assert_eq!(bus.io.reads, 1);
        assert_eq!(bus.io.last_addr, 0x1200_1000);
    }
}

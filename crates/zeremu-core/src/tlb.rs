//! TLB do R5900 (48 entradas), achatada numa tabela por página de 4 KiB para busca rápida.

/// Uma entrada da TLB como o COP0 a escreve.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TlbEntry {
    pub page_mask: u32,
    pub entry_hi: u32,
    pub entry_lo0: u32,
    pub entry_lo1: u32,
}

impl TlbEntry {
    /// Tamanho de cada metade (página par/ímpar) em bytes.
    fn half_size(&self) -> u32 {
        ((self.page_mask & 0x01FF_E000) >> 1) + 0x1000
    }

    fn base(&self) -> u32 {
        self.entry_hi & !((self.page_mask & 0x01FF_E000) | 0x1FFF)
    }
}

/// Página mapeada: bit 31 = válida, bit 30 = scratchpad, resto = número da página física.
const VALID: u32 = 1 << 31;
const SPR: u32 = 1 << 30;

/// Destino de um endereço virtual.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phys {
    /// Endereço físico na memória comum.
    Mem(u32),
    /// Deslocamento dentro do scratchpad.
    Scratchpad(u32),
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Tlb {
    #[serde(with = "serde_big_array::BigArray")]
    pub entries: [TlbEntry; 48],
    pages: Box<[u32]>,
    /// Muda a cada `tlbwi`; o JIT descarta os blocos quando vê outro valor.
    #[serde(skip)]
    pub(crate) generation: u32,
}

impl std::fmt::Debug for Tlb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tlb").finish_non_exhaustive()
    }
}

impl Default for Tlb {
    fn default() -> Self {
        Self {
            entries: [TlbEntry::default(); 48],
            pages: vec![0; 1 << 20].into_boxed_slice(),
            generation: 0,
        }
    }
}

impl Tlb {
    /// Tradução de um endereço fora de kseg0/kseg1. `None` se nenhuma entrada o cobre.
    #[inline]
    #[must_use]
    pub fn lookup(&self, vaddr: u32) -> Option<Phys> {
        let e = self.pages[(vaddr >> 12) as usize];
        if e & VALID == 0 {
            return None;
        }
        let off = vaddr & 0xFFF;
        let page = e & 0x000F_FFFF;
        Some(if e & SPR != 0 {
            Phys::Scratchpad(((page << 12) | off) & 0x3FFF)
        } else {
            Phys::Mem((page << 12) | off)
        })
    }

    /// `tlbwi`: grava a entrada `index` e refaz o mapa das páginas afetadas.
    pub fn write(&mut self, index: usize, e: TlbEntry) {
        let Some(old) = self.entries.get(index).copied() else {
            return;
        };
        self.unmap(&old);
        self.generation = self.generation.wrapping_add(1);
        self.entries[index] = e;
        self.map(&e);
    }

    fn halves(e: &TlbEntry) -> [(u32, u32, u32); 2] {
        let size = e.half_size();
        let base = e.base();
        [
            (base, e.entry_lo0, size),
            (base.wrapping_add(size), e.entry_lo1, size),
        ]
    }

    fn unmap(&mut self, e: &TlbEntry) {
        for (va, lo, size) in Self::halves(e) {
            if lo & 2 == 0 && e.entry_lo0 >> 31 == 0 {
                continue;
            }
            for p in 0..size >> 12 {
                let i = ((va >> 12) + p) as usize;
                if let Some(slot) = self.pages.get_mut(i) {
                    *slot = 0;
                }
            }
        }
    }

    fn map(&mut self, e: &TlbEntry) {
        let spr = e.entry_lo0 >> 31 != 0;
        for (va, lo, size) in Self::halves(e) {
            if !spr && lo & 2 == 0 {
                continue; // metade inválida
            }
            let pfn = (lo >> 6) & 0x000F_FFFF;
            for p in 0..size >> 12 {
                let i = ((va >> 12) + p) as usize;
                let phys = if spr {
                    VALID | SPR | (((va >> 12) + p) & 3)
                } else {
                    VALID | (pfn + p)
                };
                if let Some(slot) = self.pages.get_mut(i) {
                    *slot = phys;
                }
            }
        }
    }

    /// `tlbp`: índice da entrada que cobre `entry_hi`, se houver.
    #[must_use]
    pub fn probe(&self, entry_hi: u32) -> Option<usize> {
        self.entries.iter().position(|e| {
            let mask = !((e.page_mask & 0x01FF_E000) | 0x1FFF);
            (e.entry_hi & mask) == (entry_hi & mask)
                && (e.entry_lo0 & e.entry_lo1 & 1 != 0 || e.entry_hi & 0xFF == entry_hi & 0xFF)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_kseg3_page_pair_to_ram() {
        let mut t = Tlb::default();
        // par de páginas de 16 KiB: 0xFFFF8000 -> 0x78000 e 0xFFFFC000 -> 0x7C000
        t.write(
            1,
            TlbEntry {
                page_mask: 0x6000,
                entry_hi: 0xFFFF_8000,
                entry_lo0: (0x78 << 6) | 0x1E,
                entry_lo1: (0x7C << 6) | 0x1E,
            },
        );
        assert_eq!(t.lookup(0xFFFF_8010), Some(Phys::Mem(0x7_8010)));
        assert_eq!(t.lookup(0xFFFF_C004), Some(Phys::Mem(0x7_C004)));
        assert_eq!(t.lookup(0xFFFF_7000), None);
    }

    #[test]
    fn scratchpad_entry_and_rewrite_unmaps_old() {
        let mut t = Tlb::default();
        let spr = TlbEntry {
            page_mask: 0,
            entry_hi: 0x7000_0000,
            entry_lo0: 0x8000_0006,
            entry_lo1: 0x0000_0006,
        };
        t.write(0, spr);
        assert_eq!(t.lookup(0x7000_1008), Some(Phys::Scratchpad(0x1008)));
        t.write(0, TlbEntry::default());
        assert_eq!(t.lookup(0x7000_1008), None);
    }
}

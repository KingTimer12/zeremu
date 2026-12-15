//! Temporizadores do EE (4, 16 bits) e do IOP (3 de 16 bits e 3 de 32 bits).

/// Ciclos do barramento do EE (metade do clock do EE) por linha de vídeo.
pub(crate) const EE_BUS_PER_HBLANK: u64 = 9_371;
/// Ciclos do IOP por linha de vídeo.
pub(crate) const IOP_PER_HBLANK: u64 = 2_350;

#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct EeTimer {
    pub count: u32,
    pub mode: u32,
    pub comp: u32,
    pub hold: u32,
    frac: u64,
}

impl EeTimer {
    pub fn read(&self, off: u32) -> u32 {
        match off {
            0x00 => self.count,
            0x10 => self.mode,
            0x20 => self.comp,
            _ => self.hold,
        }
    }

    pub fn write(&mut self, off: u32, v: u32) {
        match off {
            0x00 => self.count = v & 0xFFFF,
            // EQUF/OVFF: escrever 1 limpa
            0x10 => self.mode = (v & 0x3FF) | (self.mode & 0xC00 & !(v & 0xC00)),
            0x20 => self.comp = v & 0xFFFF,
            _ => self.hold = v & 0xFFFF,
        }
    }

    /// Avança `bus` ciclos do barramento. Devolve `true` se pediu interrupção.
    pub fn tick(&mut self, bus: u64) -> bool {
        if self.mode & 0x80 == 0 {
            return false;
        }
        let div = match self.mode & 3 {
            0 => 1,
            1 => 16,
            2 => 256,
            _ => EE_BUS_PER_HBLANK,
        };
        self.frac += bus;
        let inc = self.frac / div;
        self.frac %= div;
        if inc == 0 {
            return false;
        }
        let mut irq = false;
        let old = u64::from(self.count);
        let mut new = old + inc;
        let comp = u64::from(self.comp);
        if old < comp && new >= comp {
            if self.mode & 0x100 != 0 && self.mode & 0x400 == 0 {
                self.mode |= 0x400;
                irq = true;
            }
            if self.mode & 0x40 != 0 {
                new -= comp;
            }
        }
        if new > 0xFFFF {
            if self.mode & 0x200 != 0 && self.mode & 0x800 == 0 {
                self.mode |= 0x800;
                irq = true;
            }
            new &= 0xFFFF;
        }
        self.count = new as u32;
        irq
    }
}

#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct IopTimer {
    pub count: u64,
    pub mode: u32,
    pub target: u64,
    frac: u64,
}

/// Bits do `I_STAT` de cada temporizador do IOP.
pub(crate) const IOP_TIMER_IRQ: [u32; 6] = [4, 5, 6, 14, 15, 16];

impl IopTimer {
    pub fn index(p: u32) -> Option<(usize, u32)> {
        match p {
            0x1F80_1100..0x1F80_1130 => Some((((p - 0x1F80_1100) >> 4) as usize, p & 0xF)),
            0x1F80_1480..0x1F80_14B0 => Some((3 + ((p - 0x1F80_1480) >> 4) as usize, p & 0xF)),
            _ => None,
        }
    }

    pub fn read(&mut self, off: u32) -> u32 {
        match off {
            0x0 => self.count as u32,
            0x4 => {
                let m = self.mode;
                self.mode &= !0x1800;
                m
            }
            0x8 => self.target as u32,
            _ => 0,
        }
    }

    pub fn write(&mut self, off: u32, v: u32) {
        match off {
            0x0 => self.count = u64::from(v),
            0x4 => {
                self.mode = (v & !0x1C00) | 0x400;
                self.count = 0;
            }
            0x8 => self.target = u64::from(v),
            _ => {}
        }
    }

    /// Avança `cycles` ciclos do IOP. Devolve `true` se pediu interrupção.
    pub fn tick(&mut self, n: usize, cycles: u64) -> bool {
        let hblank = (n == 1 || n == 3) && self.mode & 0x100 != 0;
        let div = if hblank {
            IOP_PER_HBLANK
        } else if n == 2 && self.mode & 0x200 != 0 {
            8
        } else if n >= 4 {
            [1, 8, 16, 256][((self.mode >> 13) & 3) as usize]
        } else {
            1
        };
        self.frac += cycles;
        let inc = self.frac / div;
        self.frac %= div;
        if inc == 0 {
            return false;
        }
        let max = if n < 3 { 0xFFFF } else { 0xFFFF_FFFF };
        let mut fire = false;
        let old = self.count;
        let mut new = old + inc;
        if old < self.target && new >= self.target {
            self.mode |= 0x800;
            fire |= self.mode & 0x10 != 0;
            if self.mode & 0x8 != 0 && self.target > 0 {
                new = (new - self.target) % self.target.max(1);
            }
        }
        if new > max {
            self.mode |= 0x1000;
            fire |= self.mode & 0x20 != 0;
            new &= max;
        }
        self.count = new;
        if fire && self.mode & 0x400 != 0 {
            if self.mode & 0x40 == 0 {
                self.mode &= !0x400; // modo de disparo único
            }
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ee_timer_compare_raises_once() {
        let mut t = EeTimer::default();
        t.write(0x20, 100);
        t.write(0x10, 0x80 | 0x100);
        assert!(!t.tick(50));
        assert!(t.tick(60));
        assert_eq!(t.count, 110);
        assert!(!t.tick(70_000));
    }

    #[test]
    fn iop_timer_target_with_reset() {
        let mut t = IopTimer::default();
        t.write(0x8, 1000);
        t.write(0x4, 0x10 | 0x8 | 0x40);
        assert!(t.tick(5, 1500));
        assert_eq!(t.count, 500);
        assert!(t.tick(5, 600));
    }
}

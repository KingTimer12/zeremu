//! SPU2: os dois núcleos de som do PS2.
//!
//! Cada núcleo tem 24 vozes ADPCM com envelope ADSR, uma entrada de PCM por DMA automático
//! (ADMA, usada por vídeos e música em stream) e volume mestre. A saída do núcleo 0 entra no
//! núcleo 1, que gera as amostras finais a 48 kHz. Reverb, ruído e modulação de pitch não são
//! emulados.

use crate::bus::Bus;
use std::collections::VecDeque;

/// Halfwords na RAM de som (2 MiB).
const RAM_WORDS: usize = 1 << 20;
const RAM_MASK: u32 = RAM_WORDS as u32 - 1;
/// Ciclos do IOP por amostra de saída (36,864 MHz / 48 kHz).
const IOP_CYCLES_PER_SAMPLE: u64 = 768;
/// Amostras por canal num bloco de ADMA (512 bytes por canal, esquerdo e depois direito).
const ADMA_SAMPLES: usize = 256;
/// Palavras de 32 bits num bloco de ADMA.
const ADMA_WORDS: u32 = 256;
/// Saída guardada no máximo (1 s); o resto é descartado se ninguém ler.
const MAX_OUT: usize = 48_000;
/// Bit do SPU2 no I_STAT do IOP.
const IOP_SPU2: u32 = 9;
/// Canal de DMA do IOP de cada núcleo.
const DMA_CHANNEL: [usize; 2] = [4, 7];
const BASE: u32 = 0x1F90_0000;
/// Filtros de predição do ADPCM (coeficientes / 64).
const FILTERS: [(i32, i32); 5] = [(0, 0), (60, 0), (115, -52), (98, -55), (122, -60)];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum Phase {
    #[default]
    Off,
    Attack,
    Decay,
    Sustain,
    Release,
}

/// Um passo do envelope, no estilo do SPU do PS1/PS2.
fn env_step(level: &mut i32, counter: &mut u32, rate: u32, dec: bool, exp: bool) {
    let shift = (rate >> 2) as i32;
    let raw = (rate & 3) as i32;
    let mut step = if dec { -8 + raw } else { 7 - raw };
    step <<= (11 - shift).max(0);
    let mut inc = 0x8000u32 >> (shift - 11).clamp(0, 31);
    if exp && !dec && *level > 0x6000 {
        inc >>= 2;
    }
    if exp && dec {
        step = (step * *level) >> 15;
    }
    *counter += inc;
    if *counter & 0x8000 != 0 {
        *counter = 0;
        *level = (*level + step).clamp(0, 0x7FFF);
    }
}

/// Volume fixo de um registrador VOL (o modo de varredura fica no último valor fixo).
fn fixed_volume(v: u16, last: i32) -> i32 {
    if v & 0x8000 == 0 {
        i32::from((v << 1) as i16)
    } else {
        last
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
struct Voice {
    vol: [u16; 2],
    /// Volume efetivo de cada lado (lido em VOLXL/VOLXR).
    volx: [i32; 2],
    pitch: u16,
    adsr1: u16,
    adsr2: u16,
    ssa: u32,
    lsax: u32,
    /// Endereço do bloco ADPCM tocando agora.
    nax: u32,
    level: i32,
    env_counter: u32,
    phase: Phase,
    /// Posição fracionária (4.12) dentro do bloco.
    counter: u32,
    block: [i16; 28],
    pos: usize,
    flags: u8,
    hist: [i32; 2],
    prev: i32,
    cur: i32,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            vol: [0; 2],
            volx: [0; 2],
            pitch: 0,
            adsr1: 0,
            adsr2: 0,
            ssa: 0,
            lsax: 0,
            nax: 0,
            level: 0,
            env_counter: 0,
            phase: Phase::Off,
            counter: 0,
            block: [0; 28],
            pos: 0,
            flags: 0,
            hist: [0; 2],
            prev: 0,
            cur: 0,
        }
    }
}

/// Endereços que disparam a IRQ do SPU2 (um por núcleo, se ligada).
type IrqWatch = [Option<u32>; 2];

fn hit(watch: &IrqWatch, from: u32, len: u32) -> u8 {
    let mut bits = 0;
    for (c, w) in watch.iter().enumerate() {
        if let Some(a) = *w
            && a.wrapping_sub(from) & RAM_MASK < len
        {
            bits |= 1 << c;
        }
    }
    bits
}

impl Voice {
    fn key_on(&mut self, ram: &[u16], watch: &IrqWatch) -> u8 {
        self.nax = self.ssa;
        self.hist = [0; 2];
        self.counter = 0;
        self.level = 0;
        self.env_counter = 0;
        self.phase = Phase::Attack;
        let irq = self.decode(ram, watch);
        self.prev = 0;
        self.cur = i32::from(self.block[0]);
        irq
    }

    fn decode(&mut self, ram: &[u16], watch: &IrqWatch) -> u8 {
        let a = self.nax & RAM_MASK;
        let hdr = ram[a as usize];
        let mut shift = u32::from(hdr & 0xF);
        if shift > 12 {
            shift = 9;
        }
        let (f0, f1) = FILTERS[usize::from((hdr >> 4) & 7).min(4)];
        self.flags = (hdr >> 8) as u8;
        if self.flags & 4 != 0 {
            self.lsax = a;
        }
        for (i, out) in self.block.iter_mut().enumerate() {
            let word = ram[((a + 1 + i as u32 / 4) & RAM_MASK) as usize];
            let nib = (word >> ((i % 4) * 4)) & 0xF;
            let s = i32::from((nib << 12) as i16) >> shift;
            let v = (s + ((self.hist[0] * f0 + self.hist[1] * f1 + 32) >> 6))
                .clamp(i32::from(i16::MIN), i32::from(i16::MAX));
            self.hist[1] = self.hist[0];
            self.hist[0] = v;
            *out = v as i16;
        }
        self.pos = 0;
        hit(watch, a, 8)
    }

    /// Passa à próxima amostra do ADPCM. Devolve (IRQ, fim de bloco com flag de fim).
    fn advance(&mut self, ram: &[u16], watch: &IrqWatch) -> (u8, bool) {
        self.prev = self.cur;
        self.pos += 1;
        let mut irq = 0;
        let mut end = false;
        if self.pos >= 28 {
            if self.flags & 1 != 0 {
                end = true;
                if self.flags & 2 != 0 {
                    self.nax = self.lsax;
                } else {
                    self.phase = Phase::Off;
                    self.level = 0;
                    self.nax = self.lsax;
                }
            } else {
                self.nax = (self.nax + 8) & RAM_MASK;
            }
            irq = self.decode(ram, watch);
        }
        self.cur = i32::from(self.block[self.pos]);
        (irq, end)
    }

    fn envelope(&mut self) {
        let (a1, a2) = (u32::from(self.adsr1), u32::from(self.adsr2));
        match self.phase {
            Phase::Off => {}
            Phase::Attack => {
                env_step(
                    &mut self.level,
                    &mut self.env_counter,
                    (a1 >> 8) & 0x7F,
                    false,
                    a1 & 0x8000 != 0,
                );
                if self.level >= 0x7FFF {
                    self.phase = Phase::Decay;
                }
            }
            Phase::Decay => {
                env_step(
                    &mut self.level,
                    &mut self.env_counter,
                    ((a1 >> 4) & 0xF) * 4,
                    true,
                    true,
                );
                if self.level <= (((a1 & 0xF) + 1) * 0x800) as i32 {
                    self.phase = Phase::Sustain;
                }
            }
            Phase::Sustain => env_step(
                &mut self.level,
                &mut self.env_counter,
                (a2 >> 6) & 0x7F,
                a2 & 0x4000 != 0,
                a2 & 0x8000 != 0,
            ),
            Phase::Release => {
                env_step(
                    &mut self.level,
                    &mut self.env_counter,
                    (a2 & 0x1F) * 4,
                    true,
                    a2 & 0x20 != 0,
                );
                if self.level == 0 {
                    self.phase = Phase::Off;
                }
            }
        }
    }

    /// Próxima amostra já com envelope. Devolve (amostra, IRQ, chegou ao fim).
    fn sample(&mut self, ram: &[u16], watch: &IrqWatch) -> (i32, u8, bool) {
        if self.phase == Phase::Off {
            return (0, 0, false);
        }
        let frac = (self.counter & 0xFFF) as i32;
        let s = self.prev + (((self.cur - self.prev) * frac) >> 12);
        self.counter += u32::from(self.pitch.min(0x3FFF));
        let (mut irq, mut end) = (0, false);
        while self.counter >= 0x1000 {
            self.counter -= 0x1000;
            let (i, e) = self.advance(ram, watch);
            irq |= i;
            end |= e;
        }
        self.envelope();
        ((s * self.level) >> 15, irq, end)
    }
}

/// Uma transferência de DMA em andamento num núcleo.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
struct Job {
    madr: u32,
    /// Palavras de 32 bits que faltam (ADMA) ou 0 (manual, só esperando terminar).
    words: u32,
    adma: bool,
    /// Ciclos do IOP até o fim de uma transferência manual.
    delay: u64,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Core {
    voices: [Voice; 24],
    attr: u16,
    vmix: [u32; 2],
    irqa: u32,
    tsa: u32,
    admas: u16,
    endx: u32,
    mvol: [u16; 2],
    mvolx: [i32; 2],
    /// PCM recebido por ADMA esperando ser tocado.
    adma: VecDeque<[i16; 2]>,
    adma_half: u32,
    dma: Option<Job>,
}

impl Default for Core {
    fn default() -> Self {
        Self {
            voices: [Voice::default(); 24],
            attr: 0,
            vmix: [0; 2],
            irqa: 0,
            tsa: 0,
            admas: 0,
            endx: 0,
            mvol: [0; 2],
            mvolx: [0x7FFF; 2],
            adma: VecDeque::with_capacity(2 * ADMA_SAMPLES),
            adma_half: 0,
            dma: None,
        }
    }
}

/// Os dois núcleos, a RAM de som e a saída a 48 kHz.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Spu2 {
    ram: Vec<u16>,
    cores: [Core; 2],
    /// Últimos valores escritos, para os registradores sem comportamento próprio.
    regs: Vec<u16>,
    /// Bits 2 e 3: IRQ pendente do núcleo 0 e 1.
    irqinfo: u16,
    /// Há uma IRQ para repassar ao IOP.
    irq: bool,
    frac: u64,
    /// Amostras estéreo prontas para o host.
    pub out: VecDeque<[i16; 2]>,
    /// Blocos de ADMA tocados, por núcleo (depuração).
    pub adma_blocks: [u64; 2],
}

impl std::fmt::Debug for Spu2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Spu2")
            .field("irqinfo", &self.irqinfo)
            .field("out", &self.out.len())
            .finish_non_exhaustive()
    }
}

impl Default for Spu2 {
    fn default() -> Self {
        Self {
            ram: vec![0; RAM_WORDS],
            cores: Default::default(),
            regs: vec![0; 0x400],
            irqinfo: 0,
            irq: false,
            frac: 0,
            out: VecDeque::new(),
            adma_blocks: [0; 2],
        }
    }
}

fn set_hi(a: &mut u32, v: u16) {
    *a = (*a & 0xFFFF) | (u32::from(v & 0xF) << 16);
}

fn set_lo(a: &mut u32, v: u16) {
    *a = (*a & 0xF_0000) | u32::from(v);
}

impl Spu2 {
    /// O endereço pertence ao SPU2.
    pub fn owns(p: u32) -> bool {
        (BASE..BASE + 0x800).contains(&p)
    }

    fn watch(&self) -> IrqWatch {
        std::array::from_fn(|c| {
            let core = &self.cores[c];
            (core.attr & 0x40 != 0).then_some(core.irqa)
        })
    }

    fn raise(&mut self, bits: u8) {
        for c in 0..2 {
            if bits & (1 << c) != 0 {
                self.irqinfo |= 4 << c;
                self.irq = true;
            }
        }
    }

    /// Lê um halfword.
    pub fn read(&mut self, p: u32) -> u16 {
        let off = p.wrapping_sub(BASE) & 0x7FE;
        let stored = self.regs[(off / 2) as usize];
        if off >= 0x760 {
            return if off == 0x7C2 { self.irqinfo } else { stored };
        }
        let core = &self.cores[(off >> 10) as usize & 1];
        let r = off & 0x3FF;
        match r {
            0x000..0x180 => {
                let v = &core.voices[(r >> 4) as usize];
                match (r >> 1) & 7 {
                    5 => v.level as u16,
                    6 => v.volx[0] as u16,
                    7 => v.volx[1] as u16,
                    _ => stored,
                }
            }
            0x1C0..0x2E0 => {
                let (n, k) = ((r - 0x1C0) / 0xC, (r - 0x1C0) % 0xC);
                let v = &core.voices[n as usize];
                match k {
                    8 => (v.nax >> 16) as u16,
                    0xA => v.nax as u16,
                    _ => stored,
                }
            }
            0x340 => core.endx as u16,
            0x342 => (core.endx >> 16) as u16,
            // STATX: DMA sempre pronto
            0x344 => 0x80,
            _ => stored,
        }
    }

    /// Escreve um halfword.
    pub fn write(&mut self, p: u32, v: u16) {
        let off = p.wrapping_sub(BASE) & 0x7FE;
        self.regs[(off / 2) as usize] = v;
        if off >= 0x760 {
            if off < 0x7B0 {
                let (c, r) = ((off - 0x760) / 0x28, (off - 0x760) % 0x28);
                if r < 4 {
                    let core = &mut self.cores[c as usize];
                    let side = (r / 2) as usize;
                    core.mvol[side] = v;
                    core.mvolx[side] = fixed_volume(v, core.mvolx[side]);
                }
            } else if off == 0x7C2 {
                self.irqinfo = v;
            }
            return;
        }
        let c = (off >> 10) as usize & 1;
        let r = off & 0x3FF;
        let watch = self.watch();
        let core = &mut self.cores[c];
        match r {
            0x000..0x180 => {
                let voice = &mut core.voices[(r >> 4) as usize];
                match (r >> 1) & 7 {
                    k @ (0 | 1) => {
                        let side = k as usize;
                        voice.vol[side] = v;
                        voice.volx[side] = fixed_volume(v, voice.volx[side]);
                    }
                    2 => voice.pitch = v,
                    3 => voice.adsr1 = v,
                    4 => voice.adsr2 = v,
                    5 => voice.level = i32::from(v & 0x7FFF),
                    _ => {}
                }
            }
            0x1C0..0x2E0 => {
                let (n, k) = ((r - 0x1C0) / 0xC, (r - 0x1C0) % 0xC);
                let voice = &mut core.voices[n as usize];
                match k {
                    0 => set_hi(&mut voice.ssa, v),
                    2 => set_lo(&mut voice.ssa, v),
                    4 => set_hi(&mut voice.lsax, v),
                    6 => set_lo(&mut voice.lsax, v),
                    8 => set_hi(&mut voice.nax, v),
                    0xA => set_lo(&mut voice.nax, v),
                    _ => {}
                }
            }
            0x188 => core.vmix[0] = (core.vmix[0] & 0xFF_0000) | u32::from(v),
            0x18A => core.vmix[0] = (core.vmix[0] & 0xFFFF) | (u32::from(v & 0xFF) << 16),
            0x190 => core.vmix[1] = (core.vmix[1] & 0xFF_0000) | u32::from(v),
            0x192 => core.vmix[1] = (core.vmix[1] & 0xFFFF) | (u32::from(v & 0xFF) << 16),
            0x19A => {
                core.attr = v;
                if v & 0x40 == 0 {
                    self.irqinfo &= !(4 << c);
                }
            }
            0x19C => set_hi(&mut core.irqa, v),
            0x19E => set_lo(&mut core.irqa, v),
            0x1A0 | 0x1A2 => {
                let (bits, first) = if r == 0x1A0 { (v, 0) } else { (v & 0xFF, 16) };
                let mut irq = 0;
                for i in 0..if first == 0 { 16 } else { 8 } {
                    if bits & (1 << i) != 0 {
                        irq |= core.voices[first + i].key_on(&self.ram, &watch);
                        core.endx &= !(1 << (first + i));
                    }
                }
                self.raise(irq);
            }
            0x1A4 | 0x1A6 => {
                let (bits, first) = if r == 0x1A4 { (v, 0) } else { (v & 0xFF, 16) };
                for i in 0..if first == 0 { 16 } else { 8 } {
                    let voice = &mut core.voices[first + i];
                    if bits & (1 << i) != 0 && voice.phase != Phase::Off {
                        voice.phase = Phase::Release;
                        voice.env_counter = 0;
                    }
                }
            }
            0x1A8 => set_hi(&mut core.tsa, v),
            0x1AA => set_lo(&mut core.tsa, v),
            0x1AC => {
                let a = core.tsa;
                self.ram[a as usize] = v;
                core.tsa = (a + 1) & RAM_MASK;
                self.raise(hit(&watch, a, 1));
            }
            0x1B0 => {
                core.admas = v;
                if !self.adma_on(c) {
                    self.cores[c].adma.clear();
                }
            }
            0x340 | 0x342 => core.endx = 0,
            _ => {}
        }
    }

    fn adma_on(&self, c: usize) -> bool {
        self.cores[c].admas & (1 << c) != 0
    }

    /// Copia palavras de 32 bits para a RAM de som a partir de TSA.
    fn dma_write(&mut self, c: usize, words: &[u32]) {
        let watch = self.watch();
        let start = self.cores[c].tsa;
        let mut a = start;
        for w in words {
            self.ram[a as usize] = *w as u16;
            self.ram[((a + 1) & RAM_MASK) as usize] = (*w >> 16) as u16;
            a = (a + 2) & RAM_MASK;
        }
        self.cores[c].tsa = a;
        self.raise(hit(&watch, start, 2 * words.len() as u32));
    }

    /// Lê palavras de 32 bits da RAM de som a partir de TSA.
    fn dma_read(&mut self, c: usize, n: u32) -> Vec<u32> {
        let mut a = self.cores[c].tsa;
        let out = (0..n)
            .map(|_| {
                let lo = u32::from(self.ram[a as usize]);
                let hi = u32::from(self.ram[((a + 1) & RAM_MASK) as usize]);
                a = (a + 2) & RAM_MASK;
                lo | (hi << 16)
            })
            .collect();
        self.cores[c].tsa = a;
        out
    }

    /// Recebe um bloco de ADMA: 256 amostras do lado esquerdo e depois 256 do direito.
    fn adma_push(&mut self, c: usize, words: &[u32]) {
        let mut half = [0i16; 2 * ADMA_SAMPLES];
        for (i, w) in words.iter().take(ADMA_SAMPLES).enumerate() {
            half[2 * i] = *w as i16;
            half[2 * i + 1] = (*w >> 16) as i16;
        }
        // Também fica no buffer de entrada da RAM, onde a IRQ de alguns jogos vigia.
        let watch = self.watch();
        let core = &mut self.cores[c];
        let base = 0x2000 + 0x400 * c as u32 + 0x100 * core.adma_half;
        core.adma_half ^= 1;
        for i in 0..ADMA_SAMPLES {
            let (l, r) = (half[i], half[ADMA_SAMPLES + i]);
            self.ram[base as usize + i] = l as u16;
            self.ram[base as usize + 0x200 + i] = r as u16;
            core.adma.push_back([l, r]);
        }
        self.adma_blocks[c] += 1;
        self.raise(hit(&watch, base, 0x100) | hit(&watch, base + 0x200, 0x100));
    }

    fn adma_wants(&self, c: usize) -> bool {
        self.adma_on(c)
            && self.cores[c].adma.len() < ADMA_SAMPLES
            && self.cores[c].dma.is_some_and(|j| j.adma)
    }

    /// Gera uma amostra estéreo.
    fn step(&mut self) {
        let watch = self.watch();
        let mut irq = 0;
        let mut acc = [0i32; 2];
        for c in 0..2 {
            let core = &mut self.cores[c];
            let mut mix = if c == 1 { acc } else { [0; 2] };
            for (i, v) in core.voices.iter_mut().enumerate() {
                let (s, hit, end) = v.sample(&self.ram, &watch);
                irq |= hit;
                if end {
                    core.endx |= 1 << i;
                }
                for side in 0..2 {
                    if core.vmix[side] & (1 << i) != 0 {
                        mix[side] += (s * v.volx[side]) >> 15;
                    }
                }
            }
            if core.admas & (1 << c) != 0
                && let Some([l, r]) = core.adma.pop_front()
            {
                mix[0] += i32::from(l);
                mix[1] += i32::from(r);
            }
            for side in 0..2 {
                acc[side] = (mix[side] * core.mvolx[side]) >> 15;
            }
        }
        self.raise(irq);
        if self.out.len() >= MAX_OUT {
            self.out.pop_front();
        }
        self.out.push_back(acc.map(|s| s.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16));
    }
}

impl Bus {
    /// O IOP disparou o DMA do SPU2 (canal 4 para o núcleo 0, 7 para o núcleo 1).
    pub(crate) fn spu2_dma_start(&mut self, ch: usize) {
        let core = usize::from(ch == DMA_CHANNEL[1]);
        let c = self.hw.iop_dma.chans[ch];
        let words = (c.bcr & 0xFFFF) * (c.bcr >> 16).max(1);
        let to_spu = c.chcr & 1 != 0;
        if to_spu && self.hw.spu2.adma_on(core) {
            self.hw.spu2.cores[core].dma = Some(Job {
                madr: c.madr,
                words,
                adma: true,
                delay: 0,
            });
            // Os dois meios buffers começam cheios.
            while self.hw.spu2.cores[core].adma.len() < 2 * ADMA_SAMPLES && self.spu2_feed_adma(core) {}
            return;
        }
        if to_spu {
            let data: Vec<u32> = (0..words).map(|i| self.iop_ram32(c.madr + 4 * i)).collect();
            self.hw.spu2.dma_write(core, &data);
        } else {
            let data = self.hw.spu2.dma_read(core, words);
            for (i, w) in data.into_iter().enumerate() {
                self.set_iop_ram32(c.madr + 4 * i as u32, w);
            }
        }
        self.hw.iop_dma.chans[ch].madr = c.madr + 4 * words;
        self.hw.spu2.cores[core].dma = Some(Job {
            madr: c.madr + 4 * words,
            words: 0,
            adma: false,
            delay: u64::from(words).max(64),
        });
        if std::mem::take(&mut self.hw.spu2.irq) {
            self.hw.i_stat |= 1 << IOP_SPU2;
        }
    }

    /// Entrega o próximo bloco de ADMA do núcleo. `false` se não havia transferência.
    fn spu2_feed_adma(&mut self, core: usize) -> bool {
        let Some(job) = self.hw.spu2.cores[core].dma.filter(|j| j.adma) else {
            return false;
        };
        let n = job.words.min(ADMA_WORDS);
        let data: Vec<u32> = (0..n).map(|i| self.iop_ram32(job.madr + 4 * i)).collect();
        self.hw.spu2.adma_push(core, &data);
        let ch = DMA_CHANNEL[core];
        let left = job.words - n;
        self.hw.iop_dma.chans[ch].madr = job.madr + 4 * n;
        if left == 0 {
            self.hw.spu2.cores[core].dma = None;
            self.iop_dma_finish(ch);
        } else {
            self.hw.spu2.cores[core].dma = Some(Job {
                madr: job.madr + 4 * n,
                words: left,
                ..job
            });
        }
        true
    }

    /// Avança o SPU2 `iop` ciclos do IOP.
    pub(crate) fn spu2_tick(&mut self, iop: u64) {
        for core in 0..2 {
            if let Some(j) = &mut self.hw.spu2.cores[core].dma
                && !j.adma
            {
                j.delay = j.delay.saturating_sub(iop);
                if j.delay == 0 {
                    self.hw.spu2.cores[core].dma = None;
                    self.iop_dma_finish(DMA_CHANNEL[core]);
                }
            }
        }
        self.hw.spu2.frac += iop;
        while self.hw.spu2.frac >= IOP_CYCLES_PER_SAMPLE {
            self.hw.spu2.frac -= IOP_CYCLES_PER_SAMPLE;
            for core in 0..2 {
                if self.hw.spu2.adma_wants(core) {
                    self.spu2_feed_adma(core);
                }
            }
            self.hw.spu2.step();
            if std::mem::take(&mut self.hw.spu2.irq) {
                self.hw.i_stat |= 1 << IOP_SPU2;
            }
        }
        let s = &mut self.hw.spu2;
        if std::mem::take(&mut s.irq) {
            self.hw.i_stat |= 1 << IOP_SPU2;
        }
    }

    /// Lê um registrador do SPU2 (acessos de 32 bits viram dois de 16).
    pub(crate) fn spu2_read(&mut self, p: u32, width: usize) -> u32 {
        let lo = u32::from(self.hw.spu2.read(p));
        if width >= 4 {
            lo | (u32::from(self.hw.spu2.read(p + 2)) << 16)
        } else {
            lo
        }
    }

    /// Escreve um registrador do SPU2.
    pub(crate) fn spu2_write(&mut self, p: u32, v: u32, width: usize) {
        self.hw.spu2.write(p, v as u16);
        if width >= 4 {
            self.hw.spu2.write(p + 2, (v >> 16) as u16);
        }
        if std::mem::take(&mut self.hw.spu2.irq) {
            self.hw.i_stat |= 1 << IOP_SPU2;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CORE0: u32 = BASE;

    fn voice_reg(v: u32, r: u32) -> u32 {
        CORE0 + v * 0x10 + r * 2
    }

    fn voice_addr(v: u32, k: u32) -> u32 {
        CORE0 + 0x1C0 + v * 0xC + k
    }

    /// Um bloco ADPCM com todos os nibbles iguais, filtro 0.
    fn block(nib: u16, shift: u16, flags: u16) -> [u16; 8] {
        let n = nib & 0xF;
        let w = n | (n << 4) | (n << 8) | (n << 12);
        [shift | (flags << 8), w, w, w, w, w, w, w]
    }

    #[test]
    fn manual_transfer_writes_ram_through_the_data_port() {
        let mut bus = Bus::new();
        bus.iop_write16(CORE0 + 0x1A8, 0x0001);
        bus.iop_write16(CORE0 + 0x1AA, 0x2345);
        bus.iop_write16(CORE0 + 0x1AC, 0xBEEF);
        bus.iop_write16(CORE0 + 0x1AC, 0xCAFE);
        assert_eq!(bus.hw.spu2.ram[0x1_2345], 0xBEEF);
        assert_eq!(bus.hw.spu2.ram[0x1_2346], 0xCAFE);
    }

    #[test]
    fn keyed_voice_plays_adpcm_through_the_envelope_and_sets_endx() {
        let mut bus = Bus::new();
        // Um bloco que termina sem repetir: +1 << (12 - 0) = 4096 por amostra.
        let b = block(1, 0, 1);
        bus.hw.spu2.ram[0x1000..0x1008].copy_from_slice(&b);
        bus.iop_write16(voice_addr(0, 0), 0);
        bus.iop_write16(voice_addr(0, 2), 0x1000);
        bus.iop_write16(voice_reg(0, 0), 0x3FFF);
        bus.iop_write16(voice_reg(0, 1), 0x3FFF);
        bus.iop_write16(voice_reg(0, 2), 0x1000);
        bus.iop_write16(voice_reg(0, 3), 0x000F); // ataque instantâneo, sustain no máximo
        bus.iop_write16(voice_reg(0, 4), 0x1FC0);
        bus.iop_write16(CORE0 + 0x188, 1);
        bus.iop_write16(CORE0 + 0x190, 1);
        bus.iop_write16(BASE + 0x788, 0x3FFF);
        bus.iop_write16(BASE + 0x78A, 0x3FFF);
        bus.iop_write16(BASE + 0x760, 0x3FFF);
        bus.iop_write16(BASE + 0x762, 0x3FFF);
        bus.iop_write16(CORE0 + 0x1A0, 1);
        bus.spu2_tick(IOP_CYCLES_PER_SAMPLE * 40);
        let out: Vec<_> = bus.hw.spu2.out.drain(..).collect();
        assert_eq!(out.len(), 40);
        assert!(out.iter().any(|s| s[0] > 1000 && s[0] == s[1]), "{out:?}");
        assert_eq!(bus.iop_read16(CORE0 + 0x340) & 1, 1);
        assert_eq!(*out.last().unwrap(), [0, 0]);
    }

    #[test]
    fn adma_is_paced_at_one_block_per_256_samples_and_then_interrupts() {
        let mut bus = Bus::new();
        bus.iop_write16(CORE0 + 0x1B0, 1);
        bus.iop_write16(BASE + 0x760, 0x3FFF);
        bus.iop_write16(BASE + 0x762, 0x3FFF);
        bus.iop_write16(BASE + 0x788, 0x3FFF);
        bus.iop_write16(BASE + 0x78A, 0x3FFF);
        for i in 0..1024 {
            bus.set_iop_ram32(0x10_0000 + 4 * i, 0x0100_0100);
        }
        // 4 blocos de 1 KiB: 16 palavras x 64
        bus.iop_write32(0x1F80_10F4, 1 << 20 | 1 << 23);
        bus.iop_write32(0x1F80_10C0, 0x10_0000);
        bus.iop_write32(0x1F80_10C4, 64 << 16 | 16);
        bus.iop_write32(0x1F80_10C8, 0x0100_0201);
        // Dois blocos entram de imediato.
        assert_eq!(bus.hw.spu2.adma_blocks[0], 2);
        assert_ne!(bus.hw.iop_dma.chans[4].chcr & (1 << 24), 0);
        bus.spu2_tick(IOP_CYCLES_PER_SAMPLE * 300);
        assert_eq!(bus.hw.spu2.adma_blocks[0], 3);
        assert_ne!(bus.hw.iop_dma.chans[4].chcr & (1 << 24), 0);
        bus.spu2_tick(IOP_CYCLES_PER_SAMPLE * 300);
        assert_eq!(bus.hw.spu2.adma_blocks[0], 4);
        assert_eq!(bus.hw.iop_dma.chans[4].chcr & (1 << 24), 0);
        assert_eq!(bus.hw.iop_dma.chans[4].madr, 0x10_1000);
        assert_ne!(bus.hw.i_stat & (1 << 3), 0);
        let out: Vec<_> = bus.hw.spu2.out.drain(..).collect();
        assert!(out.iter().all(|s| s[0] != 0), "PCM tocou");
    }

    #[test]
    fn irq_fires_when_a_dma_writes_over_irqa() {
        let mut bus = Bus::new();
        bus.iop_write16(CORE0 + 0x19C, 0);
        bus.iop_write16(CORE0 + 0x19E, 0x5004);
        bus.iop_write16(CORE0 + 0x19A, 0x8040);
        bus.iop_write16(CORE0 + 0x1A8, 0);
        bus.iop_write16(CORE0 + 0x1AA, 0x5000);
        bus.iop_write32(0x1F80_10C0, 0x10_0000);
        bus.iop_write32(0x1F80_10C4, 1 << 16 | 16);
        bus.iop_write32(0x1F80_10C8, 0x0100_0201);
        assert_ne!(bus.hw.i_stat & (1 << IOP_SPU2), 0);
        assert_eq!(bus.iop_read16(BASE + 0x7C2) & 4, 4);
    }
}

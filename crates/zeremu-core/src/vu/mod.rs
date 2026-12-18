//! Interpretador do micromodo do VU (usado pelo VU1).
//!
//! Cada instrução tem 64 bits: a metade de cima (FMAC: soma, multiplicação, ...) e a de baixo
//! (inteiros, memória, desvios, divisor, EFU, XGKICK). Um resultado VF fica pronto 4 ciclos depois;
//! quem o lê antes trava até lá (o relógio avança, o valor já sai certo). O que não trava o pipeline tem latência: Q (DIV,
//! SQRT, RSQRT) e P (EFU) só mudam depois de N ciclos, e as instruções FC*/FM*/FS* enxergam os
//! flags de 4 ciclos atrás. Microprogramas otimizados contam com isso (lêem o Q do vértice
//! anterior enquanto o divisor calcula o do próximo).
//! Dentro da mesma instrução, a parte de baixo lê os registradores antes da escrita da de cima.

use crate::gs::Gs;

#[cfg(test)]
mod tests;

/// Ciclos até um resultado da metade de cima aparecer nos flags lidos por FC*/FM*/FS*.
const FLAG_LATENCY: u64 = 4;

/// Ciclos até um registrador VF escrito poder ser lido sem travar.
const VF_LATENCY: u64 = 4;

/// Limite de instruções por chamada de microprograma, contra laços infinitos.
const MAX_STEPS: u64 = 4_000_000;

/// Como o resultado da metade de cima é gravado.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum Kind {
    /// Registrador destino, atualizando os flags MAC/status.
    Fd,
    /// Acumulador, atualizando os flags.
    Acc,
    /// Registrador destino sem flags (MAX, MINI, ITOF, FTOI, ABS).
    Plain,
}

/// Máscara dos campos xyzw no formato do VU (bit 3 = x ... bit 0 = w).
type Dest = u32;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Vu {
    pub vf: [[f32; 4]; 32],
    pub vi: [u16; 16],
    pub acc: [f32; 4],
    pub i: f32,
    pub q: f32,
    pub p: f32,
    r: u32,
    mac: u32,
    status: u32,
    clip: u32,
    /// Flags (MAC, status, clip) como as instruções FC*/FM*/FS* os enxergam.
    seen: [u32; 3],
    /// Flags a publicar: (ciclo em que ficam visíveis, MAC, status, clip).
    flag_queue: std::collections::VecDeque<(u64, [u32; 3])>,
    /// Resultado do divisor / da EFU ainda em cálculo: (ciclo em que fica pronto, valor).
    q_pending: Option<(u64, f32)>,
    p_pending: Option<(u64, f32)>,
    /// Ciclos executados (uma instrução por ciclo, mais as travas).
    cycle: u64,
    /// Ciclo em que cada campo de cada VF fica pronto para leitura.
    vf_ready: [[u64; 4]; 32],
    pub pc: u32,
    /// Tamanho da memória de código e de dados (16 KiB no VU1, 4 KiB no VU0).
    code_mask: u32,
    data_mask: u32,
    /// Estatísticas
    pub steps: u64,
    pub kicks: u64,
    pub runs: u64,
    /// Microprograma em andamento (o VU0 pode parar num bit M e continuar depois).
    /// Fora do savestate: o VU0 só fica parado entre duas instruções do EE.
    #[serde(skip)]
    running: bool,
    /// Desvio já decidido, a tomar depois do delay slot.
    #[serde(skip)]
    branch: Option<u32>,
    /// A instrução anterior tinha o bit E: a próxima (delay slot) é a última.
    #[serde(skip)]
    ending: bool,
    /// Ciclo do EE até onde o VU0 já acompanhou (ele roda em paralelo ao EE).
    #[serde(skip)]
    ee_mark: u64,
}

impl Default for Vu {
    fn default() -> Self {
        Self::new(0x4000, 0x4000)
    }
}

/// Memórias e saídas que o VU enxerga numa execução.
pub struct VuIo<'a> {
    pub code: &'a [u8],
    pub data: &'a mut [u8],
    pub gs: Option<&'a mut Gs>,
    pub top: u32,
    pub itop: u32,
}

/// Força os valores especiais (infinito/NaN) para o maior finito, como o VU faz.
#[inline]
fn fix(x: f32) -> f32 {
    if x.is_finite() {
        x
    } else if x.is_nan() {
        if x.is_sign_negative() {
            -f32::MAX
        } else {
            f32::MAX
        }
    } else {
        f32::MAX.copysign(x)
    }
}

#[inline]
fn has(dest: Dest, k: usize) -> bool {
    dest & (8 >> k) != 0
}

#[inline]
fn simm11(v: u32) -> i32 {
    ((v & 0x7FF) << 21) as i32 >> 21
}

impl Vu {
    pub fn new(code_size: u32, data_size: u32) -> Self {
        let mut vf = [[0.0; 4]; 32];
        vf[0] = [0.0, 0.0, 0.0, 1.0];
        Self {
            vf,
            vi: [0; 16],
            acc: [0.0; 4],
            i: 0.0,
            q: 0.0,
            p: 0.0,
            r: 0x3F80_0001,
            mac: 0,
            status: 0,
            clip: 0,
            seen: [0; 3],
            flag_queue: std::collections::VecDeque::new(),
            q_pending: None,
            p_pending: None,
            cycle: 0,
            vf_ready: [[0; 4]; 32],
            pc: 0,
            code_mask: code_size - 1,
            data_mask: data_size - 1,
            steps: 0,
            kicks: 0,
            runs: 0,
            running: false,
            branch: None,
            ending: false,
            ee_mark: 0,
        }
    }

    // ---------- acesso pelo EE (modo macro do VU0) ----------

    /// Registrador VF como 128 bits (x nos bits baixos).
    pub fn vf_bits(&self, r: usize) -> u128 {
        self.vf[r & 31]
            .iter()
            .rev()
            .fold(0u128, |acc, x| (acc << 32) | u128::from(x.to_bits()))
    }

    pub fn set_vf_bits(&mut self, r: usize, v: u128) {
        let v = std::array::from_fn(|k| f32::from_bits((v >> (32 * k)) as u32));
        self.set_vf(r & 31, 0xF, v);
    }

    /// Registrador inteiro ou de controle (`cfc2`): 0-15 inteiros, 16+ controle.
    pub fn ctrl_read(&self, r: usize) -> u32 {
        match r {
            0..=15 => u32::from(self.vi[r]),
            16 => self.status,
            17 => self.mac,
            18 => self.clip,
            20 => self.r,
            21 => self.i.to_bits(),
            22 => self.q_pending.map_or(self.q, |(_, v)| v).to_bits(),
            23 => self.p_pending.map_or(self.p, |(_, v)| v).to_bits(),
            26 => self.pc / 8,
            _ => 0,
        }
    }

    /// Escreve um registrador inteiro ou de controle (`ctc2`).
    pub fn ctrl_write(&mut self, r: usize, v: u32) {
        match r {
            0..=15 => self.set_vi(r, v as u16),
            16 => {
                self.status = (self.status & 0x3F) | (v & 0xFC0);
                self.seen[1] = self.status;
            }
            18 => {
                self.clip = v & 0xFF_FFFF;
                self.seen[2] = self.clip;
            }
            20 => self.r = (v & 0x7F_FFFF) | 0x3F80_0000,
            21 => self.i = f32::from_bits(v),
            22 => {
                self.q = f32::from_bits(v);
                self.q_pending = None;
            }
            _ => {}
        }
    }

    /// Executa uma instrução macro do VU0 (os 25 bits baixos de um COP2 com CO=1).
    /// Devolve o endereço de um VCALLMS/VCALLMSR.
    pub fn macro_op(&mut self, ins: u32, io: &mut VuIo) -> Option<u32> {
        let funct = ins & 0x3F;
        let ext = (funct & 3) | (((ins >> 6) & 0x1F) << 2);
        match funct {
            0x30..=0x35 => self.lower_op(ins, io),
            0x38 => return Some(((ins >> 6) & 0x7FFF) * 8),
            0x39 => return Some(u32::from(self.vi[15]) * 8),
            0x3C..=0x3F if ext >= 0x30 => self.lower_op(ins, io),
            _ => {
                if let Some((r, dest, v, kind)) = self.upper(ins) {
                    self.commit(r, dest, v, kind);
                }
            }
        }
        // No modo macro o EE espera cada resultado (latências não aparecem).
        self.settle();
        None
    }

    // ---------- memória de dados ----------

    fn qaddr(&self, a: u32) -> usize {
        ((a * 16) & self.data_mask) as usize
    }

    fn load(&self, io: &VuIo, a: u32) -> [f32; 4] {
        let o = self.qaddr(a);
        std::array::from_fn(|k| {
            let b = o + k * 4;
            f32::from_bits(u32::from_le_bytes([
                io.data[b],
                io.data[b + 1],
                io.data[b + 2],
                io.data[b + 3],
            ]))
        })
    }

    fn load_word(&self, io: &VuIo, a: u32, k: usize) -> u32 {
        let b = self.qaddr(a) + k * 4;
        u32::from_le_bytes([io.data[b], io.data[b + 1], io.data[b + 2], io.data[b + 3]])
    }

    fn store_word(&self, io: &mut VuIo, a: u32, k: usize, v: u32) {
        let b = self.qaddr(a) + k * 4;
        io.data[b..b + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn set_vf(&mut self, r: usize, dest: Dest, v: [f32; 4]) {
        if r == 0 {
            return;
        }
        for (k, x) in v.iter().enumerate() {
            if has(dest, k) {
                self.vf[r][k] = *x;
                self.vf_ready[r][k] = self.cycle + VF_LATENCY;
            }
        }
    }

    /// Trava até os campos lidos pela instrução estarem prontos.
    fn stall(&mut self, upper: u32, lower: u32) {
        let mut at = self.cycle;
        for (r, mask) in upper_reads(upper)
            .into_iter()
            .chain(lower_reads(upper, lower))
        {
            for (k, &ready) in self.vf_ready[r].iter().enumerate() {
                if r != 0 && has(mask, k) {
                    at = at.max(ready);
                }
            }
        }
        self.cycle = at;
    }

    fn set_vi(&mut self, r: usize, v: u16) {
        if r != 0 && r < 16 {
            self.vi[r] = v;
        }
    }

    fn update_flags(&mut self, dest: Dest, v: &[f32; 4]) {
        let mut mac = 0;
        for (k, x) in v.iter().enumerate() {
            if has(dest, k) {
                let bit = 3 - k as u32;
                if *x == 0.0 {
                    mac |= 1 << bit;
                }
                if x.is_sign_negative() && *x != 0.0 {
                    mac |= 1 << (bit + 4);
                }
            }
        }
        self.mac = mac;
        let flags = u32::from(mac & 0xF != 0) | (u32::from(mac & 0xF0 != 0) << 1);
        self.status = (self.status & !3) | flags | (flags << 6);
    }

    // ---------- execução ----------

    /// Roda um microprograma a partir de `start` (ou do PC atual) até o bit E.
    pub fn run(&mut self, start: Option<u32>, io: &mut VuIo) {
        self.start(start);
        self.resume(io, false);
    }

    /// Começa um microprograma sem executar nada ainda.
    pub fn start(&mut self, start: Option<u32>) {
        if let Some(a) = start {
            self.pc = a & self.code_mask;
        }
        self.runs += 1;
        self.settle();
        self.running = true;
        self.branch = None;
        self.ending = false;
    }

    /// Há um microprograma em andamento.
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Continua o microprograma até o bit E ou, com `stop_at_m`, até passar por uma
    /// instrução com o bit M (o ponto em que o EE faz as transferências com interlock).
    pub fn resume(&mut self, io: &mut VuIo, stop_at_m: bool) {
        self.exec(io, stop_at_m, u64::MAX);
    }

    /// Espera de uma transferência com interlock (`qmfc2.i`, `ctc2.i`...): o VU0 anda até
    /// passar pelo próximo bit M (ou terminar).
    pub fn sync_m(&mut self, io: &mut VuIo) {
        self.resume(io, true);
    }

    /// Acompanha o EE: roda o microprograma em andamento pelos ciclos que o EE andou
    /// desde a última vez (`ee_cycles` é o contador de ciclos do EE).
    pub fn follow(&mut self, io: &mut VuIo, ee_cycles: u64) {
        let delta = ee_cycles.saturating_sub(self.ee_mark);
        self.ee_mark = ee_cycles;
        if self.running && delta > 0 {
            let until = self.cycle.saturating_add(delta);
            self.exec(io, false, until);
        }
    }

    /// Executa até o bit E, até um bit M (`stop_at_m`) ou até o ciclo `until`.
    fn exec(&mut self, io: &mut VuIo, stop_at_m: bool, until: u64) {
        if !self.running {
            return;
        }
        for _ in 0..MAX_STEPS {
            if self.cycle >= until {
                return;
            }
            let pc = self.pc & self.code_mask & !7;
            let mask = self.code_mask;
            let at = |o: u32| {
                let b = (o & mask) as usize;
                u32::from_le_bytes([io.code[b], io.code[b + 1], io.code[b + 2], io.code[b + 3]])
            };
            let lower = at(pc);
            let upper = at(pc + 4);
            self.steps += 1;
            let mut next = pc.wrapping_add(8);
            if let Some(t) = self.branch.take() {
                next = t;
            }
            let taken = self.step(upper, lower, pc, io);
            if let Some(t) = taken {
                self.branch = Some(t & self.code_mask);
                // Laço de espera (`ibgtz vi1, self` com NOPs): nada muda até o EE mexer nos
                // registradores. Acompanhando o EE, pula direto para o ciclo pedido; quando
                // alguém espera o fim do programa, é o mesmo impasse que `MAX_STEPS` acabaria
                // detectando, então desiste já.
                if t & self.code_mask == pc
                    && upper & 0x7FF == 0x2FF
                    && at(pc + 8) == 0x8000_033C
                    && at(pc + 12) & 0x7FF == 0x2FF
                    && !(stop_at_m && upper & (1 << 29) != 0)
                {
                    self.pc = next & self.code_mask;
                    if until == u64::MAX {
                        self.running = false;
                        self.branch = None;
                        self.ending = false;
                    } else {
                        self.cycle = self.cycle.max(until);
                    }
                    return;
                }
            }
            self.pc = next & self.code_mask;
            if self.ending {
                self.running = false;
                self.ending = false;
                return;
            }
            if upper & (1 << 30) != 0 {
                self.ending = true;
            }
            if stop_at_m && upper & (1 << 29) != 0 {
                return;
            }
        }
        if until == u64::MAX {
            // Laço sem fim esperando algo que nunca vem: desiste.
            self.running = false;
            self.branch = None;
            self.ending = false;
        }
    }

    /// Executa uma instrução; devolve o destino se for um desvio tomado.
    fn step(&mut self, upper: u32, lower: u32, pc: u32, io: &mut VuIo) -> Option<u32> {
        self.cycle += 1;
        self.stall(upper, lower);
        self.sync();
        let before = [self.mac, self.status, self.clip];
        let r = self.step_inner(upper, lower, pc, io);
        let after = [self.mac, self.status, self.clip];
        if after != before {
            self.flag_queue
                .push_back((self.cycle + FLAG_LATENCY, after));
        }
        r
    }

    /// Termina tudo o que está em andamento (fim/início de microprograma, acesso do EE).
    fn settle(&mut self) {
        self.flag_queue.clear();
        self.vf_ready = [[0; 4]; 32];
        self.seen = [self.mac, self.status, self.clip];
        if let Some((_, v)) = self.q_pending.take() {
            self.q = v;
        }
        if let Some((_, v)) = self.p_pending.take() {
            self.p = v;
        }
    }

    /// Publica o que ficou pronto até o ciclo atual.
    fn sync(&mut self) {
        while let Some(&(at, f)) = self.flag_queue.front() {
            if at > self.cycle {
                break;
            }
            self.seen = f;
            self.flag_queue.pop_front();
        }
        if let Some((at, v)) = self.q_pending
            && at <= self.cycle
        {
            self.q = v;
            self.q_pending = None;
        }
        if let Some((at, v)) = self.p_pending
            && at <= self.cycle
        {
            self.p = v;
            self.p_pending = None;
        }
    }

    /// Nova operação no divisor: a anterior termina antes (o hardware trava até lá).
    fn start_q(&mut self, v: f32, latency: u64) {
        if let Some((at, old)) = self.q_pending.take() {
            self.q = old;
            self.cycle = self.cycle.max(at);
        }
        self.q_pending = Some((self.cycle + latency, fix(v)));
    }

    fn step_inner(&mut self, upper: u32, lower: u32, pc: u32, io: &mut VuIo) -> Option<u32> {
        let up = self.upper(upper);
        if upper & (1 << 31) != 0 {
            // A metade de baixo é uma constante para o registrador I.
            if let Some((r, dest, v, acc)) = up {
                self.commit(r, dest, v, acc);
            }
            self.i = f32::from_bits(lower);
            return None;
        }
        let target = self.lower(lower, pc, io);
        if let Some((r, dest, v, acc)) = up {
            self.commit(r, dest, v, acc);
        }
        target
    }

    fn commit(&mut self, r: usize, dest: Dest, v: [f32; 4], kind: Kind) {
        if kind == Kind::Plain {
            self.set_vf(r, dest, v);
            return;
        }
        let v = v.map(fix);
        self.update_flags(dest, &v);
        if kind == Kind::Acc {
            for (k, x) in v.iter().enumerate() {
                if has(dest, k) {
                    self.acc[k] = *x;
                }
            }
        } else {
            self.set_vf(r, dest, v);
        }
    }

    /// Calcula a parte de cima. Devolve (registrador, campos, valor, é ACC).
    fn upper(&mut self, ins: u32) -> Option<(usize, Dest, [f32; 4], Kind)> {
        let dest = (ins >> 21) & 0xF;
        let ft = ((ins >> 16) & 0x1F) as usize;
        let fs = ((ins >> 11) & 0x1F) as usize;
        let fd = ((ins >> 6) & 0x1F) as usize;
        let op = ins & 0x3F;
        let s = self.vf[fs];
        let t = self.vf[ft];
        let bc = (ins & 3) as usize;
        let tb = [t[bc]; 4];
        let qv = [self.q; 4];
        let iv = [self.i; 4];
        let acc = self.acc;
        let add = |a: [f32; 4], b: [f32; 4]| std::array::from_fn::<f32, 4, _>(|k| a[k] + b[k]);
        let sub = |a: [f32; 4], b: [f32; 4]| std::array::from_fn::<f32, 4, _>(|k| a[k] - b[k]);
        let mul = |a: [f32; 4], b: [f32; 4]| std::array::from_fn::<f32, 4, _>(|k| a[k] * b[k]);
        let max = |a: [f32; 4], b: [f32; 4]| std::array::from_fn::<f32, 4, _>(|k| a[k].max(b[k]));
        let min = |a: [f32; 4], b: [f32; 4]| std::array::from_fn::<f32, 4, _>(|k| a[k].min(b[k]));
        let madd = |b: [f32; 4]| add(acc, mul(s, b));
        let msub = |b: [f32; 4]| sub(acc, mul(s, b));
        let to_fd = |v: [f32; 4]| Some((fd, dest, v, Kind::Fd));
        match op {
            0x00..=0x03 => to_fd(add(s, tb)),
            0x04..=0x07 => to_fd(sub(s, tb)),
            0x08..=0x0B => to_fd(madd(tb)),
            0x0C..=0x0F => to_fd(msub(tb)),
            0x10..=0x13 => Some((fd, dest, max(s, tb), Kind::Plain)),
            0x14..=0x17 => Some((fd, dest, min(s, tb), Kind::Plain)),
            0x18..=0x1B => to_fd(mul(s, tb)),
            0x1C => to_fd(mul(s, qv)),
            0x1D => Some((fd, dest, max(s, iv), Kind::Plain)),
            0x1E => to_fd(mul(s, iv)),
            0x1F => Some((fd, dest, min(s, iv), Kind::Plain)),
            0x20 => to_fd(add(s, qv)),
            0x21 => to_fd(madd(qv)),
            0x22 => to_fd(add(s, iv)),
            0x23 => to_fd(madd(iv)),
            0x24 => to_fd(sub(s, qv)),
            0x25 => to_fd(msub(qv)),
            0x26 => to_fd(sub(s, iv)),
            0x27 => to_fd(msub(iv)),
            0x28 => to_fd(add(s, t)),
            0x29 => to_fd(madd(t)),
            0x2A => to_fd(mul(s, t)),
            0x2B => Some((fd, dest, max(s, t), Kind::Plain)),
            0x2C => to_fd(sub(s, t)),
            0x2D => to_fd(msub(t)),
            0x2E => to_fd([
                acc[0] - s[1] * t[2],
                acc[1] - s[2] * t[0],
                acc[2] - s[0] * t[1],
                0.0,
            ]),
            0x2F => Some((fd, dest, min(s, t), Kind::Plain)),
            0x3C..=0x3F => {
                let ext = (op & 3) | (((ins >> 6) & 0x1F) << 2);
                let to_acc = |v: [f32; 4]| Some((0, dest, v, Kind::Acc));
                match ext {
                    0x00..=0x03 => to_acc(add(s, tb)),
                    0x04..=0x07 => to_acc(sub(s, tb)),
                    0x08..=0x0B => to_acc(madd(tb)),
                    0x0C..=0x0F => to_acc(msub(tb)),
                    0x10..=0x13 => {
                        let sc = [1.0, 16.0, 4096.0, 32768.0][(ext & 3) as usize];
                        Some((
                            ft,
                            dest,
                            s.map(|x| x.to_bits() as i32 as f32 / sc),
                            Kind::Plain,
                        ))
                    }
                    0x14..=0x17 => {
                        let sc = [1.0, 16.0, 4096.0, 32768.0][(ext & 3) as usize];
                        let v = s.map(|x| f32::from_bits((x * sc) as i32 as u32));
                        Some((ft, dest, v, Kind::Plain))
                    }
                    0x18..=0x1B => to_acc(mul(s, tb)),
                    0x1C => to_acc(mul(s, qv)),
                    0x1D => Some((ft, dest, s.map(f32::abs), Kind::Plain)),
                    0x1E => to_acc(mul(s, iv)),
                    0x1F => {
                        let w = t[3].abs();
                        let mut c = 0;
                        for (k, x) in s.iter().take(3).enumerate() {
                            if *x > w {
                                c |= 1 << (k * 2);
                            }
                            if *x < -w {
                                c |= 2 << (k * 2);
                            }
                        }
                        self.clip = ((self.clip << 6) | c) & 0xFF_FFFF;
                        None
                    }
                    0x20 => to_acc(add(s, qv)),
                    0x21 => to_acc(madd(qv)),
                    0x22 => to_acc(add(s, iv)),
                    0x23 => to_acc(madd(iv)),
                    0x24 => to_acc(sub(s, qv)),
                    0x25 => to_acc(msub(qv)),
                    0x26 => to_acc(sub(s, iv)),
                    0x27 => to_acc(msub(iv)),
                    0x28 => to_acc(add(s, t)),
                    0x29 => to_acc(madd(t)),
                    0x2A => to_acc(mul(s, t)),
                    0x2C => to_acc(sub(s, t)),
                    0x2D => to_acc(msub(t)),
                    0x2E => to_acc([s[1] * t[2], s[2] * t[0], s[0] * t[1], 0.0]),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Executa a parte de baixo. Devolve o destino de um desvio tomado.
    fn lower(&mut self, ins: u32, pc: u32, io: &mut VuIo) -> Option<u32> {
        let op = ins >> 25;
        let dest = (ins >> 21) & 0xF;
        let it = ((ins >> 16) & 0x1F) as usize;
        let is = ((ins >> 11) & 0x1F) as usize;
        let regs = self.vi;
        let vi = |r: usize| u32::from(regs[r & 15]);
        let imm11 = simm11(ins);
        let rel = |imm: i32| (pc as i32 + 8 + imm * 8) as u32;
        let imm24 = ins & 0xFF_FFFF;
        let imm12 = (ins & 0x7FF) | ((ins >> 10) & 0x800);
        let imm15 = (ins & 0x7FF) | ((ins >> 10) & 0x7800);
        match op {
            0x00 => {
                let v = self.load(io, vi(is).wrapping_add(imm11 as u32));
                self.set_vf(it, dest, v);
            }
            0x01 => {
                let a = vi(it).wrapping_add(imm11 as u32);
                let v = self.vf[is];
                for (k, x) in v.iter().enumerate() {
                    if has(dest, k) {
                        self.store_word(io, a, k, x.to_bits());
                    }
                }
            }
            0x04 => {
                let a = vi(is).wrapping_add(imm11 as u32);
                if let Some(k) = (0..4).find(|&k| has(dest, k)) {
                    let v = self.load_word(io, a, k) as u16;
                    self.set_vi(it, v);
                }
            }
            0x05 => {
                let a = vi(is).wrapping_add(imm11 as u32);
                let v = vi(it);
                for k in 0..4 {
                    if has(dest, k) {
                        self.store_word(io, a, k, v);
                    }
                }
            }
            0x08 => self.set_vi(it, (vi(is) + imm15) as u16),
            0x09 => self.set_vi(it, vi(is).wrapping_sub(imm15) as u16),
            0x10 => self.vi[1] = u16::from(self.seen[2] & 0xFF_FFFF == imm24),
            0x11 => {
                self.clip = imm24;
                self.seen[2] = imm24;
            }
            0x12 => self.vi[1] = u16::from(self.seen[2] & imm24 != 0),
            0x13 => self.vi[1] = u16::from((self.seen[2] | imm24) & 0xFF_FFFF == 0xFF_FFFF),
            0x14 => self.set_vi(it, u16::from(self.seen[1] & 0xFFF == imm12)),
            0x15 => {
                self.status = (self.status & 0x3F) | (imm12 & 0xFC0);
                self.seen[1] = (self.seen[1] & 0x3F) | (imm12 & 0xFC0);
            }
            0x16 => self.set_vi(it, (self.seen[1] & imm12) as u16),
            0x17 => self.set_vi(it, ((self.seen[1] | imm12) & 0xFFF) as u16),
            0x18 => self.set_vi(it, u16::from(self.seen[0] & 0xFFFF == vi(is))),
            0x1A => self.set_vi(it, (self.seen[0] & vi(is)) as u16),
            0x1B => self.set_vi(it, ((self.seen[0] | vi(is)) & 0xFFFF) as u16),
            0x1C => self.set_vi(it, (self.seen[2] & 0xFFF) as u16),
            0x20 => return Some(rel(imm11)),
            0x21 => {
                self.set_vi(it, ((pc + 16) / 8) as u16);
                return Some(rel(imm11));
            }
            0x24 => return Some(vi(is) * 8),
            0x25 => {
                let t = vi(is) * 8;
                self.set_vi(it, ((pc + 16) / 8) as u16);
                return Some(t);
            }
            0x28 if vi(is) == vi(it) => return Some(rel(imm11)),
            0x29 if vi(is) != vi(it) => return Some(rel(imm11)),
            0x2C if (vi(is) as i16) < 0 => return Some(rel(imm11)),
            0x2D if (vi(is) as i16) > 0 => return Some(rel(imm11)),
            0x2E if (vi(is) as i16) <= 0 => return Some(rel(imm11)),
            0x2F if (vi(is) as i16) >= 0 => return Some(rel(imm11)),
            0x40 => self.lower_op(ins, io),
            _ => {}
        }
        None
    }

    fn lower_op(&mut self, ins: u32, io: &mut VuIo) {
        let dest = (ins >> 21) & 0xF;
        let it = ((ins >> 16) & 0x1F) as usize;
        let is = ((ins >> 11) & 0x1F) as usize;
        let id = ((ins >> 6) & 0x1F) as usize;
        let fsf = ((ins >> 21) & 3) as usize;
        let ftf = ((ins >> 23) & 3) as usize;
        let regs = self.vi;
        let vi = |r: usize| regs[r & 15];
        match ins & 0x3F {
            0x30 => self.set_vi(id, vi(is).wrapping_add(vi(it))),
            0x31 => self.set_vi(id, vi(is).wrapping_sub(vi(it))),
            0x32 => {
                let imm = ((((ins >> 6) & 0x1F) << 27) as i32 >> 27) as u16;
                self.set_vi(it, vi(is).wrapping_add(imm));
            }
            0x34 => self.set_vi(id, vi(is) & vi(it)),
            0x35 => self.set_vi(id, vi(is) | vi(it)),
            0x3C..=0x3F => {
                let ext = (ins & 3) | (((ins >> 6) & 0x1F) << 2);
                let (ft, fs) = (it, is);
                match ext {
                    0x30 => {
                        let v = self.vf[fs];
                        self.set_vf(ft, dest, v);
                    }
                    0x31 => {
                        let s = self.vf[fs];
                        self.set_vf(ft, dest, [s[1], s[2], s[3], s[0]]);
                    }
                    0x34 => {
                        let v = self.load(io, u32::from(vi(is)));
                        self.set_vf(it, dest, v);
                        self.set_vi(is, vi(is).wrapping_add(1));
                    }
                    0x35 => {
                        let a = u32::from(vi(it));
                        let v = self.vf[is];
                        for (k, x) in v.iter().enumerate() {
                            if has(dest, k) {
                                self.store_word(io, a, k, x.to_bits());
                            }
                        }
                        self.set_vi(it, vi(it).wrapping_add(1));
                    }
                    0x36 => {
                        let a = vi(is).wrapping_sub(1);
                        self.set_vi(is, a);
                        let v = self.load(io, u32::from(a));
                        self.set_vf(it, dest, v);
                    }
                    0x37 => {
                        let a = vi(it).wrapping_sub(1);
                        self.set_vi(it, a);
                        let v = self.vf[is];
                        for (k, x) in v.iter().enumerate() {
                            if has(dest, k) {
                                self.store_word(io, u32::from(a), k, x.to_bits());
                            }
                        }
                    }
                    0x38 => self.start_q(self.vf[fs][fsf] / self.vf[ft][ftf], 7),
                    0x39 => self.start_q(self.vf[ft][ftf].abs().sqrt(), 7),
                    0x3A => self.start_q(self.vf[fs][fsf] / self.vf[ft][ftf].abs().sqrt(), 13),
                    0x3B => {
                        // WAITQ
                        if let Some((at, v)) = self.q_pending.take() {
                            self.q = v;
                            self.cycle = self.cycle.max(at);
                        }
                    }
                    0x7B => {
                        // WAITP
                        if let Some((at, v)) = self.p_pending.take() {
                            self.p = v;
                            self.cycle = self.cycle.max(at);
                        }
                    }
                    0x3C => self.set_vi(it, self.vf[fs][fsf].to_bits() as u16),
                    0x3D => {
                        let v = f32::from_bits(i32::from(vi(is) as i16) as u32);
                        self.set_vf(ft, dest, [v; 4]);
                    }
                    0x3E => {
                        if let Some(k) = (0..4).find(|&k| has(dest, k)) {
                            let v = self.load_word(io, u32::from(vi(is)), k) as u16;
                            self.set_vi(it, v);
                        }
                    }
                    0x3F => {
                        let v = u32::from(vi(it));
                        for k in 0..4 {
                            if has(dest, k) {
                                self.store_word(io, u32::from(vi(is)), k, v);
                            }
                        }
                    }
                    0x40 | 0x41 => {
                        if ext == 0x40 {
                            let x = self.r;
                            let bit = ((x >> 4) ^ (x >> 22)) & 1;
                            self.r = ((x << 1) | bit) & 0x7F_FFFF | 0x3F80_0000;
                        }
                        let v = f32::from_bits(self.r);
                        self.set_vf(ft, dest, [v; 4]);
                    }
                    0x42 => self.r = (self.vf[fs][fsf].to_bits() & 0x7F_FFFF) | 0x3F80_0000,
                    0x43 => {
                        self.r = ((self.r ^ self.vf[fs][fsf].to_bits()) & 0x7F_FFFF) | 0x3F80_0000
                    }
                    0x64 => {
                        let p = self.p;
                        self.set_vf(ft, dest, [p; 4]);
                    }
                    0x68 => self.set_vi(it, io.top as u16),
                    0x69 => self.set_vi(it, io.itop as u16),
                    0x6C => self.xgkick(u32::from(vi(is)), io),
                    0x70..=0x7E => self.efu(ext, fs, fsf),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn efu(&mut self, ext: u32, fs: usize, fsf: usize) {
        let s = self.vf[fs];
        let x = s[fsf];
        let sq = s[0] * s[0] + s[1] * s[1] + s[2] * s[2];
        let latency = match ext {
            0x70 => 11,
            0x71 | 0x72 | 0x79 => 18,
            0x73 => 24,
            0x74 | 0x75 | 0x7D => 54,
            0x76 | 0x78 | 0x7A => 12,
            0x7C => 29,
            0x7E => 44,
            _ => return,
        };
        let v = fix(match ext {
            0x70 => sq,
            0x71 => 1.0 / sq,
            0x72 => sq.sqrt(),
            0x73 => 1.0 / sq.sqrt(),
            0x74 => s[1].atan2(s[0]),
            0x75 => s[2].atan2(s[0]),
            0x76 => s[0] + s[1] + s[2] + s[3],
            0x78 => x.abs().sqrt(),
            0x79 => 1.0 / x.abs().sqrt(),
            0x7A => 1.0 / x,
            0x7C => x.sin(),
            0x7D => x.atan(),
            0x7E => (-x).exp(),
            _ => return,
        });
        // A EFU também só aceita uma operação por vez.
        if let Some((at, old)) = self.p_pending.take() {
            self.p = old;
            self.cycle = self.cycle.max(at);
        }
        self.p_pending = Some((self.cycle + latency, v));
    }

    /// Manda ao GS (PATH1) os pacotes GIF a partir de `addr` até o que tem EOP.
    fn xgkick(&mut self, addr: u32, io: &mut VuIo) {
        self.kicks += 1;
        let Some(gs) = io.gs.as_deref_mut() else {
            return;
        };
        let words = (self.data_mask as usize + 1) / 16;
        for a in (addr as usize..).take(words) {
            let o = (a * 16) & self.data_mask as usize;
            let q = u128::from_le_bytes(io.data[o..o + 16].try_into().unwrap_or([0; 16]));
            gs.gif_write(0, q);
            if gs.paths[0].idle() && gs.paths[0].eop {
                break;
            }
        }
        gs.paths[0].eop = false;
    }
}

/// Registradores VF (e campos) que a metade de cima lê: até dois pares (registrador, campos).
fn upper_reads(ins: u32) -> [(usize, Dest); 2] {
    let dest = (ins >> 21) & 0xF;
    let ft = ((ins >> 16) & 0x1F) as usize;
    let fs = ((ins >> 11) & 0x1F) as usize;
    let bc = 8 >> (ins & 3);
    let op = ins & 0x3F;
    let none = (0, 0);
    match op {
        0x00..=0x1B => [(fs, dest), (ft, bc)],
        0x1C..=0x27 => [(fs, dest), none],
        0x28..=0x2F => [(fs, dest), (ft, dest)],
        0x3C..=0x3F => {
            let ext = (op & 3) | (((ins >> 6) & 0x1F) << 2);
            match ext {
                0x00..=0x0F | 0x18..=0x1B => [(fs, dest), (ft, bc)],
                0x1F => [(fs, 0xE), (ft, 0x1)],
                0x10..=0x17 | 0x1C..=0x27 => [(fs, dest), none],
                0x28..=0x2D => [(fs, dest), (ft, dest)],
                0x2E => [(fs, 0xE), (ft, 0xE)],
                _ => [none, none],
            }
        }
        _ => [none, none],
    }
}

/// Registradores VF que a metade de baixo lê (nada quando ela é uma constante para I).
fn lower_reads(upper: u32, ins: u32) -> [(usize, Dest); 2] {
    let none = (0, 0);
    if upper & (1 << 31) != 0 {
        return [none, none];
    }
    let dest = (ins >> 21) & 0xF;
    let ft = ((ins >> 16) & 0x1F) as usize;
    let fs = ((ins >> 11) & 0x1F) as usize;
    let fsf = 8 >> ((ins >> 21) & 3);
    let ftf = 8 >> ((ins >> 23) & 3);
    match ins >> 25 {
        0x01 => [(fs, dest), none],
        0x40 if ins & 0x3C == 0x3C => match (ins & 3) | (((ins >> 6) & 0x1F) << 2) {
            0x30 | 0x35 | 0x37 => [(fs, dest), none],
            0x31 => [(fs, 0xF), none],
            0x38 | 0x3A => [(fs, fsf), (ft, ftf)],
            0x39 => [(ft, ftf), none],
            0x3C | 0x42 | 0x43 | 0x78..=0x7E => [(fs, fsf), none],
            0x70..=0x76 => [(fs, 0xF), none],
            _ => [none, none],
        },
        _ => [none, none],
    }
}

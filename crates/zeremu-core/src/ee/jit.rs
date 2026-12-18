//! Recompilador dinâmico do EE com Cranelift.
//!
//! Cada bloco vai do PC de entrada até o slot de atraso do primeiro desvio (ou até
//! [`MAX_BLOCK`] instruções, ou depois de uma instrução do COP0). As instruções inteiras
//! comuns viram código nativo; o resto chama [`Cpu::step`], então o resultado é sempre o
//! mesmo do interpretador. O estado vive na própria [`Cpu`]: o código lê e grava os campos
//! dela por deslocamento, sem cópias.
//!
//! Escritas na RAM sobre código compilado (marcadas em linhas de 128 bytes pelo [`Bus`])
//! descartam os blocos afetados antes do próximo bloco; uma escrita na TLB descarta todos.

#![allow(
    unsafe_code,
    reason = "chamar código gerado em tempo de execução exige unsafe"
)]

use super::{COP0_CAUSE, COP0_COMPARE, COP0_COUNT, Cpu, Trap};
use crate::bus::{Bus, CODE_LINE_SHIFT};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, SigRef, Signature, Value, types};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::Module;
use std::collections::HashMap;
use std::mem::offset_of;

/// Maior bloco, em instruções.
const MAX_BLOCK: u32 = 64;
/// Depois de tantas compilações o módulo inteiro é refeito (o Cranelift não libera blocos
/// soltos, então os descartados só voltam à memória assim).
const MAX_COMPILED: u32 = 60_000;

type BlockFn = extern "C" fn(*mut Cpu, *mut Bus, *mut Option<Trap>) -> u32;

struct Entry {
    f: BlockFn,
    /// Linhas de RAM cobertas (vazio para a BIOS).
    lines: std::ops::RangeInclusive<u32>,
}

/// Cache de blocos compilados do EE.
pub struct Jit {
    module: Option<JITModule>,
    fctx: FunctionBuilderContext,
    blocks: HashMap<u32, Entry>,
    /// Linha de RAM -> PCs dos blocos que a cobrem.
    by_line: HashMap<u32, Vec<u32>>,
    compiled: u32,
    tlb_generation: u32,
    /// PCs onde a compilação falhou (ficam no interpretador).
    rejected: std::collections::HashSet<u32>,
}

impl std::fmt::Debug for Jit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Jit")
            .field("blocks", &self.blocks.len())
            .field("compiled", &self.compiled)
            .finish_non_exhaustive()
    }
}

fn new_module() -> Option<JITModule> {
    let mut flags = settings::builder();
    flags.set("opt_level", "speed").ok()?;
    flags.set("is_pic", "false").ok()?;
    let isa = cranelift_native::builder()
        .ok()?
        .finish(settings::Flags::new(flags))
        .ok()?;
    Some(JITModule::new(JITBuilder::with_isa(
        isa,
        cranelift_module::default_libcall_names(),
    )))
}

impl Jit {
    /// `None` se o Cranelift não suporta esta máquina.
    #[must_use]
    pub fn new() -> Option<Self> {
        Some(Self {
            module: Some(new_module()?),
            fctx: FunctionBuilderContext::new(),
            blocks: HashMap::new(),
            by_line: HashMap::new(),
            compiled: 0,
            tlb_generation: 0,
            rejected: std::collections::HashSet::new(),
        })
    }

    /// Blocos atualmente no cache.
    #[must_use]
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    /// Não há blocos compilados.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    fn flush(&mut self, bus: &mut Bus) {
        self.blocks.clear();
        self.by_line.clear();
        self.rejected.clear();
        bus.code_lines.fill(0);
        bus.dirty_lines.clear();
        if self.compiled >= MAX_COMPILED {
            self.compiled = 0;
            if let Some(old) = self.module.take() {
                // SAFETY: nenhum ponteiro para funções do módulo antigo sobrevive: `blocks`
                // acabou de ser esvaziado e nenhum bloco está rodando agora.
                unsafe { old.free_memory() };
            }
            self.module = new_module();
        }
    }

    fn invalidate(&mut self, bus: &mut Bus) {
        for line in std::mem::take(&mut bus.dirty_lines) {
            let Some(pcs) = self.by_line.remove(&line) else {
                continue;
            };
            for pc in pcs {
                if let Some(e) = self.blocks.remove(&pc) {
                    for l in e.lines {
                        if l != line
                            && let Some(v) = self.by_line.get_mut(&l)
                        {
                            v.retain(|&p| p != pc);
                        }
                    }
                }
            }
        }
    }

    /// Executa um bloco a partir de `cpu.pc` (ou uma instrução, quando não dá para compilar).
    ///
    /// # Errors
    /// O mesmo [`Trap`] que [`Cpu::step`] daria, com o PC na instrução que falhou.
    pub fn run(&mut self, cpu: &mut Cpu, bus: &mut Bus) -> Result<(), Trap> {
        if bus.tlb.generation != self.tlb_generation {
            self.tlb_generation = bus.tlb.generation;
            self.flush(bus);
        }
        if !bus.dirty_lines.is_empty() {
            self.invalidate(bus);
        }
        if self.compiled >= MAX_COMPILED {
            self.flush(bus);
        }
        let pc = cpu.pc;
        if cpu.in_slot || self.module.is_none() {
            return cpu.step(bus);
        }
        let f = if let Some(e) = self.blocks.get(&pc) {
            e.f
        } else if self.rejected.contains(&pc) {
            return cpu.step(bus);
        } else if let Some(f) = self.compile(pc, bus) {
            f
        } else {
            self.rejected.insert(pc);
            return cpu.step(bus);
        };
        let count0 = cpu.cop0[COP0_COUNT];
        let mut trap = None;
        f(cpu, bus, &mut trap);
        // O interpretador liga o bit de interrupção do timer quando COUNT passa por COMPARE.
        let ran = cpu.cop0[COP0_COUNT].wrapping_sub(count0);
        if cpu.cop0[COP0_COMPARE].wrapping_sub(count0).wrapping_sub(1) < ran {
            cpu.cop0[COP0_CAUSE] |= 1 << 15;
        }
        trap.map_or(Ok(()), Err)
    }

    fn compile(&mut self, pc: u32, bus: &mut Bus) -> Option<BlockFn> {
        let first = bus.code_location(pc)?;
        // Junta as instruções do bloco, todas no mesmo tipo de memória e contíguas.
        let mut ops = Vec::new();
        loop {
            let a = pc.wrapping_add(4 * ops.len() as u32);
            let here = bus.code_location(a)?;
            let contiguous = match (first, here) {
                (Some(o0), Some(o)) => o == o0 + 4 * ops.len(),
                (None, None) => true,
                _ => false,
            };
            if !contiguous {
                break;
            }
            let op = bus.read32(a);
            ops.push(op);
            let n = ops.len() as u32;
            if is_branch(op) {
                // O slot também entra no bloco.
                let s = a.wrapping_add(4);
                match (first, bus.code_location(s)) {
                    (Some(o0), Some(Some(o))) if o == o0 + 4 * ops.len() => {}
                    (None, Some(None)) => {}
                    _ => {
                        ops.pop();
                        break;
                    }
                }
                ops.push(bus.read32(s));
                break;
            }
            if ends_block(op) || n >= MAX_BLOCK {
                break;
            }
        }
        if ops.is_empty() {
            return None;
        }
        let module = self.module.as_mut()?;
        let f = build(module, &mut self.fctx, pc, &ops)?;
        self.compiled += 1;
        let lines = match first {
            Some(o0) => {
                let last = o0 + 4 * ops.len() - 1;
                for line in (o0 >> CODE_LINE_SHIFT)..=(last >> CODE_LINE_SHIFT) {
                    bus.mark_code(line << CODE_LINE_SHIFT);
                    self.by_line.entry(line as u32).or_default().push(pc);
                }
                (o0 >> CODE_LINE_SHIFT) as u32..=(last >> CODE_LINE_SHIFT) as u32
            }
            #[allow(
                clippy::reversed_empty_ranges,
                reason = "faixa vazia de propósito: a BIOS não tem linhas"
            )]
            None => 1..=0,
        };
        self.blocks.insert(pc, Entry { f, lines });
        Some(f)
    }
}

// ---- classificação ----

fn opcode(op: u32) -> u32 {
    op >> 26
}
fn rs(op: u32) -> usize {
    ((op >> 21) & 31) as usize
}
fn rt(op: u32) -> usize {
    ((op >> 16) & 31) as usize
}
fn rd(op: u32) -> usize {
    ((op >> 11) & 31) as usize
}
fn sa(op: u32) -> i64 {
    i64::from((op >> 6) & 31)
}
fn simm(op: u32) -> i64 {
    i64::from(op as u16 as i16)
}
fn imm(op: u32) -> i64 {
    i64::from(op & 0xFFFF)
}

/// Instrução com slot de atraso.
fn is_branch(op: u32) -> bool {
    match opcode(op) {
        0x00 => matches!(op & 63, 0x08 | 0x09),
        0x01 => matches!(rt(op), 0x00..=0x03 | 0x10..=0x13),
        0x02..=0x07 | 0x14..=0x17 => true,
        0x10..=0x12 => rs(op) == 0x08,
        _ => false,
    }
}

/// Desvio que o JIT sabe gerar sozinho (os do coprocessador vão pelo interpretador).
fn is_inline_branch(op: u32) -> bool {
    match opcode(op) {
        0x00 => matches!(op & 63, 0x08 | 0x09),
        0x01 => matches!(rt(op), 0x00..=0x03 | 0x10 | 0x11),
        0x02..=0x07 | 0x14..=0x17 => true,
        _ => false,
    }
}

/// Instruções que encerram o bloco depois de rodarem (podem mudar o modo da CPU ou
/// habilitar interrupções).
fn ends_block(op: u32) -> bool {
    match opcode(op) {
        0x00 => matches!(op & 63, 0x0C | 0x0D),
        0x10 => true,
        _ => false,
    }
}

/// Instrução comum que o JIT gera sem chamar o interpretador.
fn is_inline(op: u32) -> bool {
    match opcode(op) {
        0x00 => matches!(
            op & 63,
            0x00 | 0x02
                | 0x03
                | 0x04
                | 0x06
                | 0x07
                | 0x0A
                | 0x0B
                | 0x0F
                | 0x10..=0x14
                | 0x16..=0x19
                | 0x21
                | 0x23..=0x27
                | 0x2A..=0x2F
                | 0x38
                | 0x3A..=0x3C
                | 0x3E
                | 0x3F
        ),
        0x09..=0x0F
        | 0x19
        | 0x1E
        | 0x1F
        | 0x20
        | 0x21
        | 0x23..=0x25
        | 0x27..=0x29
        | 0x2B
        | 0x2F
        | 0x33
        | 0x37
        | 0x3F => true,
        _ => false,
    }
}

// ---- auxiliares chamados pelo código gerado ----

extern "C" fn h_step(cpu: *mut Cpu, bus: *mut Bus, trap: *mut Option<Trap>) -> u32 {
    // SAFETY: os três ponteiros vêm das referências exclusivas que `Jit::run` passou ao
    // bloco, que não as usa enquanto o auxiliar roda.
    let (cpu, bus, trap) = unsafe { (&mut *cpu, &mut *bus, &mut *trap) };
    match cpu.step(bus) {
        Ok(()) => 0,
        Err(t) => {
            *trap = Some(t);
            1
        }
    }
}

macro_rules! bus_access {
    ($read:ident, $write:ident, $r:ident, $w:ident, $t:ty) => {
        extern "C" fn $read(bus: *mut Bus, a: u32) -> u64 {
            // SAFETY: ponteiro exclusivo vindo de `Jit::run` (veja `h_step`).
            let bus = unsafe { &mut *bus };
            u64::from(bus.$r(a))
        }
        extern "C" fn $write(bus: *mut Bus, a: u32, v: u64) {
            // SAFETY: ponteiro exclusivo vindo de `Jit::run` (veja `h_step`).
            let bus = unsafe { &mut *bus };
            bus.$w(a, v as $t);
        }
    };
}
bus_access!(h_r8, h_w8, read8, write8, u8);
bus_access!(h_r16, h_w16, read16, write16, u16);
bus_access!(h_r32, h_w32, read32, write32, u32);
bus_access!(h_r64, h_w64, read64, write64, u64);

extern "C" fn h_lq(bus: *mut Bus, a: u32, dst: *mut u128) {
    // SAFETY: `bus` como em `h_step`; `dst` aponta para um GPR (≠ r0) da mesma `Cpu`,
    // alinhado e sem outra referência viva.
    let (bus, dst) = unsafe { (&mut *bus, &mut *dst) };
    *dst = bus.read128(a & !15);
}

extern "C" fn h_sq(bus: *mut Bus, a: u32, src: *const u128) {
    // SAFETY: como em `h_lq`, só lendo.
    let (bus, v) = unsafe { (&mut *bus, *src) };
    bus.write128(a & !15, v);
}

// ---- geração de código ----

const GPR: i32 = offset_of!(Cpu, gpr) as i32;
const PC: i32 = offset_of!(Cpu, pc) as i32;
const NEXT_PC: i32 = offset_of!(Cpu, next_pc) as i32;
const IN_SLOT: i32 = offset_of!(Cpu, in_slot) as i32;
const HI: i32 = offset_of!(Cpu, hi) as i32;
const LO: i32 = offset_of!(Cpu, lo) as i32;
const CYCLES: i32 = offset_of!(Cpu, cycles) as i32;
const COUNT: i32 = (offset_of!(Cpu, cop0) + 4 * COP0_COUNT) as i32;

struct Sigs {
    step: SigRef,
    read: SigRef,
    write: SigRef,
    quad: SigRef,
}

struct Gen<'a, 'b> {
    b: &'a mut FunctionBuilder<'b>,
    cpu: Value,
    bus: Value,
    trap: Value,
    sigs: Sigs,
    /// Instruções geradas em linha desde a última atualização de `cycles`.
    pending: i64,
}

fn mf() -> MemFlagsData {
    MemFlagsData::trusted()
}

impl Gen<'_, '_> {
    fn get(&mut self, r: usize) -> Value {
        if r == 0 {
            self.b.ins().iconst(types::I64, 0)
        } else {
            self.b
                .ins()
                .load(types::I64, mf(), self.cpu, GPR + 16 * r as i32)
        }
    }

    fn get32(&mut self, r: usize) -> Value {
        if r == 0 {
            self.b.ins().iconst(types::I32, 0)
        } else {
            self.b
                .ins()
                .load(types::I32, mf(), self.cpu, GPR + 16 * r as i32)
        }
    }

    fn set(&mut self, r: usize, v: Value) {
        if r != 0 {
            self.b.ins().store(mf(), v, self.cpu, GPR + 16 * r as i32);
        }
    }

    fn set_sext32(&mut self, r: usize, v32: Value) {
        if r != 0 {
            let v = self.b.ins().sextend(types::I64, v32);
            self.set(r, v);
        }
    }

    fn set_bool(&mut self, r: usize, c: Value) {
        if r != 0 {
            let v = self.b.ins().uextend(types::I64, c);
            self.set(r, v);
        }
    }

    fn store32(&mut self, off: i32, v: u32) {
        let c = self.b.ins().iconst(types::I32, i64::from(v as i32));
        self.b.ins().store(mf(), c, self.cpu, off);
    }

    /// Grava em `cycles` e em COUNT as instruções geradas em linha até aqui.
    fn flush_cycles(&mut self) {
        if self.pending == 0 {
            return;
        }
        let n = self.pending;
        self.pending = 0;
        let c = self.b.ins().load(types::I64, mf(), self.cpu, CYCLES);
        let c = self.b.ins().iadd_imm_s(c, n);
        self.b.ins().store(mf(), c, self.cpu, CYCLES);
        let k = self.b.ins().load(types::I32, mf(), self.cpu, COUNT);
        let k = self.b.ins().iadd_imm_s(k, n);
        self.b.ins().store(mf(), k, self.cpu, COUNT);
    }

    fn exit(&mut self, code: i64) {
        self.flush_cycles();
        let v = self.b.ins().iconst(types::I32, code);
        self.b.ins().return_(&[v]);
    }

    /// `pc`/`next_pc` passam a apontar para `a`, como antes de um passo do interpretador.
    fn sync_pc(&mut self, a: u32) {
        self.store32(PC, a);
        self.store32(NEXT_PC, a.wrapping_add(4));
    }

    /// Chama [`Cpu::step`]; sai do bloco com 1 se ele devolveu um `Trap`.
    fn call_step(&mut self) {
        self.flush_cycles();
        let f = self
            .b
            .ins()
            .iconst(types::I64, h_step as *const () as usize as i64);
        let call = self
            .b
            .ins()
            .call_indirect(self.sigs.step, f, &[self.cpu, self.bus, self.trap]);
        let r = self.b.inst_results(call)[0];
        let fail = self.b.create_block();
        let ok = self.b.create_block();
        self.b.ins().brif(r, fail, &[], ok, &[]);
        self.b.switch_to_block(fail);
        self.b.seal_block(fail);
        self.exit(1);
        self.b.switch_to_block(ok);
        self.b.seal_block(ok);
    }

    /// Sai do bloco (com 0) quando `cond` é verdadeiro.
    fn exit_if(&mut self, cond: Value) {
        let out = self.b.create_block();
        let go = self.b.create_block();
        self.b.ins().brif(cond, out, &[], go, &[]);
        self.b.switch_to_block(out);
        self.b.seal_block(out);
        self.exit(0);
        self.b.switch_to_block(go);
        self.b.seal_block(go);
    }

    fn ea(&mut self, op: u32) -> Value {
        let base = self.get32(rs(op));
        self.b.ins().iadd_imm_s(base, simm(op))
    }

    fn read(&mut self, f: extern "C" fn(*mut Bus, u32) -> u64, a: Value) -> Value {
        let f = self.b.ins().iconst(types::I64, f as usize as i64);
        let call = self
            .b
            .ins()
            .call_indirect(self.sigs.read, f, &[self.bus, a]);
        self.b.inst_results(call)[0]
    }

    fn write(&mut self, f: extern "C" fn(*mut Bus, u32, u64), a: Value, v: Value) {
        let f = self.b.ins().iconst(types::I64, f as usize as i64);
        self.b
            .ins()
            .call_indirect(self.sigs.write, f, &[self.bus, a, v]);
    }

    fn quad(&mut self, f: usize, a: Value, r: usize) {
        let f = self.b.ins().iconst(types::I64, f as i64);
        let p = self
            .b
            .ins()
            .iadd_imm_s(self.cpu, i64::from(GPR) + 16 * r as i64);
        self.b
            .ins()
            .call_indirect(self.sigs.quad, f, &[self.bus, a, p]);
    }

    /// Gera uma instrução de [`is_inline`].
    #[allow(
        clippy::too_many_lines,
        reason = "um braço por opcode, como no interpretador"
    )]
    fn inline(&mut self, op: u32) {
        let (s, t, d) = (rs(op), rt(op), rd(op));
        match opcode(op) {
            0x00 => match op & 63 {
                0x00 | 0x02 | 0x03 => {
                    let v = self.get32(t);
                    let r = match op & 63 {
                        0x00 => self.b.ins().ishl_imm_s(v, sa(op)),
                        0x02 => self.b.ins().ushr_imm_s(v, sa(op)),
                        _ => self.b.ins().sshr_imm_s(v, sa(op)),
                    };
                    self.set_sext32(d, r);
                }
                0x04 | 0x06 | 0x07 => {
                    let v = self.get32(t);
                    let n = self.get32(s);
                    let r = match op & 63 {
                        0x04 => self.b.ins().ishl(v, n),
                        0x06 => self.b.ins().ushr(v, n),
                        _ => self.b.ins().sshr(v, n),
                    };
                    self.set_sext32(d, r);
                }
                0x0A | 0x0B => {
                    let c = self.get(t);
                    let cc = if op & 63 == 0x0A {
                        IntCC::Equal
                    } else {
                        IntCC::NotEqual
                    };
                    let cond = self.b.ins().icmp_imm_s(cc, c, 0);
                    let new = self.get(s);
                    let old = self.get(d);
                    let v = self.b.ins().select(cond, new, old);
                    self.set(d, v);
                }
                0x0F => {}
                0x10 | 0x12 => {
                    let off = if op & 63 == 0x10 { HI } else { LO };
                    let v = self.b.ins().load(types::I64, mf(), self.cpu, off);
                    self.set(d, v);
                }
                0x11 | 0x13 => {
                    let off = if op & 63 == 0x11 { HI } else { LO };
                    let v = self.get(s);
                    self.b.ins().store(mf(), v, self.cpu, off);
                }
                0x14 | 0x16 | 0x17 => {
                    let v = self.get(t);
                    let n = self.get(s);
                    let r = match op & 63 {
                        0x14 => self.b.ins().ishl(v, n),
                        0x16 => self.b.ins().ushr(v, n),
                        _ => self.b.ins().sshr(v, n),
                    };
                    self.set(d, r);
                }
                0x18 | 0x19 => {
                    let a = self.get32(s);
                    let b = self.get32(t);
                    let (a, b) = if op & 63 == 0x18 {
                        (
                            self.b.ins().sextend(types::I64, a),
                            self.b.ins().sextend(types::I64, b),
                        )
                    } else {
                        (
                            self.b.ins().uextend(types::I64, a),
                            self.b.ins().uextend(types::I64, b),
                        )
                    };
                    let p = self.b.ins().imul(a, b);
                    let lo32 = self.b.ins().ireduce(types::I32, p);
                    let lo = self.b.ins().sextend(types::I64, lo32);
                    let hi64 = self.b.ins().ushr_imm_s(p, 32);
                    let hi32 = self.b.ins().ireduce(types::I32, hi64);
                    let hi = self.b.ins().sextend(types::I64, hi32);
                    self.b.ins().store(mf(), lo, self.cpu, LO);
                    self.b.ins().store(mf(), hi, self.cpu, HI);
                    self.set(d, lo);
                }
                0x21 | 0x23 => {
                    let a = self.get32(s);
                    let b = self.get32(t);
                    let r = if op & 63 == 0x21 {
                        self.b.ins().iadd(a, b)
                    } else {
                        self.b.ins().isub(a, b)
                    };
                    self.set_sext32(d, r);
                }
                0x24..=0x27 | 0x2C..=0x2F => {
                    let a = self.get(s);
                    let b = self.get(t);
                    let r = match op & 63 {
                        0x24 => self.b.ins().band(a, b),
                        0x25 => self.b.ins().bor(a, b),
                        0x26 => self.b.ins().bxor(a, b),
                        0x27 => {
                            let o = self.b.ins().bor(a, b);
                            self.b.ins().bnot(o)
                        }
                        0x2C | 0x2D => self.b.ins().iadd(a, b),
                        _ => self.b.ins().isub(a, b),
                    };
                    self.set(d, r);
                }
                0x2A | 0x2B => {
                    let a = self.get(s);
                    let b = self.get(t);
                    let cc = if op & 63 == 0x2A {
                        IntCC::SignedLessThan
                    } else {
                        IntCC::UnsignedLessThan
                    };
                    let c = self.b.ins().icmp(cc, a, b);
                    self.set_bool(d, c);
                }
                f => {
                    // 0x38.. : deslocamentos de 64 bits com sa (+32 nos três últimos).
                    let v = self.get(t);
                    let n = sa(op) + if f >= 0x3C { 32 } else { 0 };
                    let r = match f {
                        0x38 | 0x3C => self.b.ins().ishl_imm_s(v, n),
                        0x3A | 0x3E => self.b.ins().ushr_imm_s(v, n),
                        _ => self.b.ins().sshr_imm_s(v, n),
                    };
                    self.set(d, r);
                }
            },
            0x09 => {
                let v = self.get32(s);
                let r = self.b.ins().iadd_imm_s(v, simm(op));
                self.set_sext32(t, r);
            }
            0x0A | 0x0B => {
                let v = self.get(s);
                let cc = if opcode(op) == 0x0A {
                    IntCC::SignedLessThan
                } else {
                    IntCC::UnsignedLessThan
                };
                let c = self.b.ins().icmp_imm_s(cc, v, simm(op));
                self.set_bool(t, c);
            }
            0x0C..=0x0E => {
                let v = self.get(s);
                let r = match opcode(op) {
                    0x0C => self.b.ins().band_imm_s(v, imm(op)),
                    0x0D => self.b.ins().bor_imm_s(v, imm(op)),
                    _ => self.b.ins().bxor_imm_s(v, imm(op)),
                };
                self.set(t, r);
            }
            0x0F => {
                let v = self
                    .b
                    .ins()
                    .iconst(types::I64, i64::from((op << 16) as i32));
                self.set(t, v);
            }
            0x19 => {
                let v = self.get(s);
                let r = self.b.ins().iadd_imm_s(v, simm(op));
                self.set(t, r);
            }
            0x1E => {
                let a = self.ea(op);
                if t == 0 {
                    // Ainda lê (efeitos colaterais de E/S), mas descarta.
                    self.read(h_r32, a);
                } else {
                    self.quad(h_lq as *const () as usize, a, t);
                }
            }
            0x1F => {
                let a = self.ea(op);
                // r0 é sempre zero na `Cpu`, então serve de origem também.
                self.quad(h_sq as *const () as usize, a, t);
            }
            0x20 | 0x21 | 0x23 | 0x24 | 0x25 | 0x27 | 0x37 => {
                let a = self.ea(op);
                let (f, bits, signed): (extern "C" fn(*mut Bus, u32) -> u64, _, _) =
                    match opcode(op) {
                        0x20 => (h_r8, types::I8, true),
                        0x21 => (h_r16, types::I16, true),
                        0x23 => (h_r32, types::I32, true),
                        0x24 => (h_r8, types::I8, false),
                        0x25 => (h_r16, types::I16, false),
                        0x27 => (h_r32, types::I32, false),
                        _ => (h_r64, types::I64, false),
                    };
                let v = self.read(f, a);
                let v = if signed {
                    let n = self.b.ins().ireduce(bits, v);
                    self.b.ins().sextend(types::I64, n)
                } else {
                    v
                };
                self.set(t, v);
            }
            0x28 | 0x29 | 0x2B | 0x3F => {
                let a = self.ea(op);
                let v = self.get(t);
                let f: extern "C" fn(*mut Bus, u32, u64) = match opcode(op) {
                    0x28 => h_w8,
                    0x29 => h_w16,
                    0x2B => h_w32,
                    _ => h_w64,
                };
                self.write(f, a, v);
            }
            _ => {} // 0x2F cache, 0x33 pref
        }
    }

    /// Condição e destino de um desvio de [`is_inline_branch`] em `a`; grava o link.
    /// Devolve (condição, destino, é "likely").
    fn branch(&mut self, op: u32, a: u32) -> (Option<Value>, Value, bool) {
        let rel = a.wrapping_add(4).wrapping_add((simm(op) as u32) << 2);
        let link = i64::from(a.wrapping_add(8));
        let zero_cmp = |g: &mut Self, cc: IntCC| {
            let v = g.get(rs(op));
            Some(g.b.ins().icmp_imm_s(cc, v, 0))
        };
        let (cond, likely) = match opcode(op) {
            0x00 => {
                let target = self.get32(rs(op));
                if op & 63 == 0x09 {
                    let l = self.b.ins().iconst(types::I64, link);
                    self.set(rd(op), l);
                }
                return (None, target, false);
            }
            0x02 | 0x03 => {
                let t = (a.wrapping_add(4) & 0xF000_0000) | ((op & 0x03FF_FFFF) << 2);
                if opcode(op) == 0x03 {
                    let l = self.b.ins().iconst(types::I64, link);
                    self.set(31, l);
                }
                let target = self.b.ins().iconst(types::I32, i64::from(t as i32));
                return (None, target, false);
            }
            0x04 | 0x05 | 0x14 | 0x15 => {
                let x = self.get(rs(op));
                let y = self.get(rt(op));
                let cc = if opcode(op) & 1 == 0 {
                    IntCC::Equal
                } else {
                    IntCC::NotEqual
                };
                (Some(self.b.ins().icmp(cc, x, y)), opcode(op) >= 0x14)
            }
            0x06 | 0x16 => (
                zero_cmp(self, IntCC::SignedLessThanOrEqual),
                opcode(op) == 0x16,
            ),
            0x07 | 0x17 => (zero_cmp(self, IntCC::SignedGreaterThan), opcode(op) == 0x17),
            _ => {
                // REGIMM: bltz, bgez, bltzl, bgezl, bltzal, bgezal
                let r = rt(op);
                let cc = if r & 1 == 0 {
                    IntCC::SignedLessThan
                } else {
                    IntCC::SignedGreaterThanOrEqual
                };
                let c = zero_cmp(self, cc);
                if r >= 0x10 {
                    let l = self.b.ins().iconst(types::I64, link);
                    self.set(31, l);
                }
                (c, r & 2 != 0)
            }
        };
        let target = self.b.ins().iconst(types::I32, i64::from(rel as i32));
        (cond, target, likely)
    }

    /// Termina o bloco saltando para `target` (valor de 32 bits).
    fn exit_to(&mut self, target: Value) {
        self.b.ins().store(mf(), target, self.cpu, PC);
        let n = self.b.ins().iadd_imm_s(target, 4);
        self.b.ins().store(mf(), n, self.cpu, NEXT_PC);
        self.exit(0);
    }
}

fn build(
    module: &mut JITModule,
    fctx: &mut FunctionBuilderContext,
    pc: u32,
    ops: &[u32],
) -> Option<BlockFn> {
    let ptr = module.target_config().pointer_type();
    let mut ctx = module.make_context();
    for _ in 0..3 {
        ctx.func.signature.params.push(AbiParam::new(ptr));
    }
    ctx.func.signature.returns.push(AbiParam::new(types::I32));
    let cc = ctx.func.signature.call_conv;
    let sig = |params: &[types::Type], ret: Option<types::Type>| {
        let mut s = Signature::new(cc);
        s.params.extend(params.iter().map(|&t| AbiParam::new(t)));
        s.returns.extend(ret.map(AbiParam::new));
        s
    };
    let step_sig = sig(&[ptr, ptr, ptr], Some(types::I32));
    let read_sig = sig(&[ptr, types::I32], Some(types::I64));
    let write_sig = sig(&[ptr, types::I32, types::I64], None);
    let quad_sig = sig(&[ptr, types::I32, ptr], None);

    let mut b = FunctionBuilder::new(&mut ctx.func, fctx);
    let sigs = Sigs {
        step: b.import_signature(step_sig),
        read: b.import_signature(read_sig),
        write: b.import_signature(write_sig),
        quad: b.import_signature(quad_sig),
    };
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    b.seal_block(entry);
    let params = b.block_params(entry).to_vec();
    let mut g = Gen {
        b: &mut b,
        cpu: params[0],
        bus: params[1],
        trap: params[2],
        sigs,
        pending: 0,
    };

    let mut i = 0;
    let mut done = false;
    while i < ops.len() {
        let op = ops[i];
        let a = pc.wrapping_add(4 * i as u32);
        if is_branch(op) {
            let slot = ops.get(i + 1).copied();
            let slot_inline = slot.is_some_and(|s| is_inline(s) && !is_branch(s));
            if is_inline_branch(op) && slot_inline {
                let s = slot.unwrap_or(0);
                let (cond, target, likely) = g.branch(op, a);
                g.pending += 1;
                match (cond, likely) {
                    (None, _) => {
                        g.inline(s);
                        g.pending += 1;
                        g.exit_to(target);
                    }
                    (Some(c), false) => {
                        let fall =
                            g.b.ins()
                                .iconst(types::I32, i64::from(a.wrapping_add(8) as i32));
                        let next = g.b.ins().select(c, target, fall);
                        g.inline(s);
                        g.pending += 1;
                        g.exit_to(next);
                    }
                    (Some(c), true) => {
                        let taken = g.b.create_block();
                        let skip = g.b.create_block();
                        g.b.ins().brif(c, taken, &[], skip, &[]);
                        let base = g.pending;
                        g.b.switch_to_block(skip);
                        g.b.seal_block(skip);
                        let fall =
                            g.b.ins()
                                .iconst(types::I32, i64::from(a.wrapping_add(8) as i32));
                        g.exit_to(fall);
                        g.b.switch_to_block(taken);
                        g.b.seal_block(taken);
                        g.pending = base;
                        g.inline(s);
                        g.pending += 1;
                        g.exit_to(target);
                    }
                }
            } else {
                // Desvio pelo interpretador; depois o slot (em linha ou não).
                g.sync_pc(a);
                g.call_step();
                let in_slot = g.b.ins().load(types::I8, mf(), g.cpu, IN_SLOT);
                let not_slot = g.b.ins().icmp_imm_s(IntCC::Equal, in_slot, 0);
                g.exit_if(not_slot);
                match slot {
                    Some(s) if slot_inline => {
                        let next = g.b.ins().load(types::I32, mf(), g.cpu, NEXT_PC);
                        let zero = g.b.ins().iconst(types::I8, 0);
                        g.b.ins().store(mf(), zero, g.cpu, IN_SLOT);
                        g.inline(s);
                        g.pending += 1;
                        g.exit_to(next);
                    }
                    _ => {
                        g.call_step();
                        g.exit(0);
                    }
                }
            }
            done = true;
            break;
        }
        if is_inline(op) {
            g.inline(op);
            g.pending += 1;
        } else {
            g.sync_pc(a);
            g.call_step();
            // Exceção, `eret` e afins mudam o PC: o bloco acaba aí.
            let now = g.b.ins().load(types::I32, mf(), g.cpu, PC);
            let moved =
                g.b.ins()
                    .icmp_imm_s(IntCC::NotEqual, now, i64::from(a.wrapping_add(4) as i32));
            g.exit_if(moved);
        }
        i += 1;
    }
    if !done {
        let end = pc.wrapping_add(4 * ops.len() as u32);
        g.sync_pc(end);
        g.exit(0);
    }
    b.finalize(module.target_config());

    let id = module
        .declare_anonymous_function(&ctx.func.signature)
        .ok()?;
    module.define_function(id, &mut ctx).ok()?;
    module.clear_context(&mut ctx);
    module.finalize_definitions().ok()?;
    let code = module.get_finalized_function(id);
    // SAFETY: `code` é a função que acabou de ser gerada com exatamente esta assinatura
    // (três ponteiros, retorno i32) na convenção padrão da plataforma, que é a de
    // `extern "C"`.
    Some(unsafe { std::mem::transmute::<*const u8, BlockFn>(code) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u32 = 0x8000_1000;

    fn i(op: u32, rs: u32, rt: u32, imm: i32) -> u32 {
        (op << 26) | (rs << 21) | (rt << 16) | (imm as u32 & 0xFFFF)
    }
    fn r(rs: u32, rt: u32, rd: u32, sa: u32, funct: u32) -> u32 {
        (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | funct
    }
    fn j(op: u32, index: u32) -> u32 {
        (op << 26) | (((BASE + 4 * index) >> 2) & 0x03FF_FFFF)
    }

    /// Laço com ALU, loads/stores, mult, desvios comuns, "likely", link, jal/jr e uma
    /// instrução que cai no interpretador (div).
    fn program() -> Vec<u32> {
        vec![
            i(0x0F, 0, 8, 0x8000),  // 0 lui t0, 0x8000
            i(0x0D, 8, 8, 0x2000),  // 1 ori t0, t0, 0x2000
            i(0x09, 0, 9, 5),       // 2 addiu t1, zero, 5
            i(0x09, 0, 10, 0),      // 3 addiu t2, zero, 0
            r(10, 9, 10, 0, 0x21),  // 4 loop: addu t2, t2, t1
            r(0, 10, 11, 3, 0x00),  // 5 sll t3, t2, 3
            r(0, 11, 12, 1, 0x03),  // 6 sra t4, t3, 1
            i(0x2B, 8, 11, 0),      // 7 sw t3, 0(t0)
            i(0x20, 8, 13, 0),      // 8 lb t5, 0(t0)
            i(0x25, 8, 14, 2),      // 9 lhu t6, 2(t0)
            r(9, 10, 15, 0, 0x18),  // 10 mult t7, t1, t2
            r(0, 0, 16, 0, 0x10),   // 11 mfhi s0
            i(0x3F, 8, 15, 8),      // 12 sd t7, 8(t0)
            i(0x37, 8, 17, 8),      // 13 ld s1, 8(t0)
            r(17, 12, 18, 0, 0x2A), // 14 slt s2, s1, t4
            r(10, 9, 19, 0, 0x0B),  // 15 movn s3, t2, t1
            i(0x09, 9, 9, -1),      // 16 addiu t1, t1, -1
            i(0x05, 9, 0, -14),     // 17 bne t1, zero, loop
            i(0x09, 8, 8, 16),      // 18   addiu t0, t0, 16
            i(0x14, 10, 0, 5),      // 19 beql t2, zero, +5 (não salta)
            i(0x09, 0, 20, 99),     // 20   addiu s4, zero, 99 (anulada)
            i(0x01, 0, 0x11, 2),    // 21 bgezal zero, +2
            i(0x09, 0, 21, 7),      // 22   addiu s5, zero, 7
            0,                      // 23 (pulada)
            i(0x1F, 8, 10, -16),    // 24 sq t2, -16(t0)
            i(0x1E, 8, 22, -16),    // 25 lq s6, -16(t0)
            j(0x03, 32),            // 26 jal func
            r(10, 9, 23, 0, 0x27),  // 27   nor s7, t2, t1
            r(10, 13, 0, 0, 0x1A),  // 28 div t2, t5
            j(0x02, 29),            // 29 fim: j fim
            0,                      // 30
            0,                      // 31
            r(10, 0, 25, 0, 0x0A),  // 32 func: movz t9, t2, zero
            r(31, 0, 0, 0, 0x08),   // 33 jr ra
            r(25, 25, 25, 0, 0x2D), // 34   daddu t9, t9, t9
        ]
    }

    fn machine() -> (Cpu, Bus) {
        let mut bus = Bus::new();
        for (k, w) in program().into_iter().enumerate() {
            bus.write32(BASE + 4 * k as u32, w);
        }
        let mut cpu = Cpu::new(BASE);
        cpu.jump_to(BASE);
        (cpu, bus)
    }

    #[test]
    fn jit_matches_the_interpreter() {
        let end = BASE + 4 * 29;
        let (mut want, mut wbus) = machine();
        while want.pc != end {
            want.step(&mut wbus).expect("passo");
        }
        // O JIT para depois do slot do `j fim`; o interpretador anda o mesmo tanto.
        want.step(&mut wbus).expect("j");
        want.step(&mut wbus).expect("slot");

        let (mut got, mut gbus) = machine();
        let mut jit = Jit::new().expect("cranelift nesta máquina");
        let mut guard = 0;
        while !(got.pc == end && got.cycles > 0 && got.cycles == want.cycles) {
            jit.run(&mut got, &mut gbus).expect("bloco");
            guard += 1;
            assert!(guard < 1000, "não chegou ao fim: pc={:#x}", got.pc);
        }
        assert_eq!(got.gpr, want.gpr);
        assert_eq!((got.hi, got.lo), (want.hi, want.lo));
        assert_eq!(got.pc, want.pc);
        assert_eq!(got.cop0, want.cop0);
        assert_eq!(gbus.ram[0x2000..0x2100], wbus.ram[0x2000..0x2100]);
        assert_eq!(got.gpr[20], 0, "slot do beql não tomado foi anulado");
        assert!(!jit.is_empty());
    }

    #[test]
    fn writing_over_compiled_code_recompiles_it() {
        let (mut cpu, mut bus) = machine();
        let mut jit = Jit::new().expect("cranelift nesta máquina");
        jit.run(&mut cpu, &mut bus).expect("bloco");
        // O primeiro bloco vai até o slot do `bne`, que soma 16 a t0.
        assert_eq!(cpu.r(8) as u32, 0x8000_2010);
        // Troca `ori t0, t0, 0x2000` por `ori t0, t0, 0x3000` e roda de novo.
        bus.write32(BASE + 4, i(0x0D, 8, 8, 0x3000));
        cpu.jump_to(BASE);
        jit.run(&mut cpu, &mut bus).expect("bloco");
        assert_eq!(cpu.r(8) as u32, 0x8000_3010);
    }
}

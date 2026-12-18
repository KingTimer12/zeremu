//! A máquina: barramento, EE e IOP.
//!
//! Dois modos de boot: pela BIOS real ([`Machine::boot_bios`], EE e IOP executam o código do
//! console) ou direto pelo ELF do jogo ([`Machine::boot_elf`], só o EE, com HLE de algumas
//! syscalls do kernel).

use crate::bus::{Bus, IoStats, RAM_SIZE};
use crate::ee::{Cpu, Trap};
use crate::elf::Elf;
use crate::hw::IOP_DIVIDER;
use crate::hw::cdvd::{DiscImage, NVM_SIZE};
use crate::hw::pad::PadInput;
use crate::iop::{Iop, IopTrap};
use std::sync::atomic::{AtomicBool, Ordering};

/// A cada quantos ciclos do EE o hardware (temporizadores, vblank, DMA) avança.
const TICK: u64 = 64;

/// Por que a execução parou.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Chegou ao limite de passos pedido.
    StepLimit,
    /// Cancelado de fora.
    Cancelled,
    /// O EE parou em algo que ainda não sabemos emular.
    Trap(Trap),
    /// O IOP parou num opcode desconhecido.
    Iop(IopTrap),
    /// O EE chegou ao PC de [`Machine::break_at_pc`].
    Breakpoint,
}

/// Resumo de uma execução.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunReport {
    pub executed: u64,
    pub pc: u32,
    pub stop: StopReason,
    pub syscalls: u64,
    pub io: IoStats,
    /// PC do IOP (só no boot pela BIOS).
    pub iop_pc: u32,
    /// Quadros de vídeo completos desde o boot.
    pub frames: u64,
}

/// Como a máquina foi iniciada.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BootMode {
    /// ELF do jogo direto na RAM, só o EE, syscalls em HLE.
    #[default]
    Elf,
    /// BIOS real em EE e IOP.
    Bios,
}

/// PS2 (por enquanto só o EE e a memória).
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Machine {
    pub bus: Bus,
    pub cpu: Cpu,
    pub iop: Iop,
    pub mode: BootMode,
    syscalls: u64,
    /// Syscalls do EE por número (diagnóstico).
    pub syscall_hist: std::collections::BTreeMap<u32, u64>,
    /// Para a execução quando o EE chamar esta syscall (depuração).
    pub break_on_syscall: Option<u32>,
    /// Para a execução quando o EE chegar neste PC (depuração).
    pub break_at_pc: Option<u32>,
    /// Próximo id devolvido por CreateSema/CreateThread/AddIntcHandler.
    next_id: u32,
    /// Recompilador do EE (criado na primeira execução; `ZEREMU_INTERP=1` desliga).
    #[serde(skip)]
    jit: Option<Box<crate::ee::jit::Jit>>,
    #[serde(skip)]
    jit_tried: bool,
    /// Instruções do EE ainda sem a fatia correspondente do IOP.
    #[serde(skip)]
    iop_debt: u64,
    /// Ciclo do EE em que o hardware anda o próximo bloco de `TICK` (agenda fixa: blocos
    /// do JIT que passam do limite não atrasam o hardware).
    #[serde(skip)]
    tick_at: u64,
    /// Ponto de entrada do `OSDSYS` da BIOS carregada.
    osdsys_entry: Option<u32>,
    /// ELF do jogo que substitui o `OSDSYS` quando a BIOS for executá-lo (boot rápido).
    fast_boot: Option<Elf>,
}

/// Cabeçalho do savestate; o número muda quando o formato muda.
const STATE_MAGIC: &[u8; 8] = b"ZEREMU\x00\x01";

const SYS_SETUP_THREAD: u32 = 0x3C;
const SYS_SETUP_HEAP: u32 = 0x3D;

impl Machine {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Copia a BIOS para a ROM.
    pub fn load_bios(&mut self, rom: &[u8]) {
        self.bus.load_bios(rom);
        self.osdsys_entry = crate::bios::find_romdir_file(rom, b"OSDSYS")
            .and_then(|d| Elf::parse(d).ok())
            .map(|e| e.entry);
    }

    /// Boot rápido: a BIOS liga o console normalmente, mas quando ela for entrar no menu
    /// (`OSDSYS`) o ELF do jogo é carregado no lugar, com kernel e IOP já prontos.
    ///
    /// Devolve `false` se a BIOS não tem `OSDSYS` (o jogo então nunca seria carregado).
    pub fn fast_boot(&mut self, elf: Elf) -> bool {
        self.fast_boot = Some(elf);
        self.osdsys_entry.is_some()
    }

    /// Copia os segmentos do ELF para a RAM, zerando o que passa do arquivo (BSS).
    fn load_segments(&mut self, elf: &Elf) {
        for s in &elf.segments {
            self.bus.write_bytes(s.vaddr, &s.data);
            let rest = s.mem_size.saturating_sub(s.data.len() as u32);
            self.bus
                .fill_zero(s.vaddr.wrapping_add(s.data.len() as u32), rest);
        }
    }

    /// Liga o console pela BIOS (já carregada com [`Machine::load_bios`]): EE e IOP partem do
    /// vetor de reset. `pal` escolhe o ritmo de vídeo.
    pub fn boot_bios(&mut self, pal: bool) {
        self.cpu = Cpu::default();
        self.iop = Iop::new();
        self.mode = BootMode::Bios;
        self.bus.hw.pal = pal;
        self.bus.hw.sio2.pads[0].get_or_insert_default();
    }

    /// Atualiza o controle da porta `port` (0 ou 1); `None` desconecta.
    pub fn set_pad(&mut self, port: usize, input: Option<PadInput>) {
        let Some(slot) = self.bus.hw.sio2.pads.get_mut(port) else {
            return;
        };
        match input {
            Some(i) => slot.get_or_insert_default().input = i,
            None => *slot = None,
        }
    }

    /// Insere (`Some`) ou tira (`None`) o memory card da entrada `slot` (0 ou 1).
    pub fn set_memcard(&mut self, slot: usize, card: Option<crate::Memcard>) {
        if let Some(s) = self.bus.hw.sio2.cards.get_mut(slot) {
            *s = card;
        }
    }

    /// Memory card da entrada `slot`, para salvar a imagem.
    pub fn memcard_mut(&mut self, slot: usize) -> Option<&mut crate::Memcard> {
        self.bus.hw.sio2.cards.get_mut(slot)?.as_mut()
    }

    /// Conteúdo da NVRAM (EEPROM do mecacon; configurações e região do console).
    pub fn load_nvm(&mut self, data: &[u8]) {
        let n = data.len().min(NVM_SIZE);
        self.bus.hw.cdvd.nvm[..n].copy_from_slice(&data[..n]);
    }

    /// Fotografa o estado inteiro da máquina (savestate).
    ///
    /// O disco e os memory cards ficam de fora: são do usuário e continuam os mesmos ao
    /// carregar.
    ///
    /// # Errors
    ///
    /// [`crate::Error::InvalidState`] se a serialização falhar.
    pub fn save_state(&mut self) -> crate::Result<Vec<u8>> {
        self.bus.hw.gs.sync();
        let mut out = STATE_MAGIC.to_vec();
        bincode::serialize_into(&mut out, self)
            .map_err(|e| crate::Error::InvalidState(e.to_string()))?;
        Ok(out)
    }

    /// Volta ao estado gravado por [`Machine::save_state`], mantendo disco e memory cards.
    ///
    /// # Errors
    ///
    /// [`crate::Error::InvalidState`] se os dados não forem um savestate desta versão.
    pub fn load_state(&mut self, data: &[u8]) -> crate::Result<()> {
        let body = data
            .strip_prefix(STATE_MAGIC.as_slice())
            .ok_or_else(|| crate::Error::InvalidState("cabeçalho desconhecido".into()))?;
        let mut new: Self =
            bincode::deserialize(body).map_err(|e| crate::Error::InvalidState(e.to_string()))?;
        new.bus.hw.cdvd.disc = self.bus.hw.cdvd.disc.take();
        new.bus.hw.sio2.cards = std::mem::take(&mut self.bus.hw.sio2.cards);
        *self = new;
        Ok(())
    }

    /// Põe um disco na bandeja.
    pub fn insert_disc(&mut self, disc: Box<dyn DiscImage>) {
        self.bus.hw.cdvd.disc = Some(disc);
    }

    /// Resumo do estado de SIF, DMA e interrupções (depuração).
    #[must_use]
    pub fn debug_state(&self) -> String {
        let hw = &self.bus.hw;
        let s = &hw.sif;
        let d = &hw.dmac;
        let i = &hw.iop_dma;
        format!(
            "SIF mscom={:x} smcom={:x} msflg={:x} smflg={:x} ctrl={:x} fifo0={} fifo1={}\n\
             EE intc stat={:x} mask={:x} | dmac ctrl={:x} stat={:x} | ch5 chcr={:x} qwc={:x} madr={:x} | ch6 chcr={:x} tadr={:x}\n\
             IOP i_stat={:x} i_mask={:x} i_ctrl={:x} | dicr={:x} dicr2={:x} | ch9 chcr={:x} tadr={:x} | ch10 chcr={:x} madr={:x}\n\
             EE status={:x} cause={:x} epc={:x} | IOP status={:x} cause={:x} epc={:x}",
            s.mscom,
            s.smcom,
            s.msflg,
            s.smflg,
            s.ctrl,
            s.fifo0.len(),
            s.fifo1.len(),
            hw.intc_stat,
            hw.intc_mask,
            d.ctrl,
            d.stat,
            d.chans[5].chcr,
            d.chans[5].qwc,
            d.chans[5].madr,
            d.chans[6].chcr,
            d.chans[6].tadr,
            hw.i_stat,
            hw.i_mask,
            hw.i_ctrl,
            i.dicr,
            i.dicr2,
            i.chans[9].chcr,
            i.chans[9].tadr,
            i.chans[10].chcr,
            i.chans[10].madr,
            self.cpu.cop0[12],
            self.cpu.cop0[13],
            self.cpu.cop0[14],
            self.iop.cop0[12],
            self.iop.cop0[13],
            self.iop.cop0[14],
        ) + &hw
            .iop_timers
            .iter()
            .enumerate()
            .map(|(n, t)| format!(" T{n} {:x}/{:x} m{:x}", t.count, t.target, t.mode))
            .collect::<String>()
            + &format!(
                "\n{} | DMA3 chcr={:x} qwc={:x} madr={:x} | DMA4 chcr={:x} qwc={:x} madr={:x}",
                hw.ipu.debug(),
                d.chans[3].chcr,
                d.chans[3].qwc,
                d.chans[3].madr,
                d.chans[4].chcr,
                d.chans[4].qwc,
                d.chans[4].madr
            )
    }

    /// Eventos recentes de DMA/SIF (depuração).
    #[must_use]
    pub fn debug_events(&self) -> Vec<String> {
        self.bus.hw.events.iter().cloned().collect()
    }

    /// Texto que o EE (SIO) e o IOP escreveram no console desde a última chamada.
    pub fn take_tty(&mut self) -> (String, String) {
        (self.bus.hw.ee_tty.take(), self.bus.hw.iop_tty.take())
    }

    /// Liga a leitura do quadro exibido a cada vblank.
    pub fn enable_video(&mut self) {
        self.bus.hw.video = true;
    }

    /// Último quadro exibido pelo GS, se houver um novo desde a última chamada.
    pub fn take_frame(&mut self) -> Option<crate::gs::Frame> {
        self.bus.hw.frame.take()
    }

    /// Tira as amostras de áudio estéreo (48 kHz) geradas desde a última chamada.
    pub fn take_audio(&mut self, out: &mut Vec<[i16; 2]>) {
        out.extend(self.bus.hw.spu2.out.drain(..));
    }

    /// Blocos de PCM recebidos por ADMA em cada núcleo do SPU2 (depuração).
    pub fn adma_blocks(&self) -> [u64; 2] {
        self.bus.hw.spu2.adma_blocks
    }

    /// Lê agora o quadro que o GS está exibindo.
    pub fn current_frame(&mut self) -> Option<crate::gs::Frame> {
        self.bus.hw.gs.sync();
        self.bus.hw.gs.display_frame()
    }

    /// Para com [`StopReason::Breakpoint`] na próxima escrita do EE no endereço físico de E/S `a`.
    pub fn watch_io(&mut self, a: Option<u32>) {
        self.bus.hw.watch = a;
    }

    /// Último valor escrito no endereço vigiado.
    pub fn watch_value(&self) -> u32 {
        self.bus.hw.watch_val
    }

    /// Lê um retângulo PSMCT32 da memória do GS (depuração).
    pub fn read_fb(&mut self, fbp: u32, fbw: u32, width: u32, height: u32) -> crate::gs::Frame {
        self.bus.hw.gs.sync();
        let g = &self.bus.hw.gs;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let c = g.read_pixel(crate::gs::swizzle::PSMCT32, fbp * 32, fbw, x, y);
                rgba.extend_from_slice(&[c as u8, (c >> 8) as u8, (c >> 16) as u8, 255]);
            }
        }
        crate::gs::Frame {
            width,
            height,
            rgba,
        }
    }

    /// Registradores de vídeo do GS (depuração).
    pub fn gs_debug(&mut self) -> String {
        self.bus.hw.gs.sync();
        let g = &self.bus.hw.gs;
        let nz = g.vram.iter().filter(|&&b| b != 0).count();
        format!(
            "GS pmode={:x} smode2={:x} dispfb1={:x} display1={:x} dispfb2={:x} display2={:x} bg={:x} | \
             frame1={:x} frame2={:x} zbuf1={:x} scissor1={:x} xyoff1={:x} prim={:x} | vram não nula {nz} bytes",
            g.pregs[0],
            g.pregs[2],
            g.pregs[7],
            g.pregs[8],
            g.pregs[9],
            g.pregs[10],
            g.pregs[14],
            g.regs[0x4C],
            g.regs[0x4D],
            g.regs[0x4E],
            g.regs[0x40],
            g.regs[0x18],
            g.regs[0]
        )
    }

    /// Resumo do VIF1 (depuração).
    pub fn vif_stats(&self) -> String {
        let v = &self.bus.hw.vif1;
        format!(
            "VIF1: {} qw DIRECT, {} UNPACK, {} MPG, {} MSCAL; VU1: {} instruções, {} XGKICK",
            v.direct_qw, v.unpacks, v.mpgs, v.mscals, self.bus.hw.vu1.steps, self.bus.hw.vu1.kicks
        )
    }

    /// Comandos VIF1 vistos (código, quantidade).
    pub fn vif_cmds(&self) -> Vec<(u32, u64)> {
        let c = &self.bus.hw.vif1.cmds;
        (0..c.len() as u32)
            .filter(|&i| c[i as usize] > 0)
            .map(|i| (i, c[i as usize]))
            .collect()
    }

    /// Primitivas e pixels desenhados pelo GS desde o boot.
    pub fn gs_stats(&self) -> (u64, u64) {
        (self.bus.hw.gs.prims, self.bus.hw.gs.pixels)
    }

    /// Carrega o ELF e aponta o PC para o ponto de entrada (boot rápido, sem BIOS).
    pub fn boot_elf(&mut self, elf: &Elf) {
        self.load_segments(elf);
        self.cpu = Cpu::new(elf.entry);
        self.cpu.set(29, (RAM_SIZE as u64) - 0x10);
        self.mode = BootMode::Elf;
    }

    /// Executa até `max_steps` instruções, ou até `cancel` virar `true`.
    pub fn run(&mut self, max_steps: u64, cancel: &AtomicBool) -> RunReport {
        if self.mode == BootMode::Bios {
            return self.run_bios(max_steps, cancel);
        }
        let start = self.cpu.cycles;
        let stop = loop {
            if self.cpu.cycles - start >= max_steps {
                break StopReason::StepLimit;
            }
            // Checar o atômico a cada instrução custa caro; a cada 64 Ki basta.
            if (self.cpu.cycles - start) & 0xFFFF == 0 && cancel.load(Ordering::Relaxed) {
                break StopReason::Cancelled;
            }
            match self.cpu.step(&mut self.bus) {
                Ok(()) => {}
                Err(Trap::Syscall { pc, number }) if self.hle_syscall(number) => {
                    self.syscalls += 1;
                    self.cpu.jump_to(pc.wrapping_add(4));
                }
                Err(t) => break StopReason::Trap(t),
            }
        };
        RunReport {
            executed: self.cpu.cycles - start,
            pc: self.cpu.pc,
            stop,
            syscalls: self.syscalls,
            io: self.bus.io,
            iop_pc: self.iop.pc,
            frames: self.bus.hw.frames,
        }
    }

    /// EE e IOP juntos: 8 instruções do EE para cada uma do IOP; o hardware anda em blocos.
    fn run_bios(&mut self, max_steps: u64, cancel: &AtomicBool) -> RunReport {
        if !self.jit_tried {
            self.jit_tried = true;
            if std::env::var_os("ZEREMU_INTERP").is_none() {
                self.jit = crate::ee::jit::Jit::new().map(Box::new);
            }
            // O GS vai para a placa de vídeo, a menos que ZEREMU_SOFTGS peça o software.
            if std::env::var_os("ZEREMU_SOFTGS").is_none() {
                match self.bus.hw.gs.enable_gpu() {
                    Some(name) => tracing::info!(adapter = %name, "GS na GPU"),
                    None => tracing::warn!("sem GPU utilizável; GS em software"),
                }
            }
        }
        let mut jit = self.jit.take();
        let start = self.cpu.cycles;
        let stop = 'run: loop {
            let done = self.cpu.cycles - start;
            if done >= max_steps {
                break StopReason::StepLimit;
            }
            if done & 0xFFFF == 0 && cancel.load(Ordering::Relaxed) {
                break StopReason::Cancelled;
            }
            if self.tick_at.abs_diff(self.cpu.cycles) > 4 * TICK {
                self.tick_at = self.cpu.cycles + TICK;
            }
            while self.cpu.cycles < self.tick_at {
                let hw = &self.bus.hw;
                self.cpu.poll_interrupts(hw.ee_int0(), hw.ee_int1());
                if self.fast_boot.is_some() && self.osdsys_entry == Some(self.cpu.pc) {
                    let elf = self.fast_boot.take().expect("checado acima");
                    self.load_segments(&elf);
                    self.cpu.jump_to(elf.entry);
                }
                if self.break_at_pc == Some(self.cpu.pc)
                    || std::mem::take(&mut self.bus.hw.watch_hit)
                {
                    break 'run StopReason::Breakpoint;
                }
                let before = self.cpu.cycles;
                // Com breakpoint, uma instrução por vez para parar no PC exato.
                let res = match jit.as_mut() {
                    Some(j) if self.break_at_pc.is_none() => j.run(&mut self.cpu, &mut self.bus),
                    _ => self.cpu.step(&mut self.bus),
                };
                match res {
                    Ok(()) => {}
                    Err(t @ Trap::Syscall { number, .. })
                        if self.break_on_syscall == Some(number) =>
                    {
                        break 'run StopReason::Trap(t);
                    }
                    Err(Trap::Syscall { number, .. }) => {
                        self.syscalls += 1;
                        *self.syscall_hist.entry(number).or_default() += 1;
                        self.cpu.exception(8);
                    }
                    Err(Trap::Break { .. }) => self.cpu.exception(9),
                    Err(Trap::Overflow { .. }) => self.cpu.exception(12),
                    Err(t @ Trap::Unimplemented { .. }) => break 'run StopReason::Trap(t),
                }
                // Uma instrução do IOP a cada IOP_DIVIDER do EE.
                self.iop_debt += self.cpu.cycles - before;
                while self.iop_debt >= IOP_DIVIDER {
                    self.iop_debt -= IOP_DIVIDER;
                    self.iop.poll_interrupts(self.bus.hw.iop_irq());
                    if let Err(t) = self.iop.step(&mut self.bus) {
                        break 'run StopReason::Iop(t);
                    }
                }
            }
            self.tick_at += TICK;
            self.bus.tick(TICK);
            self.bus.vu0_follow(&mut self.cpu.vu0, self.cpu.cycles);
            if let Some(addr) = self.bus.hw.vu0_start.take() {
                let at = addr.unwrap_or(self.cpu.vu0.pc);
                self.bus.vu0_run(&mut self.cpu.vu0, at);
            }
        };
        self.jit = jit;
        RunReport {
            executed: self.cpu.cycles - start,
            pc: self.cpu.pc,
            stop,
            syscalls: self.syscalls,
            io: self.bus.io,
            iop_pc: self.iop.pc,
            frames: self.bus.hw.frames,
        }
    }

    /// Imita o kernel para as syscalls que o crt0 dos jogos chama primeiro.
    /// Devolve `false` se a syscall não é conhecida.
    fn hle_syscall(&mut self, number: u32) -> bool {
        let c = &mut self.cpu;
        let arg = |c: &Cpu, i: usize| c.r(4 + i) as u32;
        match number {
            SYS_SETUP_THREAD => {
                // SetupThread(gp, stack, stack_size, args, root) -> sp
                let (stack, size) = (arg(c, 1), arg(c, 2));
                let top = if stack == u32::MAX {
                    RAM_SIZE as u32 - size
                } else {
                    stack.wrapping_add(size)
                };
                c.set(28, u64::from(arg(c, 0)));
                c.set(2, u64::from(top));
                true
            }
            SYS_SETUP_HEAP => {
                let v = arg(c, 0);
                c.set(2, u64::from(v));
                true
            }
            // CreateSema, CreateThread, AddIntcHandler, AddDmacHandler: devolvem um id novo.
            0x40 | 0x20 | 0x10 | 0x12 => {
                self.next_id += 1;
                c.set(2, u64::from(self.next_id));
                true
            }
            // GetThreadId: thread principal.
            0x2F => {
                c.set(2, 1);
                true
            }
            // FlushCache, GsPutIMR, GsSetCrt, Enable/DisableIntc, Enable/DisableDmac, Deci2Call,
            // StartThread, ChangeThreadPriority, DeleteSema, SignalSema, iSignalSema, WaitSema,
            // PollSema, RemoveIntcHandler, SetSyscall: nada a fazer enquanto não há escalonador, GS nem INTC.
            0x64 | 0x68 | 0x71 | 0x02 | 0x14 | 0x15 | 0x16 | 0x17 | 0x7C | 0x22 | 0x29 | 0x41
            | 0x42 | 0x43 | 0x44 | 0x45 | 0x11 | 0x13 | 0x74 => {
                c.set(2, 0);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elf::tests::build_elf;

    #[test]
    fn load_state_resumes_exactly_where_save_state_was_taken() {
        let entry = 0x0010_0000;
        let code = [0x2508_0001, 0x0800_0000 | (entry >> 2), 0];
        let elf = Elf::parse(&build_elf(entry, &code)).expect("elf");
        let stop = AtomicBool::new(false);
        let mut m = Machine::new();
        m.boot_elf(&elf);
        m.run(30, &stop);
        let state = m.save_state().expect("save");

        m.run(40, &stop);
        let expected = (m.cpu.pc, m.cpu.r(8));
        m.load_state(&state).expect("load");
        assert_eq!(m.cpu.r(8), 10);
        m.run(40, &stop);

        assert_eq!((m.cpu.pc, m.cpu.r(8)), expected);
    }

    #[test]
    fn load_state_rejects_foreign_data() {
        let mut m = Machine::new();
        assert!(m.load_state(b"not a savestate").is_err());
    }

    #[test]
    fn boots_elf_and_runs_to_step_limit() {
        // addiu t0, t0, 1 ; j entry ; nop  -> laço infinito
        let entry = 0x0010_0000;
        let code = [0x2508_0001, 0x0800_0000 | (entry >> 2), 0];
        let elf = Elf::parse(&build_elf(entry, &code)).expect("elf");
        let mut m = Machine::new();
        m.boot_elf(&elf);
        let r = m.run(30, &AtomicBool::new(false));
        assert_eq!(r.stop, StopReason::StepLimit);
        assert_eq!(r.executed, 30);
        assert_eq!(m.cpu.r(8), 10);
    }

    #[test]
    fn hle_setup_thread_returns_stack_top() {
        // addiu v1, r0, 0x3C ; addiu a1, r0, -1 ; addiu a2, r0, 0x100 ; syscall ; addiu t0, r0, 7
        let code = [
            0x2403_003C,
            0x2405_FFFF,
            0x2406_0100,
            0x0000_000C,
            0x2408_0007,
        ];
        let elf = Elf::parse(&build_elf(0x0010_0000, &code)).expect("elf");
        let mut m = Machine::new();
        m.boot_elf(&elf);
        let r = m.run(5, &AtomicBool::new(false));
        assert_eq!(r.stop, StopReason::StepLimit);
        assert_eq!(m.cpu.r(2) as u32, RAM_SIZE as u32 - 0x100);
        assert_eq!(m.cpu.r(8), 7);
    }

    #[test]
    fn unknown_syscall_stops() {
        let code = [0x2403_0001, 0x0000_000C];
        let elf = Elf::parse(&build_elf(0x0010_0000, &code)).expect("elf");
        let mut m = Machine::new();
        m.boot_elf(&elf);
        let r = m.run(10, &AtomicBool::new(false));
        assert_eq!(
            r.stop,
            StopReason::Trap(Trap::Syscall {
                pc: 0x0010_0004,
                number: 1
            })
        );
    }
}

//! A máquina: barramento + EE, com boot direto do ELF do jogo e HLE de algumas syscalls do kernel.

use crate::bus::{Bus, IoStats, RAM_SIZE};
use crate::ee::{Cpu, Trap};
use crate::elf::Elf;
use std::sync::atomic::{AtomicBool, Ordering};

/// Por que a execução parou.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Chegou ao limite de passos pedido.
    StepLimit,
    /// Cancelado de fora.
    Cancelled,
    /// A CPU parou em algo que ainda não sabemos emular.
    Trap(Trap),
}

/// Resumo de uma execução.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunReport {
    pub executed: u64,
    pub pc: u32,
    pub stop: StopReason,
    pub syscalls: u64,
    pub io: IoStats,
}

/// PS2 (por enquanto só o EE e a memória).
#[derive(Debug, Default)]
pub struct Machine {
    pub bus: Bus,
    pub cpu: Cpu,
    syscalls: u64,
    /// Próximo id devolvido por CreateSema/CreateThread/AddIntcHandler.
    next_id: u32,
}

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
    }

    /// Carrega o ELF e aponta o PC para o ponto de entrada (boot rápido, sem BIOS).
    pub fn boot_elf(&mut self, elf: &Elf) {
        for s in &elf.segments {
            self.bus.write_bytes(s.vaddr, &s.data);
            let rest = s.mem_size.saturating_sub(s.data.len() as u32);
            self.bus
                .fill_zero(s.vaddr.wrapping_add(s.data.len() as u32), rest);
        }
        self.cpu = Cpu::new(elf.entry);
        self.cpu.set(29, (RAM_SIZE as u64) - 0x10);
    }

    /// Executa até `max_steps` instruções, ou até `cancel` virar `true`.
    pub fn run(&mut self, max_steps: u64, cancel: &AtomicBool) -> RunReport {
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

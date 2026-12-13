//! Sessão de emulação: roda o núcleo numa thread do pool e devolve um resumo para a UI.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use zeremu_core::ee::{GPR_NAMES, Trap};
use zeremu_core::elf::Elf;
use zeremu_core::{GameInfo, Machine, StopReason};

/// Limite de instruções por sessão enquanto não há vídeo nem temporização real.
pub const MAX_STEPS: u64 = 200_000_000;

/// Sessão em andamento.
#[derive(Debug)]
pub struct Session {
    pub game: GameInfo,
    pub cancel: Arc<AtomicBool>,
}

/// Resultado entregue à UI.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub serial: String,
    pub executed: u64,
    pub elapsed: Duration,
    pub summary: String,
    pub detail: Vec<String>,
    pub ok: bool,
}

/// Carrega o ELF do disco, opcionalmente a BIOS, e executa até parar.
pub fn run(game: &GameInfo, bios: Option<PathBuf>, cancel: &AtomicBool) -> Outcome {
    let started = Instant::now();
    let mut detail = Vec::new();
    let fail = |summary: String, detail: Vec<String>| Outcome {
        serial: game.serial.clone(),
        executed: 0,
        elapsed: started.elapsed(),
        summary,
        detail,
        ok: false,
    };
    let bytes = match game.read_boot_elf() {
        Ok(b) => b,
        Err(e) => {
            return fail(
                format!("não foi possível ler {}: {e}", game.cnf.boot_path),
                detail,
            );
        }
    };
    let elf = match Elf::parse(&bytes) {
        Ok(e) => e,
        Err(e) => return fail(format!("ELF inválido: {e}"), detail),
    };
    let mut m = Machine::new();
    if let Some(p) = bios {
        match zeremu_core::BiosInfo::from_file(&p) {
            Ok((info, rom)) => {
                m.load_bios(&rom);
                detail.push(format!("BIOS {} ({}) carregada", info.version, info.region));
            }
            Err(e) => detail.push(format!("BIOS ignorada: {e}")),
        }
    }
    m.boot_elf(&elf);
    detail.push(format!(
        "ELF {} carregado, entrada {:#010x}, {} segmentos",
        game.cnf.boot_path,
        elf.entry,
        elf.segments.len()
    ));
    let r = m.run(MAX_STEPS, cancel);
    let elapsed = started.elapsed();
    let mips = r.executed as f64 / elapsed.as_secs_f64().max(1e-6) / 1e6;
    detail.push(format!(
        "{} instruções em {:.2} s ({mips:.1} MIPS), {} syscalls atendidas por HLE",
        r.executed,
        elapsed.as_secs_f64(),
        r.syscalls
    ));
    detail.push(format!(
        "E/S sem emulação: {} leituras, {} escritas, último endereço {:#010x}",
        r.io.reads, r.io.writes, r.io.last_addr
    ));
    let regs: Vec<String> = [2usize, 3, 4, 5, 29, 31]
        .iter()
        .map(|&i| format!("{}={:#x}", GPR_NAMES[i], m.cpu.r(i) as u32))
        .collect();
    detail.push(format!("registradores: {}", regs.join(" ")));
    let (summary, ok) = match r.stop {
        StopReason::StepLimit => (format!("limite de {MAX_STEPS} instruções atingido"), true),
        StopReason::Cancelled => ("parado pelo usuário".to_owned(), true),
        StopReason::Trap(Trap::Syscall { pc, number }) => (
            format!("syscall {number:#x} em {pc:#010x} ainda não emulada (precisa do IOP/kernel)"),
            false,
        ),
        StopReason::Trap(Trap::Unimplemented { pc, opcode }) => (
            format!("instrução {opcode:#010x} em {pc:#010x} ainda não emulada"),
            false,
        ),
        StopReason::Trap(Trap::Break { pc }) => (format!("break em {pc:#010x}"), false),
        StopReason::Trap(Trap::Overflow { pc }) => {
            (format!("overflow aritmético em {pc:#010x}"), false)
        }
    };
    Outcome {
        serial: game.serial.clone(),
        executed: r.executed,
        elapsed,
        summary,
        detail,
        ok,
    }
}

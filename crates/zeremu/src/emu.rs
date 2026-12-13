//! Sessão de emulação: roda o núcleo numa thread do pool e devolve um resumo para a UI.
//!
//! Com BIOS configurada, liga o console de verdade (EE + IOP) com o disco na bandeja e roda até
//! o usuário parar; o texto que o console escreve vai para o registro. Sem BIOS, carrega o ELF
//! do jogo direto na RAM (modo HLE, para testes).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zeremu_core::ee::{GPR_NAMES, Trap};
use zeremu_core::elf::Elf;
use zeremu_core::{
    BiosInfo, Frame, GameInfo, IsoFile, MEMCARD_SIZE, Machine, Memcard, PadInput, StopReason,
};
use zeremu_input::PadState;

/// Instruções do EE por fatia no modo BIOS (entre leituras do console, da tela e do
/// cancelamento); ~1/5 de quadro.
const BIOS_SLICE: u64 = 1_000_000;

/// Linhas de texto do console emulado esperando a UI.
pub type Console = Arc<Mutex<Vec<String>>>;

/// Último quadro do GS esperando a UI.
pub type Screen = Arc<Mutex<Option<Frame>>>;

/// Intervalo mínimo entre gravações do memory card no disco.
const MEMCARD_FLUSH: Duration = Duration::from_secs(2);

/// Opções de uma sessão.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Pula o menu da BIOS.
    pub fast_boot: bool,
    /// Imagem do memory card da entrada 1 (criada vazia se não existe); `None` = sem cartão.
    pub memcard: Option<PathBuf>,
}

/// Estado do controle da porta 1 que a UI manda para o núcleo.
pub type PadLink = Arc<Mutex<PadInput>>;

/// Converte o estado lido do host para o formato do núcleo (mesma ordem de bits).
#[must_use]
pub fn pad_input(s: &PadState) -> PadInput {
    PadInput {
        buttons: s.buttons,
        lx: s.left.x,
        ly: s.left.y,
        rx: s.right.x,
        ry: s.right.y,
    }
}

/// Limite de instruções por sessão enquanto não há vídeo nem temporização real.
pub const MAX_STEPS: u64 = 200_000_000;

/// Sessão em andamento.
#[derive(Debug)]
pub struct Session {
    pub game: GameInfo,
    pub cancel: Arc<AtomicBool>,
    pub console: Console,
    pub screen: Screen,
    pub pad: PadLink,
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

/// Junta bytes do console em linhas completas, com o nome do processador na frente.
#[derive(Default)]
struct LineSplitter {
    partial: String,
}

impl LineSplitter {
    fn feed(&mut self, who: &str, text: &str, out: &mut Vec<String>) {
        self.partial.push_str(text);
        while let Some(i) = self.partial.find('\n') {
            let line: String = self.partial.drain(..=i).collect();
            let line = line.trim_end();
            if !line.is_empty() {
                out.push(format!("{who}: {line}"));
            }
        }
    }
}

/// NVRAM ao lado da BIOS (`scph39001.NVM` para `scph39001.bin`), se existir.
fn find_nvm(bios: &Path) -> Option<(PathBuf, Vec<u8>)> {
    ["NVM", "nvm"].iter().find_map(|ext| {
        let p = bios.with_extension(ext);
        std::fs::read(&p).ok().map(|d| (p, d))
    })
}

/// Liga o console pela BIOS com o disco na bandeja e roda até o usuário parar.
/// Canais entre a sessão e a UI.
#[derive(Clone, Copy)]
struct Links<'a> {
    cancel: &'a AtomicBool,
    console: &'a Mutex<Vec<String>>,
    screen: &'a Mutex<Option<Frame>>,
    pad: &'a Mutex<PadInput>,
}

fn run_bios(
    game: &GameInfo,
    (info, rom, bios_path): (&BiosInfo, &[u8], &Path),
    links: &Links<'_>,
    opts: &Options,
    mut detail: Vec<String>,
) -> Outcome {
    let Links {
        cancel,
        console,
        screen,
        pad,
    } = *links;
    let started = Instant::now();
    let mut m = Machine::new();
    m.load_bios(rom);
    match find_nvm(bios_path) {
        Some((p, d)) => {
            m.load_nvm(&d);
            detail.push(format!("NVRAM {} carregada", p.display()));
        }
        None => detail.push("sem NVRAM ao lado da BIOS; usando uma vazia".to_owned()),
    }
    match std::fs::File::open(&game.path) {
        Ok(f) => m.insert_disc(Box::new(IsoFile(f))),
        Err(e) => detail.push(format!("disco não inserido: {e}")),
    }
    if let Some(p) = &opts.memcard {
        detail.push(insert_memcard(&mut m, p));
    }
    if opts.fast_boot {
        match game.read_boot_elf().map(|b| Elf::parse(&b)) {
            Ok(Ok(elf)) => detail.push(if m.fast_boot(elf) {
                format!("boot rápido: {} no lugar do menu", game.cnf.boot_path)
            } else {
                "BIOS sem OSDSYS; boot rápido ignorado".to_owned()
            }),
            Ok(Err(e)) => detail.push(format!("ELF inválido, indo pelo menu: {e}")),
            Err(e) => detail.push(format!("ELF ilegível, indo pelo menu: {e}")),
        }
    }
    m.boot_bios(info.region == "Europa");
    m.enable_video();
    let audio = match crate::audio::AudioOut::open() {
        Ok(a) => Some(a),
        Err(e) => {
            detail.push(format!("sem som: {e}"));
            None
        }
    };
    let mut samples = Vec::new();
    let (mut ee, mut iop) = (LineSplitter::default(), LineSplitter::default());
    let mut executed = 0;
    let mut flushed = Instant::now();
    let r = loop {
        if let Ok(p) = pad.lock() {
            m.set_pad(0, Some(*p));
        }
        let r = m.run(BIOS_SLICE, cancel);
        executed += r.executed;
        m.take_audio(&mut samples);
        if let Some(a) = &audio {
            a.push(&samples);
        }
        samples.clear();
        let (e, i) = m.take_tty();
        let mut lines = Vec::new();
        ee.feed("EE", &e, &mut lines);
        iop.feed("IOP", &i, &mut lines);
        if !lines.is_empty()
            && let Ok(mut c) = console.lock()
        {
            c.extend(lines);
        }
        if let Some(f) = m.take_frame()
            && let Ok(mut s) = screen.lock()
        {
            *s = Some(f);
        }
        if flushed.elapsed() >= MEMCARD_FLUSH {
            flushed = Instant::now();
            flush_memcard(&mut m, opts, &mut detail);
        }
        if r.stop != StopReason::StepLimit {
            break r;
        }
    };
    flush_memcard(&mut m, opts, &mut detail);
    let elapsed = started.elapsed();
    let mips = executed as f64 / elapsed.as_secs_f64().max(1e-6) / 1e6;
    detail.push(format!(
        "{executed} instruções do EE em {:.1} s ({mips:.1} MIPS), {} quadros, {} syscalls",
        elapsed.as_secs_f64(),
        r.frames,
        r.syscalls
    ));
    detail.push(format!(
        "parou com EE em {:#010x} e IOP em {:#010x}; {}{} registradores de E/S ainda sem emulação",
        r.pc,
        r.iop_pc,
        m.bus.unknown_io.len(),
        if m.bus.unknown_io.len() >= 512 { "+" } else { "" }
    ));
    let (prims, pixels) = m.gs_stats();
    detail.push(format!(
        "GS: {prims} primitivas, {pixels} pixels; {}",
        m.vif_stats()
    ));
    let (summary, ok) = describe(r.stop);
    Outcome {
        serial: game.serial.clone(),
        executed,
        elapsed,
        summary,
        detail,
        ok,
    }
}

/// Põe na entrada 1 o cartão gravado em `path`, ou um vazio se o arquivo não existe.
fn insert_memcard(m: &mut Machine, path: &Path) -> String {
    let (card, note) = match std::fs::read(path) {
        Ok(d) => match Memcard::from_image(d) {
            Some(c) => (c, format!("memory card {} na entrada 1", path.display())),
            None => {
                return format!(
                    "memory card {} ignorado: não tem {MEMCARD_SIZE} bytes",
                    path.display()
                );
            }
        },
        Err(_) => (
            Memcard::blank(),
            format!(
                "memory card novo na entrada 1 (sem formatar); será gravado em {}",
                path.display()
            ),
        ),
    };
    m.set_memcard(0, Some(card));
    note
}

/// Grava o memory card no disco se ele mudou.
fn flush_memcard(m: &mut Machine, opts: &Options, detail: &mut Vec<String>) {
    let (Some(path), Some(card)) = (&opts.memcard, m.memcard_mut(0)) else {
        return;
    };
    if !card.take_dirty() {
        return;
    }
    let saved = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, card.image()));
    if let Err(e) = saved {
        detail.push(format!(
            "falha ao gravar o memory card {}: {e}",
            path.display()
        ));
    }
}

fn describe(stop: StopReason) -> (String, bool) {
    match stop {
        StopReason::StepLimit => (format!("limite de {MAX_STEPS} instruções atingido"), true),
        StopReason::Cancelled | StopReason::Breakpoint => ("parado pelo usuário".to_owned(), true),
        StopReason::Trap(Trap::Syscall { pc, number }) => (
            format!("syscall {number:#x} em {pc:#010x} ainda não emulada (use uma BIOS)"),
            false,
        ),
        StopReason::Trap(Trap::Unimplemented { pc, opcode }) => (
            format!("instrução {opcode:#010x} do EE em {pc:#010x} ainda não emulada"),
            false,
        ),
        StopReason::Iop(t) => (
            format!(
                "instrução {:#010x} do IOP em {:#010x} ainda não emulada",
                t.opcode, t.pc
            ),
            false,
        ),
        StopReason::Trap(Trap::Break { pc }) => (format!("break em {pc:#010x}"), false),
        StopReason::Trap(Trap::Overflow { pc }) => {
            (format!("overflow aritmético em {pc:#010x}"), false)
        }
    }
}

/// Executa o jogo: pela BIOS se houver uma válida, senão pelo ELF direto.
pub fn run(
    game: &GameInfo,
    bios: Option<PathBuf>,
    cancel: &AtomicBool,
    console: &Mutex<Vec<String>>,
    screen: &Mutex<Option<Frame>>,
    pad: &Mutex<PadInput>,
    opts: &Options,
) -> Outcome {
    let started = Instant::now();
    let mut detail = Vec::new();
    if let Some(p) = &bios {
        match BiosInfo::from_file(p) {
            Ok((info, rom)) => {
                detail.push(format!(
                    "BIOS {} ({}) carregada; ligando o console com o disco na bandeja",
                    info.version, info.region
                ));
                let links = Links {
                    cancel,
                    console,
                    screen,
                    pad,
                };
                return run_bios(game, (&info, &rom, p), &links, opts, detail);
            }
            Err(e) => detail.push(format!("BIOS ignorada: {e}")),
        }
    }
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
    let (summary, ok) = describe(r.stop);
    Outcome {
        serial: game.serial.clone(),
        executed: r.executed,
        elapsed,
        summary,
        detail,
        ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "precisa de ZEREMU_BIOS e ZEREMU_ROMS"]
    fn bios_session_streams_console_and_stops() {
        let bios = PathBuf::from(std::env::var("ZEREMU_BIOS").expect("ZEREMU_BIOS"));
        let roms = std::env::var("ZEREMU_ROMS").expect("ZEREMU_ROMS");
        let (games, _) = zeremu_core::disc::scan_dir(Path::new(&roms));
        let game = games.first().expect("algum jogo");
        let cancel = Arc::new(AtomicBool::new(false));
        let stopper = {
            let c = cancel.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(4));
                c.store(true, std::sync::atomic::Ordering::Relaxed);
            })
        };
        let console = Mutex::new(Vec::new());
        let screen = Mutex::new(None);
        let pad = Mutex::new(PadInput::default());
        let opts = Options {
            fast_boot: true,
            memcard: None,
        };
        let out = run(game, Some(bios), &cancel, &console, &screen, &pad, &opts);
        stopper.join().expect("thread");
        let lines = console.into_inner().expect("lock");
        for l in out.detail.iter().chain(&lines) {
            eprintln!("{l}");
        }
        assert!(out.ok, "{}", out.summary);
        assert!(lines.iter().any(|l| l.contains("Initialize Done")));
        let f = screen.into_inner().expect("lock").expect("algum quadro");
        assert!(
            f.width >= 256 && f.height >= 192,
            "{}x{}",
            f.width,
            f.height
        );
    }
}

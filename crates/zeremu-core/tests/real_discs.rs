//! Teste com imagens reais. Rode com `ZEREMU_ROMS=D:\jogos\PS2 cargo test -p zeremu-core -- --ignored --nocapture`.
use std::sync::atomic::AtomicBool;
use zeremu_core::{Machine, disc, elf::Elf};

#[test]
#[ignore = "precisa de ISOs reais em ZEREMU_ROMS"]
fn probes_and_boots_real_discs() {
    let dir = std::env::var("ZEREMU_ROMS").expect("defina ZEREMU_ROMS");
    let (games, errors) = disc::scan_dir(std::path::Path::new(&dir));
    for (p, e) in &errors {
        eprintln!("erro em {}: {e}", p.display());
    }
    assert!(!games.is_empty(), "nenhum jogo encontrado");
    for g in games {
        eprintln!(
            "{} | {} | {} | boot {}",
            g.title, g.serial, g.region, g.cnf.boot_path
        );
        let elf = Elf::parse(&g.read_boot_elf().expect("elf")).expect("parse");
        let mut m = Machine::new();
        m.boot_elf(&elf);
        let r = m.run(5_000_000, &AtomicBool::new(false));
        eprintln!(
            "  entry {:#010x}: {} instruções, parou em {:#010x}: {:?}",
            elf.entry, r.executed, r.pc, r.stop
        );
    }
}

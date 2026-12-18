//! Liga o console pela BIOS e mostra o console de texto:
//! `cargo run --release -p zeremu-core --example bios -- <bios.bin> [milhões de instruções] [nvm]`.
use std::sync::atomic::AtomicBool;
use zeremu_core::Machine;

/// Salva um quadro como PPM binário (simples de abrir em qualquer visualizador).
fn save_ppm(f: &zeremu_core::Frame, path: &str) -> std::io::Result<()> {
    let mut out = format!("P6\n{} {}\n255\n", f.width, f.height).into_bytes();
    for px in f.rgba.as_chunks::<4>().0 {
        out.extend_from_slice(&px[..3]);
    }
    std::fs::write(path, out)
}

/// Lista `milhão:valor` em hexadecimal, separada por vírgulas (`ZEREMU_PAD`, `ZEREMU_SNAP`).
fn schedule(var: &str) -> Vec<(u64, u32)> {
    std::env::var(var)
        .unwrap_or_default()
        .split(',')
        .filter_map(|p| {
            let (at, v) = p.split_once(':').unwrap_or((p, "0"));
            Some((at.parse().ok()?, u32::from_str_radix(v, 16).ok()?))
        })
        .collect()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or("uso: bios <bios.bin> [milhões] [nvm]")?;
    let millions: u64 = args.next().map_or(Ok(200), |s| s.parse())?;
    let rom = std::fs::read(&path)?;
    let mut m = Machine::new();
    m.load_bios(&rom);
    if let Some(nvm) = args.next() {
        m.load_nvm(&std::fs::read(nvm)?);
    }
    if let Some(iso) = args.next() {
        m.insert_disc(Box::new(zeremu_core::IsoFile(std::fs::File::open(&iso)?)));
        // `ZEREMU_FASTBOOT=1`: pula o menu e carrega o ELF do disco no lugar do OSDSYS.
        if std::env::var_os("ZEREMU_FASTBOOT").is_some() {
            let game = zeremu_core::GameInfo::probe(std::path::Path::new(&iso))?;
            let elf = zeremu_core::elf::Elf::parse(&game.read_boot_elf()?)?;
            println!(
                "boot rápido: {} entrada {:#x}",
                game.cnf.boot_path, elf.entry
            );
            m.fast_boot(elf);
        }
    }
    let info = zeremu_core::BiosInfo::identify(&rom)?;
    println!("BIOS {} ({}) {}", info.version, info.region, info.date);
    m.boot_bios(false);
    // `ZEREMU_MC=arquivo.ps2`: memory card na entrada 1 (criado vazio se não existe; salvo no fim).
    let mc_path = std::env::var("ZEREMU_MC").ok();
    if let Some(p) = &mc_path {
        let card = std::fs::read(p)
            .ok()
            .and_then(zeremu_core::Memcard::from_image)
            .unwrap_or_default();
        m.set_memcard(0, Some(card));
    }
    let mut total = 0;
    // `ZEREMU_LOAD=estado.bin`: continua de um savestate (o milhão gravado nele vira o ponto de
    // partida; disco e memory card são os desta execução).
    if let Ok(p) = std::env::var("ZEREMU_LOAD") {
        let data = std::fs::read(&p)?;
        let (head, state) = data.split_at_checked(8).ok_or("savestate truncado")?;
        total = u64::from_le_bytes(head.try_into()?);
        m.load_state(state)?;
        println!("savestate {p} carregado em {total}M");
    }
    // `ZEREMU_SAVE=estado.bin@15000`: grava um savestate ao chegar no milhão indicado.
    let save_at = std::env::var("ZEREMU_SAVE").ok().and_then(|v| {
        let (file, at) = v.rsplit_once('@')?;
        Some((file.to_owned(), at.parse::<u64>().ok()?))
    });
    m.break_on_syscall = std::env::var("ZEREMU_BREAK_SYSCALL")
        .ok()
        .and_then(|v| u32::from_str_radix(&v, 16).ok());
    m.break_at_pc = std::env::var("ZEREMU_BREAK_PC")
        .ok()
        .and_then(|v| u32::from_str_radix(&v, 16).ok());
    m.watch_io(
        std::env::var("ZEREMU_WATCH")
            .ok()
            .and_then(|v| u32::from_str_radix(&v, 16).ok()),
    );
    m.enable_video();
    let (mut lit, mut dark) = (0u32, 0u32);
    let mut last = None;
    let cancel = AtomicBool::new(false);
    let t = std::time::Instant::now();
    let mut audio: Vec<[i16; 2]> = Vec::new();
    // `ZEREMU_PAD=2800:40,2810:0`: botões (bits do protocolo) a partir do milhão indicado.
    let pad = schedule("ZEREMU_PAD");
    // `ZEREMU_SNAP=2800,2900`: salva o último quadro em `snap-<milhão>.ppm`.
    let snaps = schedule("ZEREMU_SNAP");
    while total < millions {
        if let Some(&(_, b)) = pad.iter().find(|(at, _)| *at == total) {
            m.set_pad(
                0,
                Some(zeremu_core::PadInput {
                    buttons: b as u16,
                    ..Default::default()
                }),
            );
        }
        let r = m.run(1_000_000, &cancel);
        m.take_audio(&mut audio);
        total += 1;
        if let Some((file, at)) = &save_at
            && *at == total
        {
            let mut out = total.to_le_bytes().to_vec();
            out.extend(m.save_state()?);
            std::fs::write(file, &out)?;
            println!("savestate gravado em {file} ({total}M, {} MiB)", out.len() >> 20);
        }
        if snaps.iter().any(|(at, _)| *at == total)
            && let Some(f) = &last
        {
            save_ppm(f, &format!("snap-{total}.ppm"))?;
        }
        if let Some(f) = m.take_frame() {
            if f.rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0] | p[1] | p[2] != 0)
            {
                lit += 1;
            } else {
                dark += 1;
            }
            last = Some(f);
        }
        let (ee, iop) = m.take_tty();
        if !ee.is_empty() {
            print!("{ee}");
        }
        if !iop.is_empty() {
            print!("{iop}");
        }
        if r.stop == zeremu_core::StopReason::Breakpoint && m.break_at_pc.is_none() {
            println!(
                "W {total}M v={:08x} pc={:08x} ra={:08x} regs={:x?}",
                m.watch_value(),
                m.cpu.pc,
                m.cpu.r(31) as u32,
                &m.cpu.gpr.map(|r| r as u32)[2..8]
            );
            continue;
        }
        if total % 50 == 0 || r.stop != zeremu_core::StopReason::StepLimit {
            println!(
                "-- {total}M: EE {:#010x} IOP {:#010x} quadros {} syscalls {} ({:.1}s) {:?}",
                r.pc,
                r.iop_pc,
                r.frames,
                r.syscalls,
                t.elapsed().as_secs_f64(),
                r.stop
            );
        }
        if r.stop != zeremu_core::StopReason::StepLimit {
            let h = &m.cpu.history;
            let at = (m.cpu.cycles & 63) as usize;
            let seq: Vec<String> = (0..64).map(|i| format!("{:x}", h[(at + i) & 63])).collect();
            println!("últimos PCs do EE: {}", seq.join(" "));
            println!("EE regs: {:x?}", m.cpu.gpr.map(|r| r as u32));
            if let Ok(n) = std::env::var("ZEREMU_TRACE") {
                let n: usize = n.parse()?;
                for _ in 0..n {
                    let pc = m.cpu.pc;
                    let op = m.bus.read32(pc);
                    println!(
                        "T {pc:08x} {op:08x} v0={:x} v1={:x} a0={:x} sp={:x} ra={:x} k0={:x} k1={:x}",
                        m.cpu.r(2) as u32,
                        m.cpu.r(3) as u32,
                        m.cpu.r(4) as u32,
                        m.cpu.r(29) as u32,
                        m.cpu.r(31) as u32,
                        m.cpu.r(26) as u32,
                        m.cpu.r(27) as u32
                    );
                    match m.cpu.step(&mut m.bus) {
                        Ok(()) => {}
                        Err(zeremu_core::ee::Trap::Syscall { .. }) => m.cpu.exception(8),
                        Err(e) => {
                            println!("{e:?}");
                            break;
                        }
                    }
                    if m.cpu.pc == 0 {
                        break;
                    }
                }
            }
            break;
        }
    }
    let loud = audio.iter().filter(|s| s[0] != 0 || s[1] != 0).count();
    println!(
        "áudio: {} amostras ({:.1} s), {loud} não silenciosas, ADMA {:?}",
        audio.len(),
        audio.len() as f64 / 48_000.0,
        m.adma_blocks()
    );
    // `ZEREMU_WAV=saida.wav`: grava o áudio gerado.
    if let Ok(path) = std::env::var("ZEREMU_WAV") {
        let data: Vec<u8> = audio.iter().flatten().flat_map(|s| s.to_le_bytes()).collect();
        let mut wav = Vec::with_capacity(44 + data.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        for v in [16u32, 0x0002_0001, 48_000, 48_000 * 4, 0x0010_0004] {
            wav.extend_from_slice(&v.to_le_bytes());
        }
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        std::fs::write(&path, wav)?;
        println!("áudio salvo em {path}");
    }
    // `ZEREMU_RAMDUMP=arquivo`: grava os 32 MiB de RAM do EE.
    if let Ok(path) = std::env::var("ZEREMU_RAMDUMP") {
        let ram: Vec<u8> = (0..0x200_0000u32 / 4)
            .flat_map(|i| m.bus.read32(i * 4).to_le_bytes())
            .collect();
        std::fs::write(&path, ram)?;
    }
    println!("syscalls: {:x?}", m.syscall_hist);
    let (prims, pixels) = m.gs_stats();
    println!("{}", m.gs_debug());
    println!("quadros no vblank (amostrados): {lit} com imagem, {dark} pretos");
    println!("comandos VIF1: {:x?}", m.vif_cmds());
    println!("GS: {prims} primitivas, {pixels} pixels; {}", m.vif_stats());
    if let Ok(path) = std::env::var("ZEREMU_FRAME") {
        let fb = std::env::var("ZEREMU_FBP")
            .ok()
            .and_then(|v| u32::from_str_radix(&v, 16).ok());
        match fb.map(|p| m.read_fb(p, 10, 640, 256)).or(last) {
            Some(f) => {
                save_ppm(&f, &path)?;
                println!("quadro {}x{} salvo em {path}", f.width, f.height);
            }
            None => println!("GS sem saída de vídeo ligada"),
        }
    }
    println!("{}", m.debug_state());
    if std::env::var_os("ZEREMU_EVENTS").is_some() {
        for e in m.debug_events() {
            println!("  {e}");
        }
    }
    if std::env::var_os("ZEREMU_SAMPLE").is_some() {
        let mut hist = std::collections::BTreeMap::<u32, u32>::new();
        let mut ee = std::collections::BTreeMap::<u32, u32>::new();
        for _ in 0..4000 {
            m.run(997, &cancel);
            *hist.entry(m.iop.pc).or_default() += 1;
            *ee.entry(m.cpu.pc).or_default() += 1;
        }
        let mut v: Vec<_> = hist.into_iter().collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1));
        println!("PCs do IOP: {:x?}", &v[..v.len().min(20)]);
        let mut v: Vec<_> = ee.into_iter().collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1));
        println!("PCs do EE: {:x?}", &v[..v.len().min(12)]);
        println!("IOP regs: {:x?}", m.iop.gpr);
        if let Ok(r) = std::env::var("ZEREMU_DUMP") {
            for part in r.split(',') {
                let (iop, a) = part.strip_prefix('i').map_or((false, part), |x| (true, x));
                let a = u32::from_str_radix(a, 16)?;
                for i in 0..24 {
                    let addr = a + 4 * i;
                    let w = if iop {
                        m.bus.iop_read32(addr)
                    } else {
                        m.bus.read32(addr)
                    };
                    println!("{}{addr:08x}: {w:08x}", if iop { "i" } else { "" });
                }
            }
        }
    }
    if std::env::var_os("ZEREMU_IOPMODS").is_some() {
        // Procura nomes de módulos conhecidos na RAM do IOP.
        let ram: Vec<u8> = (0..0x20_0000u32 / 4)
            .flat_map(|i| m.bus.iop_read32(i * 4).to_le_bytes())
            .collect();
        for name in [
            "sio2man", "padman", "mcman", "SIO2MAN", "PADMAN", "MCMAN", "xpadman", "XPADMAN",
        ] {
            let hits: Vec<_> = ram
                .windows(name.len())
                .enumerate()
                .filter(|(_, w)| *w == name.as_bytes())
                .map(|(i, _)| format!("{i:x}"))
                .take(6)
                .collect();
            println!("IOP {name}: {hits:?}");
        }
        // Caminhos de módulos (.IRX) citados na RAM do EE.
        let ee: Vec<u8> = (0..0x200_0000u32 / 4)
            .flat_map(|i| m.bus.read32(i * 4).to_le_bytes())
            .collect();
        let mut seen = std::collections::BTreeSet::new();
        for (i, _) in ee
            .windows(4)
            .enumerate()
            .filter(|(_, w)| w.eq_ignore_ascii_case(b".IRX"))
        {
            let start = ee[..i]
                .iter()
                .rposition(|&b| !(0x20..0x7F).contains(&b))
                .map_or(0, |p| p + 1);
            seen.insert(String::from_utf8_lossy(&ee[start..i + 4]).into_owned());
        }
        println!("EE IRX: {seen:?}");
    }
    println!("E/S desconhecida ({} endereços):", m.bus.unknown_io.len());
    for (a, n) in m
        .bus
        .unknown_io
        .iter()
        .filter(|(a, _)| (**a >> 24) != 0x1E)
        .take(120)
    {
        print!("{a:08x}:{n} ");
    }
    println!();
    if let Some(p) = &mc_path
        && let Some(c) = m.memcard_mut(0)
        && c.take_dirty()
    {
        std::fs::write(p, c.image())?;
        println!("memory card salvo em {p}");
    }
    if let Some(c) = m.memcard_mut(0) {
        match ps2_memcard::MemoryCard::parse(c.image()).and_then(|card| card.saves()) {
            Ok(saves) => {
                for s in saves {
                    let files: Vec<_> = s.files.iter().map(|f| format!("{} ({}B)", f.name, f.data.len())).collect();
                    println!("save {}: {}", s.name, files.join(", "));
                }
            }
            Err(e) => println!("memory card sem sistema de arquivos legível: {e}"),
        }
    }
    Ok(())
}

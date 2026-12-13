//! Mostra as primeiras palavras do ELF de boot: `cargo run -p zeremu-core --example dump -- <iso> [n]`.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or("uso: dump <iso> [n]")?;
    let n: usize = args.next().map_or(Ok(16), |s| s.parse())?;
    let g = zeremu_core::GameInfo::probe(std::path::Path::new(&path))?;
    let elf = zeremu_core::elf::Elf::parse(&g.read_boot_elf()?)?;
    let seg = elf
        .segments
        .iter()
        .find(|s| (s.vaddr..s.vaddr + s.data.len() as u32).contains(&elf.entry))
        .ok_or("entry fora")?;
    let off = (elf.entry - seg.vaddr) as usize;
    for (i, w) in seg.data[off..]
        .as_chunks::<4>()
        .0
        .iter()
        .take(n)
        .enumerate()
    {
        println!(
            "{:#010x}: {:08x}",
            elf.entry as usize + i * 4,
            u32::from_le_bytes(*w)
        );
    }
    Ok(())
}

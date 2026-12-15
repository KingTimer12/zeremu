//! Leitura de executáveis ELF32 little-endian MIPS (formato do boot dos jogos).

use crate::error::{Error, Result};

const PT_LOAD: u32 = 1;
const EM_MIPS: u16 = 8;

/// Segmento carregável.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Segment {
    pub vaddr: u32,
    /// Bytes do arquivo (o resto até `mem_size` é zero).
    pub data: Vec<u8>,
    pub mem_size: u32,
}

/// ELF já interpretado.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Elf {
    pub entry: u32,
    pub segments: Vec<Segment>,
}

fn u16_at(b: &[u8], o: usize) -> Result<u16> {
    b.get(o..o + 2)
        .and_then(|s| s.try_into().ok())
        .map(u16::from_le_bytes)
        .ok_or(Error::InvalidElf("truncado"))
}

fn u32_at(b: &[u8], o: usize) -> Result<u32> {
    b.get(o..o + 4)
        .and_then(|s| s.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or(Error::InvalidElf("truncado"))
}

impl Elf {
    /// Interpreta os bytes de um ELF.
    ///
    /// # Errors
    /// [`Error::InvalidElf`] para assinatura, classe, máquina ou tabelas inválidas.
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.get(..4) != Some(b"\x7fELF") {
            return Err(Error::InvalidElf("assinatura ausente"));
        }
        if b[4] != 1 || b[5] != 1 {
            return Err(Error::InvalidElf("esperado ELF32 little-endian"));
        }
        if u16_at(b, 18)? != EM_MIPS {
            return Err(Error::InvalidElf("máquina não é MIPS"));
        }
        let entry = u32_at(b, 24)?;
        let phoff = u32_at(b, 28)? as usize;
        let phentsize = usize::from(u16_at(b, 42)?);
        let phnum = usize::from(u16_at(b, 44)?);
        let mut segments = Vec::with_capacity(phnum);
        for i in 0..phnum {
            let p = phoff + i * phentsize;
            if u32_at(b, p)? != PT_LOAD {
                continue;
            }
            let offset = u32_at(b, p + 4)? as usize;
            let vaddr = u32_at(b, p + 8)?;
            let filesz = u32_at(b, p + 16)? as usize;
            let mem_size = u32_at(b, p + 20)?;
            let data = b
                .get(offset..offset + filesz)
                .ok_or(Error::InvalidElf("segmento fora do arquivo"))?
                .to_vec();
            segments.push(Segment {
                vaddr,
                data,
                mem_size,
            });
        }
        Ok(Self { entry, segments })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// ELF com um segmento PT_LOAD contendo `code` em `vaddr`.
    pub(crate) fn build_elf(vaddr: u32, code: &[u32]) -> Vec<u8> {
        let mut b = vec![0u8; 0x54];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 1;
        b[5] = 1;
        b[18..20].copy_from_slice(&EM_MIPS.to_le_bytes());
        b[24..28].copy_from_slice(&vaddr.to_le_bytes());
        b[28..32].copy_from_slice(&0x34u32.to_le_bytes());
        b[42..44].copy_from_slice(&32u16.to_le_bytes());
        b[44..46].copy_from_slice(&1u16.to_le_bytes());
        let size = (code.len() * 4) as u32;
        let ph = 0x34;
        b[ph..ph + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
        b[ph + 4..ph + 8].copy_from_slice(&0x54u32.to_le_bytes());
        b[ph + 8..ph + 12].copy_from_slice(&vaddr.to_le_bytes());
        b[ph + 16..ph + 20].copy_from_slice(&size.to_le_bytes());
        b[ph + 20..ph + 24].copy_from_slice(&(size + 16).to_le_bytes());
        for w in code {
            b.extend_from_slice(&w.to_le_bytes());
        }
        b
    }

    #[test]
    fn parses_load_segment() {
        let elf = Elf::parse(&build_elf(0x0010_0000, &[0x2408_0005])).expect("elf");
        assert_eq!(elf.entry, 0x0010_0000);
        assert_eq!(elf.segments.len(), 1);
        assert_eq!(elf.segments[0].data, 0x2408_0005u32.to_le_bytes());
        assert_eq!(elf.segments[0].mem_size, 20);
    }

    #[test]
    fn rejects_garbage() {
        assert!(Elf::parse(b"nope").is_err());
    }
}

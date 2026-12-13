//! Validação e identificação de dumps de BIOS do PS2.

use crate::error::{Error, Result};
use std::path::Path;

/// Tamanho da ROM principal (rom0).
pub const BIOS_SIZE: usize = 4 * 1024 * 1024;

/// Dados lidos do arquivo `ROMVER` dentro da BIOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BiosInfo {
    /// Versão, ex.: `1.60`.
    pub version: String,
    /// Região, ex.: `Europa`.
    pub region: &'static str,
    /// Data de compilação `AAAA-MM-DD`.
    pub date: String,
}

impl BiosInfo {
    /// Identifica uma imagem de BIOS já carregada.
    ///
    /// # Errors
    /// [`Error::InvalidBios`] se o tamanho ou o diretório ROMDIR não baterem.
    pub fn identify(rom: &[u8]) -> Result<Self> {
        if rom.len() != BIOS_SIZE {
            return Err(Error::InvalidBios("tamanho diferente de 4 MiB"));
        }
        let romver =
            find_romdir_file(rom, b"ROMVER").ok_or(Error::InvalidBios("ROMVER não encontrado"))?;
        parse_romver(romver)
    }

    /// Lê e identifica um arquivo de BIOS.
    ///
    /// # Errors
    /// E/S ou BIOS inválida.
    pub fn from_file(path: &Path) -> Result<(Self, Vec<u8>)> {
        let rom = std::fs::read(path).map_err(Error::io(path))?;
        Ok((Self::identify(&rom)?, rom))
    }
}

/// Procura um arquivo no ROMDIR (tabela de 16 bytes por entrada que começa em `RESET`).
pub(crate) fn find_romdir_file<'a>(rom: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let start = rom.windows(6).position(|w| w == b"RESET\0")?;
    let mut data_off = 0usize;
    for entry in rom[start..].as_chunks::<16>().0 {
        let ename = &entry[..10];
        if ename[0] == 0 {
            return None;
        }
        let size = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
        let nlen = ename.iter().position(|&b| b == 0).unwrap_or(10);
        if &ename[..nlen] == name {
            return rom.get(data_off..data_off + size);
        }
        // Arquivos são alinhados em 16 bytes.
        data_off += size.div_ceil(16) * 16;
    }
    None
}

fn parse_romver(data: &[u8]) -> Result<BiosInfo> {
    // Formato: VVVVRTAAAAMMDD, ex.: 0160EC20010704
    let s = std::str::from_utf8(data.get(..14).ok_or(Error::InvalidBios("ROMVER curto"))?)
        .map_err(|_| Error::InvalidBios("ROMVER não é texto"))?;
    let major: u32 = s[0..2]
        .parse()
        .map_err(|_| Error::InvalidBios("versão ilegível"))?;
    let minor = &s[2..4];
    let region = match &s[4..5] {
        "J" => "Japão",
        "A" => "América",
        "E" => "Europa",
        "H" => "Ásia",
        "C" => "China",
        "T" => "Kit de teste",
        "X" => "QA",
        _ => "Desconhecida",
    };
    Ok(BiosInfo {
        version: format!("{major}.{minor}"),
        region,
        date: format!("{}-{}-{}", &s[6..10], &s[10..12], &s[12..14]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_rom() -> Vec<u8> {
        let mut rom = vec![0u8; BIOS_SIZE];
        // RESET (tamanho 0x40, contém a própria tabela), ROMDIR (0x30), ROMVER (16)
        let mut table = Vec::new();
        for (name, size) in [(&b"RESET"[..], 0x40u32), (b"ROMDIR", 0x30), (b"ROMVER", 16)] {
            let mut e = [0u8; 16];
            e[..name.len()].copy_from_slice(name);
            e[12..16].copy_from_slice(&size.to_le_bytes());
            table.extend_from_slice(&e);
        }
        rom[0x10..0x10 + table.len()].copy_from_slice(&table);
        rom[0x70..0x70 + 14].copy_from_slice(b"0160EC20010704");
        rom
    }

    #[test]
    fn identifies_romver() {
        let info = BiosInfo::identify(&fake_rom()).expect("bios");
        assert_eq!(info.version, "1.60");
        assert_eq!(info.region, "Europa");
        assert_eq!(info.date, "2001-07-04");
    }

    #[test]
    fn wrong_size_rejected() {
        assert!(matches!(
            BiosInfo::identify(&[0u8; 16]),
            Err(Error::InvalidBios(_))
        ));
    }
}

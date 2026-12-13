//! Identificação de jogos de PS2 a partir da imagem do disco.

use crate::error::{Error, Result};
use crate::iso::{Iso, strip_version};
use std::fmt;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

/// Região deduzida do prefixo do serial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Region {
    NtscU,
    NtscJ,
    Pal,
    NtscK,
    NtscC,
    Unknown,
}

impl Region {
    /// Região pelo prefixo de 4 letras (`SLUS`, `SCES`, ...).
    #[must_use]
    pub fn from_serial(serial: &str) -> Self {
        match serial.get(..4).map(str::to_ascii_uppercase).as_deref() {
            Some("SLUS" | "SCUS" | "PBPX") => Self::NtscU,
            Some("SLPS" | "SLPM" | "SCPS" | "SCAJ" | "SLAJ" | "SCPM") => Self::NtscJ,
            Some("SLES" | "SCES" | "SCED") => Self::Pal,
            Some("SLKA" | "SCKA") => Self::NtscK,
            Some("SCCS" | "SLCS") => Self::NtscC,
            _ => Self::Unknown,
        }
    }
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NtscU => "NTSC-U",
            Self::NtscJ => "NTSC-J",
            Self::Pal => "PAL",
            Self::NtscK => "NTSC-K",
            Self::NtscC => "NTSC-C",
            Self::Unknown => "?",
        })
    }
}

/// Conteúdo relevante do `SYSTEM.CNF`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemCnf {
    /// Caminho do ELF no disco, ex.: `SLUS_210.37`.
    pub boot_path: String,
    pub version: Option<String>,
    pub video_mode: Option<String>,
}

impl SystemCnf {
    /// Interpreta o texto do arquivo.
    ///
    /// # Errors
    /// [`Error::NoBoot2`] se não houver `BOOT2` (discos de PS1 usam `BOOT`).
    pub fn parse(text: &str) -> Result<Self> {
        let mut boot = None;
        let mut version = None;
        let mut video_mode = None;
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim();
            match k.trim().to_ascii_uppercase().as_str() {
                "BOOT2" => boot = Some(v),
                "VER" => version = Some(v.to_owned()),
                "VMODE" => video_mode = Some(v.to_owned()),
                _ => {}
            }
        }
        let boot = boot.ok_or(Error::NoBoot2)?;
        // `cdrom0:\SLUS_210.37;1` -> `SLUS_210.37`
        let path = boot.split_once(':').map_or(boot, |(_, p)| p);
        let path = strip_version(path)
            .trim_start_matches(['\\', '/'])
            .to_owned();
        Ok(Self {
            boot_path: path,
            version,
            video_mode,
        })
    }

    /// Serial no formato usual: `SLUS_210.37` -> `SLUS-21037`.
    #[must_use]
    pub fn serial(&self) -> String {
        let file = self
            .boot_path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&self.boot_path);
        file.replace('_', "-").replace('.', "")
    }
}

/// Jogo identificado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameInfo {
    pub path: PathBuf,
    /// Nome mostrado (do nome do arquivo, sem extensão).
    pub title: String,
    pub serial: String,
    pub region: Region,
    pub cnf: SystemCnf,
    pub volume_id: String,
    pub size_bytes: u64,
}

impl GameInfo {
    /// Abre uma ISO e lê o `SYSTEM.CNF`.
    ///
    /// # Errors
    /// E/S, ISO inválida ou disco sem `BOOT2`.
    pub fn probe(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(Error::io(path))?;
        let size_bytes = file.metadata().map_err(Error::io(path))?.len();
        let mut iso = Iso::open(BufReader::new(file))?;
        let entry = iso.find("SYSTEM.CNF")?;
        let cnf = SystemCnf::parse(&String::from_utf8_lossy(&iso.read_file(&entry)?))?;
        let serial = cnf.serial();
        Ok(Self {
            path: path.to_owned(),
            title: title_from_path(path),
            region: Region::from_serial(&serial),
            serial,
            cnf,
            volume_id: iso.volume_id().to_owned(),
            size_bytes,
        })
    }

    /// Lê o ELF de boot do disco.
    ///
    /// # Errors
    /// E/S ou arquivo ausente.
    pub fn read_boot_elf(&self) -> Result<Vec<u8>> {
        let file = File::open(&self.path).map_err(Error::io(&self.path))?;
        let mut iso = Iso::open(BufReader::new(file))?;
        let e = iso.find(&self.cnf.boot_path)?;
        iso.read_file(&e)
    }
}

/// Nome legível: sem extensão e sem sufixos entre parênteses de sites.
#[must_use]
pub fn title_from_path(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut out = String::with_capacity(stem.len());
    let mut depth = 0u32;
    let mut skipped = String::new();
    for c in stem.chars() {
        match c {
            '(' => {
                depth += 1;
                skipped.clear();
            }
            ')' if depth > 0 => {
                depth -= 1;
                // Mantém marcações curtas como "(Dublado)"; descarta URLs.
                if !skipped.contains('.') {
                    out.push('(');
                    out.push_str(&skipped);
                    out.push(')');
                }
            }
            _ if depth > 0 => skipped.push(c),
            _ => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extensões de imagem aceitas.
pub const EXTENSIONS: [&str; 1] = ["iso"];

/// Procura imagens em `dir` (não recursivo) e identifica cada uma.
/// Devolve os jogos e os erros por arquivo.
#[must_use]
pub fn scan_dir(dir: &Path) -> (Vec<GameInfo>, Vec<(PathBuf, Error)>) {
    let mut games = Vec::new();
    let mut errors = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(source) => {
            errors.push((
                dir.to_owned(),
                Error::Io {
                    path: dir.to_owned(),
                    source,
                },
            ));
            return (games, errors);
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_image = path
            .extension()
            .is_some_and(|e| EXTENSIONS.iter().any(|x| e.eq_ignore_ascii_case(x)));
        if !is_image {
            continue;
        }
        match GameInfo::probe(&path) {
            Ok(g) => games.push(g),
            Err(e) => errors.push((path, e)),
        }
    }
    games.sort_by_key(|a| a.title.to_lowercase());
    (games, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_system_cnf() {
        let cnf =
            SystemCnf::parse("BOOT2 = cdrom0:\\SLUS_210.37;1\r\nVER = 1.00\r\nVMODE = NTSC\r\n")
                .expect("cnf");
        assert_eq!(cnf.boot_path, "SLUS_210.37");
        assert_eq!(cnf.serial(), "SLUS-21037");
        assert_eq!(cnf.version.as_deref(), Some("1.00"));
        assert_eq!(cnf.video_mode.as_deref(), Some("NTSC"));
    }

    #[test]
    fn ps1_disc_has_no_boot2() {
        assert!(matches!(
            SystemCnf::parse("BOOT = cdrom:\\SLUS_000.01;1"),
            Err(Error::NoBoot2)
        ));
    }

    #[test]
    fn region_from_prefix() {
        assert_eq!(Region::from_serial("SLUS-21037"), Region::NtscU);
        assert_eq!(Region::from_serial("SCES-50000"), Region::Pal);
        assert_eq!(Region::from_serial("SLPM-65000"), Region::NtscJ);
        assert_eq!(Region::from_serial("XXXX"), Region::Unknown);
    }

    #[test]
    fn title_drops_site_suffix_keeps_tags() {
        let p = Path::new("Crash Twinsanity (Dublado) (www.romsportugues.com).iso");
        assert_eq!(title_from_path(p), "Crash Twinsanity (Dublado)");
        assert_eq!(
            title_from_path(Path::new("Ben 10 - Protector of Earth.iso")),
            "Ben 10 - Protector of Earth"
        );
    }
}

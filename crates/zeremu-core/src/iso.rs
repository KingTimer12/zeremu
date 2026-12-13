//! Leitor mínimo de ISO 9660 (setores de 2048 bytes, formato dos DVDs de PS2).

use crate::error::{Error, Result};
use std::io::{Read, Seek, SeekFrom};

/// Tamanho de setor lógico.
pub const SECTOR: u64 = 2048;
const PVD_SECTOR: u64 = 16;

/// Entrada de diretório.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// Nome sem o sufixo de versão `;1`.
    pub name: String,
    pub lba: u32,
    pub size: u32,
    pub is_dir: bool,
}

/// Imagem ISO aberta sobre qualquer `Read + Seek`.
#[derive(Debug)]
pub struct Iso<R> {
    inner: R,
    volume_id: String,
    root: DirEntry,
}

impl<R: Read + Seek> Iso<R> {
    /// Lê o descritor de volume primário.
    ///
    /// # Errors
    /// [`Error::InvalidIso`] se o setor 16 não for um PVD; E/S propagada.
    pub fn open(mut inner: R) -> Result<Self> {
        let mut pvd = [0u8; SECTOR as usize];
        inner.seek(SeekFrom::Start(PVD_SECTOR * SECTOR))?;
        inner.read_exact(&mut pvd)?;
        if pvd[0] != 1 || &pvd[1..6] != b"CD001" {
            return Err(Error::InvalidIso("descritor de volume primário ausente"));
        }
        let volume_id = String::from_utf8_lossy(&pvd[40..72]).trim().to_owned();
        let root =
            parse_record(&pvd[156..190]).ok_or(Error::InvalidIso("registro raiz inválido"))?;
        Ok(Self {
            inner,
            volume_id,
            root,
        })
    }

    /// Identificador do volume (geralmente vazio ou o serial em discos de PS2).
    #[must_use]
    pub fn volume_id(&self) -> &str {
        &self.volume_id
    }

    /// Lista um diretório.
    ///
    /// # Errors
    /// E/S propagada.
    pub fn read_dir(&mut self, dir: &DirEntry) -> Result<Vec<DirEntry>> {
        let data = self.read_extent(dir.lba, dir.size)?;
        let mut out = Vec::new();
        let mut off = 0usize;
        while off < data.len() {
            let len = usize::from(data[off]);
            if len == 0 {
                // Registros não cruzam setores: pula para o próximo.
                off = (off / SECTOR as usize + 1) * SECTOR as usize;
                continue;
            }
            let Some(rec) = data.get(off..off + len) else {
                break;
            };
            if let Some(e) = parse_record(rec)
                && e.name != "\0"
                && e.name != "\u{1}"
            {
                out.push(e);
            }
            off += len;
        }
        Ok(out)
    }

    /// Procura um caminho como `SYSTEM.CNF` ou `\DATA\FILE.BIN` (sem distinção de caixa).
    ///
    /// # Errors
    /// [`Error::FileNotFound`] se algum componente não existir.
    pub fn find(&mut self, path: &str) -> Result<DirEntry> {
        let mut cur = self.root.clone();
        for part in path.split(['\\', '/']).filter(|p| !p.is_empty()) {
            let part = strip_version(part);
            let entries = self.read_dir(&cur)?;
            cur = entries
                .into_iter()
                .find(|e| e.name.eq_ignore_ascii_case(part))
                .ok_or_else(|| Error::FileNotFound(path.to_owned()))?;
        }
        Ok(cur)
    }

    /// Lê o conteúdo inteiro de um arquivo.
    ///
    /// # Errors
    /// E/S propagada.
    pub fn read_file(&mut self, e: &DirEntry) -> Result<Vec<u8>> {
        self.read_extent(e.lba, e.size)
    }

    fn read_extent(&mut self, lba: u32, size: u32) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; size as usize];
        self.inner.seek(SeekFrom::Start(u64::from(lba) * SECTOR))?;
        self.inner.read_exact(&mut buf)?;
        Ok(buf)
    }
}

/// Remove `;1` do fim do nome.
#[must_use]
pub fn strip_version(name: &str) -> &str {
    name.split_once(';').map_or(name, |(n, _)| n)
}

fn parse_record(rec: &[u8]) -> Option<DirEntry> {
    if rec.len() < 34 {
        return None;
    }
    let lba = u32::from_le_bytes(rec[2..6].try_into().ok()?);
    let size = u32::from_le_bytes(rec[10..14].try_into().ok()?);
    let is_dir = rec[25] & 0x02 != 0;
    let name_len = usize::from(rec[32]);
    let raw = rec.get(33..33 + name_len)?;
    let name = strip_version(&String::from_utf8_lossy(raw)).to_owned();
    Some(DirEntry {
        name,
        lba,
        size,
        is_dir,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    fn record(name: &[u8], lba: u32, size: u32, dir: bool) -> Vec<u8> {
        let len = 33 + name.len() + (name.len() + 1) % 2;
        let mut r = vec![0u8; len];
        r[0] = len as u8;
        r[2..6].copy_from_slice(&lba.to_le_bytes());
        r[6..10].copy_from_slice(&lba.to_be_bytes());
        r[10..14].copy_from_slice(&size.to_le_bytes());
        r[14..18].copy_from_slice(&size.to_be_bytes());
        r[25] = if dir { 2 } else { 0 };
        r[32] = name.len() as u8;
        r[33..33 + name.len()].copy_from_slice(name);
        r
    }

    /// Monta uma ISO mínima com um arquivo na raiz.
    pub(crate) fn build_iso(file_name: &str, content: &[u8]) -> Vec<u8> {
        let mut img = vec![0u8; 21 * SECTOR as usize];
        let pvd = 16 * SECTOR as usize;
        img[pvd] = 1;
        img[pvd + 1..pvd + 6].copy_from_slice(b"CD001");
        img[pvd + 40..pvd + 72].copy_from_slice(&[b' '; 32]);
        img[pvd + 40..pvd + 47].copy_from_slice(b"TESTVOL");
        let root = record(&[0], 18, SECTOR as u32, true);
        img[pvd + 156..pvd + 156 + 34].copy_from_slice(&root[..34]);
        let mut dir = record(&[0], 18, SECTOR as u32, true);
        dir.extend(record(&[1], 18, SECTOR as u32, true));
        dir.extend(record(
            format!("{file_name};1").as_bytes(),
            20,
            content.len() as u32,
            false,
        ));
        let d = 18 * SECTOR as usize;
        img[d..d + dir.len()].copy_from_slice(&dir);
        let f = 20 * SECTOR as usize;
        img[f..f + content.len()].copy_from_slice(content);
        img
    }

    #[test]
    fn finds_file_ignoring_case_and_version() {
        let img = build_iso("SYSTEM.CNF", b"BOOT2 = cdrom0:\\SLUS_123.45;1\n");
        let mut iso = Iso::open(Cursor::new(img)).expect("iso");
        assert_eq!(iso.volume_id(), "TESTVOL");
        let e = iso.find("system.cnf;1").expect("found");
        assert_eq!(
            iso.read_file(&e).expect("read"),
            b"BOOT2 = cdrom0:\\SLUS_123.45;1\n"
        );
    }

    #[test]
    fn missing_file_is_error() {
        let img = build_iso("A.TXT", b"x");
        let mut iso = Iso::open(Cursor::new(img)).expect("iso");
        assert!(matches!(iso.find("B.TXT"), Err(Error::FileNotFound(_))));
    }

    #[test]
    fn rejects_non_iso() {
        let img = vec![0u8; 20 * SECTOR as usize];
        assert!(matches!(
            Iso::open(Cursor::new(img)),
            Err(Error::InvalidIso(_))
        ));
    }
}

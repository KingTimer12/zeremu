//! Controlador do CD/DVD (lado IOP): comandos S (mecacon: relógio, NVRAM, configurações)
//! e comandos N (leitura de setores do disco, via DMA 3).

use crate::bus::Bus;
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

/// Tamanho da EEPROM (NVRAM) do mecacon.
pub const NVM_SIZE: usize = 1024;
const SECTOR: usize = 2048;

/// Offsets da NVRAM para BIOS antes da 1.70 (layout do PCSX2).
const NVM_CONFIG0: usize = 0x280;
const NVM_CONFIG1: usize = 0x300;
const NVM_CONFIG2: usize = 0x200;
const NVM_ILINK_ID: usize = 0x1C0;
const NVM_MODEL: usize = 0x1A0;

/// Tipo de disco no registrador 0x0F.
const DISC_NONE: u8 = 0x00;
const DISC_PS2_DVD: u8 = 0x14;

/// Imagem de disco para leitura de setores de 2048 bytes.
pub trait DiscImage: Send + std::fmt::Debug {
    /// Lê o setor `lsn` inteiro em `buf`.
    ///
    /// # Errors
    /// Erros de E/S do arquivo.
    fn read_sector(&mut self, lsn: u32, buf: &mut [u8; SECTOR]) -> std::io::Result<()>;
}

/// ISO comum de 2048 bytes por setor.
#[derive(Debug)]
pub struct IsoFile(pub std::fs::File);

impl DiscImage for IsoFile {
    fn read_sector(&mut self, lsn: u32, buf: &mut [u8; SECTOR]) -> std::io::Result<()> {
        self.0
            .seek(SeekFrom::Start(u64::from(lsn) * SECTOR as u64))?;
        self.0.read_exact(buf)
    }
}

/// (De)serializa a NVM como sequência de bytes.
mod boxed_nvm {
    use super::NVM_SIZE;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

    pub fn serialize<S: Serializer>(v: &[u8; NVM_SIZE], s: S) -> Result<S::Ok, S::Error> {
        v.as_slice().serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Box<[u8; NVM_SIZE]>, D::Error> {
        Vec::<u8>::deserialize(d)?
            .into_boxed_slice()
            .try_into()
            .map_err(|_| D::Error::custom("tamanho da NVM inválido"))
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Cdvd {
    #[serde(with = "boxed_nvm")]
    pub nvm: Box<[u8; NVM_SIZE]>,
    /// O disco não vai no savestate: quem carrega o estado insere a imagem de novo.
    #[serde(skip)]
    pub disc: Option<Box<dyn DiscImage>>,
    n_cmd: u8,
    n_params: Vec<u8>,
    s_cmd: u8,
    s_params: Vec<u8>,
    s_result: VecDeque<u8>,
    intr: u8,
    status: u8,
    /// Configuração aberta: (escrita?, área, blocos, bloco atual).
    config: (bool, u8, u8, u8),
    /// Setores lidos esperando o DMA 3.
    pub(crate) read_buf: VecDeque<u32>,
    /// Ciclos do IOP até o comando N terminar (0 = nada pendente).
    pub(crate) pending: u64,
    lsn: u32,
    /// Erros de leitura do disco.
    pub read_errors: u64,
    /// O DMA 3 foi ligado antes de os setores estarem prontos e espera o comando terminar.
    pub(crate) dma_waiting: bool,
}

impl Default for Cdvd {
    fn default() -> Self {
        Self {
            nvm: Box::new([0; NVM_SIZE]),
            disc: None,
            n_cmd: 0,
            n_params: Vec::new(),
            s_cmd: 0,
            s_params: Vec::new(),
            s_result: VecDeque::new(),
            intr: 0,
            status: 0,
            config: (false, 0, 0, 0),
            read_buf: VecDeque::new(),
            pending: 0,
            lsn: 0,
            read_errors: 0,
            dma_waiting: false,
        }
    }
}

fn bcd(v: u32) -> u8 {
    (((v / 10) << 4) | (v % 10)) as u8
}

impl Cdvd {
    pub fn read(&mut self, p: u32) -> Option<u8> {
        Some(match p & 0xFF {
            0x04 => self.n_cmd,
            0x05 => {
                if self.pending > 0 {
                    0x80
                } else {
                    0x40
                }
            }
            0x06 => 0,
            0x08 => self.intr,
            0x0A => {
                if self.pending > 0 {
                    0x06
                } else {
                    self.status
                }
            }
            0x0B => 0, // bandeja fechada
            0x0F => {
                if self.disc.is_some() {
                    DISC_PS2_DVD
                } else {
                    DISC_NONE
                }
            }
            0x16 => self.s_cmd,
            0x17 => {
                if self.s_result.is_empty() {
                    0x40
                } else {
                    0x00
                }
            }
            0x18 => self.s_result.pop_front().unwrap_or(0),
            0x0C..=0x0E | 0x13 | 0x15 | 0x38..=0x3A => 0,
            _ => return None,
        })
    }

    /// Escreve um registrador. Devolve `None` se o endereço não é do CDVD.
    pub fn write(&mut self, p: u32, v: u8) -> Option<()> {
        match p & 0xFF {
            0x04 => self.n_command(v),
            0x05 => self.n_params.push(v),
            0x07 => {} // break
            0x08 => self.intr &= !v,
            0x16 => self.s_command(v),
            0x17 => self.s_params.push(v),
            0x06 | 0x0A..=0x0F | 0x13 | 0x15 | 0x38..=0x3A => {}
            _ => return None,
        }
        Some(())
    }

    fn param32(&self, i: usize) -> u32 {
        let b = |k| u32::from(self.n_params.get(i + k).copied().unwrap_or(0));
        b(0) | (b(1) << 8) | (b(2) << 16) | (b(3) << 24)
    }

    fn n_command(&mut self, cmd: u8) {
        self.n_cmd = cmd;
        match cmd {
            // ReadCd / ReadDvd: LSN, número de setores
            0x06 | 0x08 => {
                let lsn = self.param32(0);
                let count = self.param32(4);
                self.lsn = lsn;
                self.read_buf.clear();
                let mut buf = [0u8; SECTOR];
                for s in 0..count.min(512) {
                    let ok = self
                        .disc
                        .as_mut()
                        .is_some_and(|d| d.read_sector(lsn + s, &mut buf).is_ok());
                    if !ok {
                        self.read_errors += 1;
                        buf.fill(0);
                    }
                    if cmd == 0x08 {
                        self.push_dvd_sector(lsn + s, &buf);
                    } else {
                        self.push_words(&buf);
                    }
                }
                self.status = 0x0A;
            }
            // Standby/Pause/Seek: o disco fica parado e pronto
            0x02 | 0x04 | 0x05 => self.status = if self.disc.is_some() { 0x0A } else { 0 },
            0x03 => self.status = 0,
            _ => {}
        }
        self.n_params.clear();
        self.pending = 4_000;
    }

    fn push_words(&mut self, bytes: &[u8]) {
        for w in bytes.as_chunks::<4>().0 {
            self.read_buf.push_back(u32::from_le_bytes(*w));
        }
    }

    /// Setor de DVD como o `ReadDvd` entrega: 2064 bytes, com ID do setor (camada 0, número
    /// físico = LSN + 0x30000), IED e CPR_MAI na frente e EDC zerado no fim.
    fn push_dvd_sector(&mut self, lsn: u32, data: &[u8; SECTOR]) {
        let psn = lsn + 0x30000;
        let mut head = [0u8; 12];
        head[0] = 0x20;
        head[1..4].copy_from_slice(&psn.to_be_bytes()[1..]);
        self.push_words(&head);
        self.push_words(data);
        self.push_words(&[0; 4]);
    }

    /// O comando N terminou: avisa por interrupção.
    pub fn n_complete(&mut self) {
        self.intr |= 1 << 1;
    }

    fn result(&mut self, bytes: &[u8]) {
        self.s_result.clear();
        self.s_result.extend(bytes);
    }

    fn s_command(&mut self, cmd: u8) {
        self.s_cmd = cmd;
        let p = std::mem::take(&mut self.s_params);
        match cmd {
            0x02 => self.result(&[0; 11]),
            0x03 => match p.first().copied().unwrap_or(0) {
                // versão do mecacon
                0x00 => self.result(&[0x03, 0x06, 0x02, 0x00]),
                _ => self.result(&[0]),
            },
            0x05 => self.result(&[0, 0]),
            0x08 => self.read_rtc(),
            0x0A => {
                let a = (usize::from(p.first().copied().unwrap_or(0)) << 8)
                    | usize::from(p.get(1).copied().unwrap_or(0));
                let o = (a * 2) % NVM_SIZE;
                let (lo, hi) = (self.nvm[o], self.nvm[(o + 1) % NVM_SIZE]);
                self.result(&[0, hi, lo]);
            }
            0x0B => {
                let a = (usize::from(p.first().copied().unwrap_or(0)) << 8)
                    | usize::from(p.get(1).copied().unwrap_or(0));
                let o = (a * 2) % NVM_SIZE;
                self.nvm[o] = p.get(3).copied().unwrap_or(0);
                self.nvm[(o + 1) % NVM_SIZE] = p.get(2).copied().unwrap_or(0);
                self.result(&[0]);
            }
            0x12 => {
                let mut r = [0u8; 9];
                r[1..].copy_from_slice(&self.nvm[NVM_ILINK_ID..NVM_ILINK_ID + 8]);
                self.result(&r);
            }
            0x15 => self.result(&[5]),
            0x17 => {
                let off = usize::from(p.first().copied().unwrap_or(0));
                let mut r = [0u8; 9];
                let a = NVM_MODEL + off;
                r[1..].copy_from_slice(&self.nvm[a..a + 8]);
                self.result(&r);
            }
            0x1A => self.result(&[1]),
            0x1D => self.result(&[0; 5]),
            0x22 => self.result(&[0; 10]),
            0x40 => {
                self.config = (
                    p.first().copied().unwrap_or(0) != 0,
                    p.get(1).copied().unwrap_or(0),
                    p.get(2).copied().unwrap_or(0),
                    0,
                );
                self.result(&[0]);
            }
            0x41 => self.read_config(),
            0x42 => {
                self.write_config(&p);
                self.result(&[0]);
            }
            _ => self.result(&[0]),
        }
    }

    fn config_area(&self) -> Option<usize> {
        let (_, area, blocks, idx) = self.config;
        let limit = match area {
            0 => 4,
            1 => 2,
            _ => 7,
        };
        if idx >= blocks || idx >= limit {
            return None;
        }
        let base = match area {
            0 => NVM_CONFIG0,
            2 => NVM_CONFIG2,
            _ => NVM_CONFIG1,
        };
        Some(base + usize::from(idx) * 16)
    }

    fn read_config(&mut self) {
        let mut r = [0u8; 16];
        if self.config.0 {
            r.fill(0xFF);
        } else if let Some(a) = self.config_area() {
            r.copy_from_slice(&self.nvm[a..a + 16]);
            self.config.3 += 1;
        }
        self.result(&r);
    }

    fn write_config(&mut self, p: &[u8]) {
        if !self.config.0 {
            return;
        }
        if let Some(a) = self.config_area() {
            for (i, b) in p.iter().take(16).enumerate() {
                self.nvm[a + i] = *b;
            }
            self.config.3 += 1;
        }
    }

    fn read_rtc(&mut self) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // Relógio do PS2 em JST (UTC+9), como o console guarda.
        let t = secs + 9 * 3600;
        let days = t / 86_400;
        let rem = t % 86_400;
        let (y, m, d) = civil_from_days(days as i64);
        self.result(&[
            0,
            bcd((rem % 60) as u32),
            bcd((rem / 60 % 60) as u32),
            bcd((rem / 3600) as u32),
            0,
            bcd(d),
            bcd(m),
            bcd((y % 100) as u32),
        ]);
    }
}

/// Data civil (ano, mês, dia) a partir de dias desde 1970-01-01 (algoritmo de H. Hinnant).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

impl Bus {
    /// DMA 3: entrega os setores lidos à RAM do IOP.
    pub(crate) fn cdvd_dma(&mut self) {
        let c = self.hw.iop_dma.chans[super::dma::IOP_CDVD];
        let block = c.bcr & 0xFFFF;
        let blocks = (c.bcr >> 16).max(1);
        let words = block * blocks;
        if self.hw.cdvd.pending > 0 || self.hw.cdvd.read_buf.is_empty() {
            // O `cdvdman` liga o DMA antes de mandar o comando de leitura: os dados chegam
            // quando o comando terminar.
            self.hw.cdvd.dma_waiting = true;
            return;
        }
        let mut madr = c.madr;
        for _ in 0..words {
            let w = self.hw.cdvd.read_buf.pop_front().unwrap_or(0);
            self.set_iop_ram32(madr, w);
            madr += 4;
        }
        self.hw.iop_dma.chans[super::dma::IOP_CDVD].madr = madr;
        self.iop_dma_finish(super::dma::IOP_CDVD);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_s(c: &mut Cdvd, cmd: u8, params: &[u8]) -> Vec<u8> {
        for p in params {
            c.write(0x1F40_2017, *p);
        }
        c.write(0x1F40_2016, cmd);
        let mut out = Vec::new();
        while c.read(0x1F40_2017) == Some(0) {
            out.push(c.read(0x1F40_2018).unwrap_or(0));
        }
        out
    }

    /// Disco em memória: cada setor tem o próprio número no primeiro byte.
    #[derive(Debug)]
    struct Numbered;

    impl DiscImage for Numbered {
        fn read_sector(&mut self, lsn: u32, buf: &mut [u8; SECTOR]) -> std::io::Result<()> {
            buf.fill(0);
            buf[0] = lsn as u8;
            Ok(())
        }
    }

    #[test]
    fn read_dvd_returns_2064_byte_sectors_with_id() {
        let mut c = Cdvd {
            disc: Some(Box::new(Numbered)),
            ..Cdvd::default()
        };
        for p in [0x20, 0, 0, 0, 2, 0, 0, 0] {
            c.write(0x1F40_2005, p);
        }
        c.write(0x1F40_2004, 0x08);
        assert_eq!(c.read_buf.len(), 2 * 2064 / 4);
        // ID: 0x20, PSN = 0x30020 em big-endian; dados começam no byte 12.
        assert_eq!(c.read_buf[0], u32::from_le_bytes([0x20, 0x03, 0x00, 0x20]));
        assert_eq!(c.read_buf[3] & 0xFF, 0x20);
        assert_eq!(c.read_buf[2064 / 4 + 3] & 0xFF, 0x21);
    }

    #[test]
    fn nvm_read_returns_word() {
        let mut c = Cdvd::default();
        c.nvm[0x10] = 0x34;
        c.nvm[0x11] = 0x12;
        assert_eq!(run_s(&mut c, 0x0A, &[0x00, 0x08]), vec![0, 0x12, 0x34]);
    }

    #[test]
    fn rtc_is_bcd() {
        let mut c = Cdvd::default();
        let r = run_s(&mut c, 0x08, &[]);
        assert_eq!(r.len(), 8);
        assert!(r[1] >> 4 < 6 && r[1] & 0xF < 10);
        assert!((1..=0x12).contains(&r[6]));
    }

    #[test]
    fn civil_date_known_values() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_000), (2024, 10, 4));
    }
}

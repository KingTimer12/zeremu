//! Memory card de PS2 (8 MB) ligado à SIO2.
//!
//! A imagem é a mesma dos arquivos `.ps2` do PCSX2: 16384 páginas de 512 bytes de dados
//! seguidos de 16 bytes de ECC (o `mcman` calcula e confere o ECC; aqui só guardamos bytes).
//! Um cartão novo vem apagado (tudo 0xFF) e o jogo ou o navegador da BIOS o formata.

/// Bytes de dados por página.
const PAGE_DATA: u16 = 512;
/// Bytes por página na imagem (dados + ECC).
const PAGE: usize = PAGE_DATA as usize + 16;
/// Páginas por bloco de apagamento.
const BLOCK_PAGES: u16 = 16;
/// Páginas num cartão de 8 MB.
const PAGES: u32 = 0x4000;
/// Tamanho de uma imagem `.ps2`.
pub const MEMCARD_SIZE: usize = PAGE * PAGES as usize;

/// Um memory card de 8 MB.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Memcard {
    data: Vec<u8>,
    /// Página escolhida pelo último comando de setor.
    page: u32,
    /// Posição da próxima leitura ou escrita na imagem.
    addr: usize,
    /// Byte final das respostas (o `mcman` o escolhe com o comando 0x27).
    term: u8,
    dirty: bool,
}

impl Default for Memcard {
    fn default() -> Self {
        Self::blank()
    }
}

impl Memcard {
    /// Cartão apagado, ainda sem formatar.
    pub fn blank() -> Self {
        Self {
            data: vec![0xFF; MEMCARD_SIZE],
            page: 0,
            addr: 0,
            term: 0x55,
            dirty: false,
        }
    }

    /// Cartão a partir de uma imagem `.ps2`; `None` se o tamanho não é o de um cartão de 8 MB.
    pub fn from_image(data: Vec<u8>) -> Option<Self> {
        (data.len() == MEMCARD_SIZE).then(|| Self {
            data,
            ..Self::blank()
        })
    }

    /// Imagem `.ps2` atual.
    pub fn image(&self) -> &[u8] {
        &self.data
    }

    /// Diz se o cartão mudou desde a última chamada.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// Responde a um pacote da SIO2 que começa com 0x81.
    pub(crate) fn transfer(&mut self, cmd: &[u8]) -> Vec<u8> {
        let arg = |i: usize| cmd.get(i).copied().unwrap_or(0);
        let mut out = vec![0xFF, 0xFF];
        match arg(1) {
            // Sonda, fim de leitura/escrita e variantes sem argumento.
            0x11 | 0x12 | 0x81 => self.ack(&mut out, 4),
            0x21..=0x23 => {
                self.page = u32::from_le_bytes([arg(2), arg(3), arg(4), arg(5)]);
                self.addr = self.page as usize * PAGE;
                self.ack(&mut out, 9);
            }
            0x26 => {
                let mut spec = Vec::with_capacity(8);
                spec.extend(PAGE_DATA.to_le_bytes());
                spec.extend(BLOCK_PAGES.to_le_bytes());
                spec.extend(PAGES.to_le_bytes());
                out.push(0x2B);
                out.push(xor(&spec));
                out.splice(3..3, spec);
                out.push(self.term);
            }
            0x27 => {
                self.term = arg(2);
                self.ack(&mut out, 5);
            }
            0x28 => out.extend([0x2B, self.term, self.term]),
            0x42 => {
                let n = usize::from(arg(2));
                let data: Vec<u8> = (0..n).map(|i| arg(3 + i)).collect();
                if let Some(dst) = self.data.get_mut(self.addr..self.addr + n) {
                    dst.copy_from_slice(&data);
                    self.dirty = true;
                }
                self.addr += n;
                out.extend([0x00, 0x2B]);
                out.resize(out.len() + n, 0);
                out.extend([xor(&data), self.term]);
            }
            0x43 => {
                let n = usize::from(arg(2));
                let data: Vec<u8> = (0..n)
                    .map(|i| self.data.get(self.addr + i).copied().unwrap_or(0xFF))
                    .collect();
                self.addr += n;
                out.extend([0x00, 0x2B]);
                out.extend(&data);
                out.extend([xor(&data), self.term]);
            }
            0x82 => {
                let start = self.page as usize * PAGE;
                let end = (start + PAGE * usize::from(BLOCK_PAGES)).min(self.data.len());
                if let Some(block) = self.data.get_mut(start..end) {
                    block.fill(0xFF);
                    self.dirty = true;
                }
                self.ack(&mut out, 4);
            }
            // Autenticação (MagicGate): basta ecoar o XOR dos dados nos modos que o pedem.
            0xF0 => match arg(2) {
                0x01 | 0x02 | 0x04 | 0x0F | 0x11 | 0x13 => {
                    let data: Vec<u8> = (0..8).map(|i| arg(3 + i)).collect();
                    out.extend([0x00, 0x2B, 0, 0, 0, 0, 0, 0, 0, 0, xor(&data), self.term]);
                }
                0x06 | 0x07 | 0x0B => self.ack(&mut out, 14),
                _ => self.ack(&mut out, 5),
            },
            _ => self.ack(&mut out, 5),
        }
        out
    }

    /// Completa a resposta com zeros até `len` bytes, terminando em `0x2B` e no terminador.
    fn ack(&self, out: &mut Vec<u8>, len: usize) {
        out.resize(len - 2, 0);
        out.extend([0x2B, self.term]);
    }
}

fn xor(data: &[u8]) -> u8 {
    data.iter().fold(0, |a, b| a ^ b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_answers_with_terminator() {
        let mut c = Memcard::blank();
        assert_eq!(
            c.transfer(&[0x81, 0x11, 0, 0]),
            vec![0xFF, 0xFF, 0x2B, 0x55]
        );
    }

    #[test]
    fn specs_describe_an_8mb_card() {
        let mut c = Memcard::blank();
        let r = c.transfer(&[0x81, 0x26, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(r.len(), 13);
        assert_eq!(
            &r[2..11],
            &[0x2B, 0x00, 0x02, 0x10, 0x00, 0x00, 0x40, 0x00, 0x00]
        );
        assert_eq!(r[11], 0x02 ^ 0x10 ^ 0x40);
        assert_eq!(r[12], 0x55);
    }

    #[test]
    fn written_page_reads_back_and_erase_clears_block() {
        let mut c = Memcard::blank();
        c.transfer(&[0x81, 0x22, 3, 0, 0, 0, 3, 0, 0]);
        let mut w = vec![0x81, 0x42, 4, 1, 2, 3, 4];
        w.extend([0, 0]);
        let r = c.transfer(&w);
        assert_eq!(&r[r.len() - 2..], &[0x04, 0x55]);
        assert!(c.take_dirty());

        c.transfer(&[0x81, 0x23, 3, 0, 0, 0, 3, 0, 0]);
        let r = c.transfer(&[0x81, 0x43, 4, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&r[2..8], &[0x00, 0x2B, 1, 2, 3, 4]);
        assert_eq!(&c.image()[3 * PAGE..3 * PAGE + 4], &[1, 2, 3, 4]);

        c.transfer(&[0x81, 0x21, 0, 0, 0, 0, 0, 0, 0]);
        c.transfer(&[0x81, 0x82, 0, 0]);
        assert_eq!(&c.image()[3 * PAGE..3 * PAGE + 4], &[0xFF; 4]);
    }
}

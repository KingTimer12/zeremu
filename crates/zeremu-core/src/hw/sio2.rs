//! SIO2: interface serial do IOP com as portas de controle e de memory card.
//!
//! As portas 0 e 1 podem ter um DualShock 2 ([`super::pad`]) e um memory card
//! ([`super::memcard`]); o primeiro byte do pacote diz com qual dos dois a SIO2 fala.

use std::collections::VecDeque;

/// `RECV1` depois de falar com uma porta vazia.
const RECV1_NO_DEVICE: u32 = 0x1D100;
/// `RECV1` depois de falar com um dispositivo presente.
const RECV1_CONNECTED: u32 = 0x1100;

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Sio2 {
    send3: [u32; 16],
    send1: [u32; 4],
    send2: [u32; 4],
    ctrl: u32,
    recv1: u32,
    recv2: u32,
    recv3: u32,
    istat: u32,
    fifo_in: VecDeque<u8>,
    fifo_out: VecDeque<u8>,
    /// Blocos do DMA 11: cada comando de `SEND3` lê o seu do começo de um bloco.
    in_blocks: VecDeque<Vec<u8>>,
    /// Respostas por comando, para o DMA 12 (uma por bloco).
    replies: VecDeque<Vec<u8>>,
    /// O DMA 12 (respostas) foi disparado antes da transferência e espera por ela.
    pub out_dma_waiting: bool,
    /// Controles nas portas 0 e 1 (`None` = porta vazia).
    pub pads: [Option<super::pad::Pad>; 2],
    /// Memory cards nas entradas 1 e 2 (`None` = entrada vazia).
    /// Os cartões ficam fora do savestate: são arquivos do usuário e não voltam no tempo.
    #[serde(skip)]
    pub cards: [Option<super::memcard::Memcard>; 2],
}

impl Sio2 {
    pub fn read(&mut self, p: u32) -> Option<u32> {
        Some(match p {
            0x1F80_8200..0x1F80_8240 => self.send3[((p >> 2) & 15) as usize],
            0x1F80_8240..0x1F80_8260 => {
                let i = ((p >> 3) & 3) as usize;
                if p & 4 == 0 {
                    self.send1[i]
                } else {
                    self.send2[i]
                }
            }
            0x1F80_8264 => u32::from(self.fifo_out.pop_front().unwrap_or(0xFF)),
            0x1F80_8268 => self.ctrl,
            0x1F80_826C => self.recv1,
            0x1F80_8270 => self.recv2,
            0x1F80_8274 => self.recv3,
            0x1F80_8280 => self.istat,
            _ => return None,
        })
    }

    /// Escreve um registrador. Devolve `Some(true)` quando uma transferência terminou
    /// (pede a interrupção da SIO2), `None` se o endereço não é da SIO2.
    pub fn write(&mut self, p: u32, v: u32) -> Option<bool> {
        match p {
            0x1F80_8200..0x1F80_8240 => self.send3[((p >> 2) & 15) as usize] = v,
            0x1F80_8240..0x1F80_8260 => {
                let i = ((p >> 3) & 3) as usize;
                if p & 4 == 0 {
                    self.send1[i] = v;
                } else {
                    self.send2[i] = v;
                }
            }
            0x1F80_8260 => self.fifo_in.push_back(v as u8),
            0x1F80_8268 => {
                self.ctrl = v & !1;
                // Bits 2-3 sem o bit de início zeram as filas (o `sio2man` escreve 0x3BC antes
                // de montar cada pacote e 0x3BD para disparar).
                if v & 1 == 0 && v & 0xC != 0 {
                    self.fifo_in.clear();
                    self.fifo_out.clear();
                    self.in_blocks.clear();
                    self.replies.clear();
                }
                if v & 1 != 0 {
                    self.transfer();
                    return Some(true);
                }
            }
            0x1F80_8280 => self.istat &= !v,
            0x1F80_8264 | 0x1F80_826C..0x1F80_8280 => {}
            _ => return None,
        }
        Some(false)
    }

    /// Executa a fila de comandos de `SEND3`.
    fn transfer(&mut self) {
        self.recv1 = RECV1_NO_DEVICE;
        for &cmd in self.send3.iter().take_while(|&&c| c != 0) {
            let send = ((cmd >> 8) & 0x1FF) as usize;
            let recv = ((cmd >> 18) & 0x1FF) as usize;
            let packet: Vec<u8> = match self.in_blocks.pop_front() {
                Some(mut block) => {
                    block.truncate(send);
                    block
                }
                None => {
                    let n = send.min(self.fifo_in.len());
                    self.fifo_in.drain(..n).collect()
                }
            };
            let port = (cmd & 3) as usize;
            let reply = match packet.first() {
                Some(0x01) => self
                    .pads
                    .get_mut(port)
                    .and_then(Option::as_mut)
                    .map(|p| p.transfer(&packet)),
                Some(0x81) => self.cards[port & 1].as_mut().map(|c| c.transfer(&packet)),
                _ => None,
            };
            self.recv1 = if reply.is_some() {
                RECV1_CONNECTED
            } else {
                RECV1_NO_DEVICE
            };
            let reply = reply.unwrap_or_default();
            let reply: Vec<u8> = reply
                .into_iter()
                .chain(std::iter::repeat(0xFF))
                .take(recv)
                .collect();
            self.fifo_out.extend(&reply);
            self.replies.push_back(reply);
        }
        self.recv2 = 0xF;
        self.recv3 = 0;
        self.istat |= 1;
    }

    /// Há respostas esperando o DMA 12.
    pub fn has_output(&self) -> bool {
        !self.replies.is_empty()
    }

    /// Resposta do próximo comando, para um bloco do DMA 12.
    pub fn pop_reply(&mut self) -> Vec<u8> {
        self.fifo_out.clear();
        self.replies.pop_front().unwrap_or_default()
    }

    /// Um bloco de comando vindo do DMA 11.
    pub fn push_block(&mut self, block: Vec<u8>) {
        self.in_blocks.push_back(block);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_to_empty_port_reports_no_device() {
        let mut s = Sio2::default();
        s.write(0x1F80_8200, (5 << 18) | (5 << 8) | 0x40);
        for b in [0x01, 0x42, 0, 0, 0] {
            s.write(0x1F80_8260, b);
        }
        assert_eq!(s.write(0x1F80_8268, 0xB1), Some(true));
        assert_eq!(s.read(0x1F80_826C), Some(RECV1_NO_DEVICE));
        assert_eq!(s.read(0x1F80_8264), Some(0xFF));
        assert_eq!(s.read(0x1F80_8268), Some(0xB0));
    }

    #[test]
    fn pad_on_port_zero_answers_poll() {
        let mut s = Sio2::default();
        s.pads[0] = Some(super::super::pad::Pad::default());
        s.write(0x1F80_8200, (5 << 18) | (5 << 8) | 0x40);
        for b in [0x01, 0x42, 0, 0, 0] {
            s.write(0x1F80_8260, b);
        }
        s.write(0x1F80_8268, 1);
        assert_eq!(s.read(0x1F80_826C), Some(RECV1_CONNECTED));
        let out: Vec<_> = (0..5).filter_map(|_| s.read(0x1F80_8264)).collect();
        assert_eq!(out, vec![0xFF, 0x41, 0x5A, 0xFF, 0xFF]);
    }

    #[test]
    fn dma_blocks_hold_one_command_each() {
        let mut s = Sio2::default();
        s.cards[0] = Some(super::super::memcard::Memcard::blank());
        s.write(0x1F80_8200, (4 << 18) | (4 << 8) | 2);
        s.write(0x1F80_8204, (5 << 18) | (5 << 8) | 2);
        let mut a = vec![0x81, 0x11, 0, 0];
        a.resize(16, 0xEE);
        s.push_block(a);
        s.push_block(vec![0x81, 0x28, 0, 0, 0, 0xEE, 0xEE, 0xEE]);
        s.write(0x1F80_8268, 1);
        assert_eq!(s.pop_reply(), vec![0xFF, 0xFF, 0x2B, 0x55]);
        assert_eq!(s.pop_reply(), vec![0xFF, 0xFF, 0x2B, 0x55, 0x55]);
    }
}

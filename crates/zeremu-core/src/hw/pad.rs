//! DualShock 2 no protocolo da SIO2: modos digital, analógico e com pressão, modo de
//! configuração e as consultas que a `padman` faz ao detectar o controle.

/// Estado do controle vindo do host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PadInput {
    /// Bits de botão na ordem do protocolo (Select = bit 0 ... Quadrado = bit 15),
    /// 1 = pressionado.
    pub buttons: u16,
    /// Analógico esquerdo (0..=255, centro 0x80, Y para baixo).
    pub lx: u8,
    pub ly: u8,
    /// Analógico direito.
    pub rx: u8,
    pub ry: u8,
}

impl Default for PadInput {
    fn default() -> Self {
        Self {
            buttons: 0,
            lx: 0x80,
            ly: 0x80,
            rx: 0x80,
            ry: 0x80,
        }
    }
}

/// Ordem dos 12 bytes de pressão: →, ←, ↑, ↓, △, ○, ✕, □, L1, R1, L2, R2 (bits do protocolo).
const PRESSURE_BITS: [u16; 12] = [5, 7, 4, 6, 12, 13, 14, 15, 10, 11, 8, 9];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Pad {
    pub input: PadInput,
    analog: bool,
    pressure: bool,
    config: bool,
}

impl Pad {
    fn mode_id(&self) -> u8 {
        if self.config {
            0xF3
        } else if self.pressure {
            0x79
        } else if self.analog {
            0x73
        } else {
            0x41
        }
    }

    /// Resposta do modo normal ao comando 0x42 (botões, analógicos e pressões).
    fn poll_data(&self) -> Vec<u8> {
        let i = self.input;
        let b = !i.buttons;
        let mut d = vec![b as u8, (b >> 8) as u8];
        if self.analog || self.pressure {
            d.extend([i.rx, i.ry, i.lx, i.ly]);
        }
        if self.pressure {
            d.extend(
                PRESSURE_BITS
                    .iter()
                    .map(|&bit| if i.buttons >> bit & 1 != 0 { 0xFF } else { 0 }),
            );
        }
        d
    }

    /// Processa um pacote completo (começando no byte 0x01) e devolve a resposta do mesmo
    /// tamanho.
    pub fn transfer(&mut self, cmd: &[u8]) -> Vec<u8> {
        let op = cmd.get(1).copied().unwrap_or(0);
        let arg = cmd.get(3).copied().unwrap_or(0);
        let id = self.mode_id();
        let data: Vec<u8> = match op {
            0x42 => self.poll_data(),
            0x43 => {
                let d = if self.config {
                    vec![0; 6]
                } else {
                    self.poll_data()
                };
                self.config = arg == 1;
                d
            }
            _ if !self.config => self.poll_data(),
            0x40 => vec![0, 0, 2, 0, 0, 0x5A],
            0x41 => {
                if self.analog {
                    vec![0xFF, 0xFF, 3, 0, 0, 0x5A]
                } else {
                    vec![0; 6]
                }
            }
            0x44 => {
                self.analog = arg == 1;
                if !self.analog {
                    self.pressure = false;
                }
                vec![0; 6]
            }
            0x45 => vec![3, 2, u8::from(self.analog), 2, 1, 0],
            0x46 => {
                if arg == 0 {
                    vec![0, 0, 1, 2, 0, 0x0A]
                } else {
                    vec![0, 0, 1, 1, 1, 0x14]
                }
            }
            0x47 => vec![0, 0, 2, 0, 1, 0],
            0x4C => {
                if arg == 0 {
                    vec![0, 0, 0, 4, 0, 0]
                } else {
                    vec![0, 0, 0, 7, 0, 0]
                }
            }
            0x4D => vec![0xFF; 6],
            0x4F => {
                self.analog = true;
                self.pressure = true;
                vec![0, 0, 0, 0, 0, 0x5A]
            }
            _ => vec![0; 6],
        };
        let mut out = vec![0xFF, id, 0x5A];
        out.extend(data);
        out.resize(cmd.len(), 0);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poll(p: &mut Pad) -> Vec<u8> {
        p.transfer(&[
            1, 0x42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ])
    }

    #[test]
    fn digital_poll_reports_active_low_buttons() {
        let mut p = Pad::default();
        p.input.buttons = 1 << 14; // ✕
        let r = p.transfer(&[1, 0x42, 0, 0, 0]);
        assert_eq!(r, vec![0xFF, 0x41, 0x5A, 0xFF, !(1u8 << 6)]);
    }

    #[test]
    fn config_mode_switches_to_analog_and_pressure() {
        let mut p = Pad::default();
        p.transfer(&[1, 0x43, 0, 1, 0]);
        assert_eq!(p.transfer(&[1, 0x45, 0, 0, 0, 0, 0, 0, 0])[1], 0xF3);
        p.transfer(&[1, 0x44, 0, 1, 3, 0, 0, 0, 0]);
        p.transfer(&[1, 0x4F, 0, 0xFF, 0xFF, 3, 0, 0, 0]);
        p.transfer(&[1, 0x43, 0, 0, 0, 0, 0, 0, 0]);
        p.input.buttons = 1 << 4; // ↑
        p.input.lx = 0x10;
        let r = poll(&mut p);
        assert_eq!(&r[..3], &[0xFF, 0x79, 0x5A]);
        assert_eq!(r[7], 0x10);
        assert_eq!(r[11], 0xFF, "pressão do ↑");
        assert_eq!(r[9], 0, "→ solto");
    }
}

//! Estado de um DualShock 2.

use gilrs::Button as Hb;

/// Botões do DualShock 2. O valor é o bit na palavra de botões do protocolo do pad
/// (que no console é ativo em nível baixo; aqui guardamos 1 = pressionado).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum Button {
    Select = 1 << 0,
    L3 = 1 << 1,
    R3 = 1 << 2,
    Start = 1 << 3,
    Up = 1 << 4,
    Right = 1 << 5,
    Down = 1 << 6,
    Left = 1 << 7,
    L2 = 1 << 8,
    R2 = 1 << 9,
    L1 = 1 << 10,
    R1 = 1 << 11,
    Triangle = 1 << 12,
    Circle = 1 << 13,
    Cross = 1 << 14,
    Square = 1 << 15,
}

impl Button {
    pub const ALL: [Self; 16] = [
        Self::Select,
        Self::L3,
        Self::R3,
        Self::Start,
        Self::Up,
        Self::Right,
        Self::Down,
        Self::Left,
        Self::L2,
        Self::R2,
        Self::L1,
        Self::R1,
        Self::Triangle,
        Self::Circle,
        Self::Cross,
        Self::Square,
    ];

    /// Rótulo curto para a interface.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Select => "SELECT",
            Self::L3 => "L3",
            Self::R3 => "R3",
            Self::Start => "START",
            Self::Up => "↑",
            Self::Right => "→",
            Self::Down => "↓",
            Self::Left => "←",
            Self::L2 => "L2",
            Self::R2 => "R2",
            Self::L1 => "L1",
            Self::R1 => "R1",
            Self::Triangle => "△",
            Self::Circle => "○",
            Self::Cross => "✕",
            Self::Square => "□",
        }
    }

    /// Botões do host que acionam este botão (layout posicional: Sul = ✕, Leste = ○...).
    #[must_use]
    pub const fn host_buttons(self) -> &'static [Hb] {
        match self {
            Self::Select => &[Hb::Select],
            Self::L3 => &[Hb::LeftThumb],
            Self::R3 => &[Hb::RightThumb],
            Self::Start => &[Hb::Start],
            Self::Up => &[Hb::DPadUp],
            Self::Right => &[Hb::DPadRight],
            Self::Down => &[Hb::DPadDown],
            Self::Left => &[Hb::DPadLeft],
            Self::L2 => &[Hb::LeftTrigger2],
            Self::R2 => &[Hb::RightTrigger2],
            Self::L1 => &[Hb::LeftTrigger],
            Self::R1 => &[Hb::RightTrigger],
            Self::Triangle => &[Hb::North],
            Self::Circle => &[Hb::East],
            Self::Cross => &[Hb::South],
            Self::Square => &[Hb::West],
        }
    }
}

/// Posição de um analógico no formato do pad: 0..=255, centro 0x80, Y cresce para baixo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StickPos {
    pub x: u8,
    pub y: u8,
}

impl Default for StickPos {
    fn default() -> Self {
        Self { x: 0x80, y: 0x80 }
    }
}

impl StickPos {
    /// Converte eixos do host (-1..1, Y para cima) para o formato do pad.
    #[must_use]
    pub fn from_axes(x: f32, y: f32) -> Self {
        let conv = |v: f32| ((v.clamp(-1.0, 1.0) + 1.0) * 127.5).round() as u8;
        Self {
            x: conv(x),
            y: conv(-y),
        }
    }

    /// Deslocamento normalizado (-1..1) para desenhar.
    #[must_use]
    pub fn normalized(self) -> (f32, f32) {
        let n = |v: u8| (f32::from(v) - 127.5) / 127.5;
        (n(self.x), n(self.y))
    }
}

/// Estado completo de um pad.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PadState {
    /// Bits de [`Button`], 1 = pressionado.
    pub buttons: u16,
    pub left: StickPos,
    pub right: StickPos,
}

impl PadState {
    pub fn press(&mut self, b: Button) {
        self.buttons |= b as u16;
    }

    #[must_use]
    pub fn is_pressed(&self, b: Button) -> bool {
        self.buttons & b as u16 != 0
    }

    /// Palavra de botões como o console lê (ativo em nível baixo).
    #[must_use]
    pub fn wire_buttons(&self) -> u16 {
        !self.buttons
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stick_center_and_extremes() {
        assert_eq!(StickPos::from_axes(0.0, 0.0), StickPos { x: 128, y: 128 });
        assert_eq!(StickPos::from_axes(-1.0, 1.0), StickPos { x: 0, y: 0 });
        assert_eq!(StickPos::from_axes(1.0, -1.0), StickPos { x: 255, y: 255 });
        assert_eq!(StickPos::from_axes(5.0, 0.0).x, 255);
    }

    #[test]
    fn wire_format_is_active_low() {
        let mut s = PadState::default();
        s.press(Button::Cross);
        assert!(s.is_pressed(Button::Cross));
        assert_eq!(s.wire_buttons(), !(1u16 << 14));
    }

    #[test]
    fn every_button_has_distinct_bit() {
        let all = Button::ALL.iter().fold(0u16, |acc, b| {
            assert_eq!(acc & *b as u16, 0);
            acc | *b as u16
        });
        assert_eq!(all, u16::MAX);
    }
}

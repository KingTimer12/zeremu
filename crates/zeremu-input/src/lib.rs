//! Controles: lê gamepads do host (XInput, DirectInput, SDL mappings via `gilrs`) e expõe o
//! estado no formato do DualShock 2.

mod pad;

pub use pad::{Button, PadState, StickPos};

use gilrs::{Axis, EventType, Gilrs};

/// Erro ao iniciar o subsistema de controles.
#[derive(Debug, thiserror::Error)]
#[error("falha ao iniciar os controles: {0}")]
pub struct InputError(String);

/// Controle conectado.
#[derive(Debug, Clone, PartialEq)]
pub struct Controller {
    /// Id estável enquanto o controle estiver conectado.
    pub id: usize,
    pub name: String,
    pub state: PadState,
}

/// Todos os controles do host.
pub struct Input {
    gilrs: Gilrs,
}

impl std::fmt::Debug for Input {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Input").finish_non_exhaustive()
    }
}

impl Input {
    /// Inicia o backend de gamepads.
    ///
    /// # Errors
    /// [`InputError`] se o sistema não oferecer acesso a gamepads.
    pub fn new() -> Result<Self, InputError> {
        Gilrs::new()
            .map(|gilrs| Self { gilrs })
            .map_err(|e| InputError(e.to_string()))
    }

    /// Consome os eventos pendentes. Devolve `true` se algo mudou (botão, eixo ou conexão).
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Some(ev) = self.gilrs.next_event() {
            changed |= !matches!(
                ev.event,
                EventType::Dropped | EventType::ForceFeedbackEffectCompleted
            );
        }
        changed
    }

    /// Controles conectados com o estado atual.
    #[must_use]
    pub fn controllers(&self) -> Vec<Controller> {
        self.gilrs
            .gamepads()
            .filter(|(_, g)| g.is_connected())
            .map(|(id, g)| {
                let mut state = PadState::default();
                for b in Button::ALL {
                    if b.host_buttons().iter().any(|hb| g.is_pressed(*hb)) {
                        state.press(b);
                    }
                }
                // Gatilhos analógicos (L2/R2) contam como pressionados a partir de 50%.
                if g.value(Axis::LeftZ) > 0.5 {
                    state.press(Button::L2);
                }
                if g.value(Axis::RightZ) > 0.5 {
                    state.press(Button::R2);
                }
                state.left =
                    StickPos::from_axes(g.value(Axis::LeftStickX), g.value(Axis::LeftStickY));
                state.right =
                    StickPos::from_axes(g.value(Axis::RightStickX), g.value(Axis::RightStickY));
                Controller {
                    id: usize::from(id),
                    name: g.name().to_owned(),
                    state,
                }
            })
            .collect()
    }
}

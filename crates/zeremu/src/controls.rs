//! Página de controles: lista os gamepads e desenha o DualShock 2 em tempo real.

use crate::app::{Zeremu, page_frame};
use higanbana_gpui::components::*;
use higanbana_gpui::prelude::*;
use zeremu_input::{Button, PadState, StickPos};

/// Detecta botões recém-pressionados (borda de subida).
#[derive(Debug, Default, Clone, Copy)]
pub struct PadEdges {
    held: u16,
}

impl PadEdges {
    /// Recebe os botões pressionados agora e devolve os que acabaram de descer.
    pub fn update(&mut self, now: u16) -> u16 {
        let down = now & !self.held;
        self.held = now;
        down
    }
}

pub fn render(v: &Zeremu, cx: &mut RenderCx<'_, Zeremu>) -> Element<Zeremu> {
    let body = if v.input.is_none() {
        EmptyState::new("Controles indisponíveis")
            .icon("circle-alert")
            .description("O sistema não ofereceu acesso a gamepads. Veja o Registro para o erro.")
            .render(cx)
    } else if v.pads.is_empty() {
        EmptyState::new("Nenhum controle conectado")
            .icon("gamepad")
            .description("Conecte um controle (Xbox, DualShock, DualSense ou genérico). Ele aparece aqui na hora.")
            .render(cx)
    } else {
        connected(v, cx)
    };
    page_frame(
        cx,
        "Controles",
        "Gamepads do computador mapeados para o DualShock 2 (porta 1).",
        None,
        body,
    )
}

fn connected(v: &Zeremu, cx: &mut RenderCx<'_, Zeremu>) -> Element<Zeremu> {
    let theme = cx.theme().clone();
    let mut list = div().flex_col().gap(4.0).w(260.0).flex_shrink_0();
    for (i, p) in v.pads.iter().enumerate() {
        let active = i == v.pad_view;
        let port = if i == 0 {
            "Porta 1"
        } else {
            "Não usado ainda"
        };
        list = list.child(
            div()
                .id(("pad", i))
                .flex_col()
                .gap(2.0)
                .p(10.0)
                .rounded(theme.radius)
                .cursor_pointer()
                .border(1.0, if active { theme.ring } else { theme.border })
                .when(active, |e| e.bg(theme.accent))
                .hover(move |s| s.bg(theme.accent))
                .on_click(move |v: &mut Zeremu, _, cx| {
                    v.pad_view = i;
                    cx.notify();
                })
                .child(
                    text(p.name.clone())
                        .text_size(14.0)
                        .font_weight(600)
                        .line_clamp(1),
                )
                .child(
                    text(port)
                        .text_size(12.0)
                        .text_color(theme.muted_foreground),
                ),
        );
    }
    let state = v.pads.get(v.pad_view).map(|p| p.state).unwrap_or_default();
    let card = Card::new()
        .header(
            CardHeader::new("DualShock 2")
                .description("Pressione os botões para testar o mapeamento."),
        )
        .content(pad_diagram(&state, &theme))
        .render(cx);
    let help = text("Na Biblioteca: D-pad navega, ✕ inicia, ○ para. L1/R1 trocam de página.")
        .text_size(12.0)
        .text_color(theme.muted_foreground);
    div().gap(24.0).items_start().child(list).child(
        div()
            .flex_col()
            .gap(12.0)
            .flex_1()
            .min_w(0.0)
            .child(card)
            .child(help),
    )
}

/// Botão redondo ou pílula; aceso quando pressionado.
fn key(label: &'static str, on: bool, w: f32, t: &Theme) -> Element<Zeremu> {
    div()
        .w(w)
        .h(32.0)
        .rounded_full()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .border(1.0, if on { t.primary } else { t.border })
        .bg(if on { t.primary } else { t.muted })
        .text_color(if on {
            t.primary_foreground
        } else {
            t.muted_foreground
        })
        .text_size(13.0)
        .font_weight(600)
        .child(label)
}

fn b(s: &PadState, btn: Button, w: f32, t: &Theme) -> Element<Zeremu> {
    key(btn.label(), s.is_pressed(btn), w, t)
}

/// Cruz de 3x3 com quatro botões.
fn cross(s: &PadState, [up, left, right, down]: [Button; 4], t: &Theme) -> Element<Zeremu> {
    let gap = || div().size(32.0).flex_shrink_0();
    let row = |a: Element<Zeremu>, m: Element<Zeremu>, c: Element<Zeremu>| {
        div().gap(4.0).child(a).child(m).child(c)
    };
    div()
        .flex_col()
        .gap(4.0)
        .child(row(gap(), b(s, up, 32.0, t), gap()))
        .child(row(b(s, left, 32.0, t), gap(), b(s, right, 32.0, t)))
        .child(row(gap(), b(s, down, 32.0, t), gap()))
}

/// Analógico: círculo com um ponto na posição atual.
fn stick(pos: StickPos, pressed: bool, label: &'static str, t: &Theme) -> Element<Zeremu> {
    const R: f32 = 44.0;
    const DOT: f32 = 16.0;
    let (x, y) = pos.normalized();
    let dot = div()
        .absolute()
        .left(R - DOT / 2.0 + x * (R - DOT / 2.0))
        .top(R - DOT / 2.0 + y * (R - DOT / 2.0))
        .size(DOT)
        .rounded_full()
        .bg(if pressed { t.primary } else { t.foreground });
    let ring = div()
        .relative()
        .size(R * 2.0)
        .rounded_full()
        .border(2.0, t.border)
        .bg(t.muted)
        .child(dot);
    div().flex_col().items_center().gap(6.0).child(ring).child(
        text(format!("{label}  {:3} {:3}", pos.x, pos.y))
            .text_size(11.0)
            .text_color(t.muted_foreground),
    )
}

fn pad_diagram(s: &PadState, t: &Theme) -> Element<Zeremu> {
    let shoulders = |l2, l1, r1, r2| {
        div()
            .justify_between()
            .child(
                div()
                    .gap(6.0)
                    .child(b(s, l2, 56.0, t))
                    .child(b(s, l1, 56.0, t)),
            )
            .child(
                div()
                    .gap(6.0)
                    .child(b(s, r1, 56.0, t))
                    .child(b(s, r2, 56.0, t)),
            )
    };
    let middle = div()
        .flex_col()
        .items_center()
        .gap(8.0)
        .child(div().gap(8.0).child(b(s, Button::Select, 72.0, t)).child(b(
            s,
            Button::Start,
            72.0,
            t,
        )))
        .child(
            text(format!("botões {:#06x}", s.wire_buttons()))
                .text_size(11.0)
                .text_color(t.muted_foreground),
        );
    let top = div()
        .items_center()
        .justify_between()
        .child(cross(
            s,
            [Button::Up, Button::Left, Button::Right, Button::Down],
            t,
        ))
        .child(middle)
        .child(cross(
            s,
            [
                Button::Triangle,
                Button::Square,
                Button::Circle,
                Button::Cross,
            ],
            t,
        ));
    let sticks = div()
        .justify_center()
        .gap(48.0)
        .child(stick(s.left, s.is_pressed(Button::L3), "L3", t))
        .child(stick(s.right, s.is_pressed(Button::R3), "R3", t));
    div()
        .flex_col()
        .gap(20.0)
        .max_w(560.0)
        .child(shoulders(Button::L2, Button::L1, Button::R1, Button::R2))
        .child(top)
        .child(sticks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edges_fire_once_per_press() {
        let mut e = PadEdges::default();
        assert_eq!(e.update(0b01), 0b01);
        assert_eq!(e.update(0b01), 0);
        assert_eq!(e.update(0b11), 0b10);
        assert_eq!(e.update(0), 0);
        assert_eq!(e.update(0b01), 0b01);
    }
}

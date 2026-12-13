//! Página "Tela": o quadro que o GS emulado está exibindo.

use crate::app::{Zeremu, page_frame};
use higanbana_gpui::ObjectFit;
use higanbana_gpui::components::*;
use higanbana_gpui::prelude::*;
use zeremu_core::Frame;

/// Prepara um quadro do GS para a UI: dobra as linhas de quadros de um campo só (entrelaçado,
/// 640x224) para manter a proporção 4:3, e força alfa opaco.
pub fn to_display(f: Frame) -> (u32, u32, Vec<u8>) {
    let Frame {
        width,
        height,
        mut rgba,
    } = f;
    for px in rgba.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    if height * 2 > width {
        return (width, height, rgba);
    }
    let row = width as usize * 4;
    let mut out = Vec::with_capacity(rgba.len() * 2);
    for line in rgba.chunks_exact(row) {
        out.extend_from_slice(line);
        out.extend_from_slice(line);
    }
    (width, height * 2, out)
}

pub fn render(v: &Zeremu, cx: &mut RenderCx<'_, Zeremu>) -> Element<Zeremu> {
    let theme = cx.theme().clone();
    let stop = Button::new("screen-stop", "Parar")
        .variant(Variant::Outline)
        .disabled(v.session.is_none())
        .on_click(|v: &mut Zeremu, _, cx| {
            v.stop();
            cx.notify();
        })
        .render(cx);
    let body = match (&v.screen, &v.session) {
        (Some(img_src), _) => div()
            .flex_1()
            .min_h(0.0)
            .bg(rgb(0x000000))
            .rounded(theme.radius)
            .items_center()
            .justify_center()
            .child(
                img(img_src.clone())
                    .size_full()
                    .object_fit(ObjectFit::Contain),
            ),
        (None, Some(_)) => EmptyState::new("Ligando o console…")
            .description("A imagem aparece quando o GS mostrar o primeiro quadro.")
            .render(cx),
        (None, None) => EmptyState::new("Nada em execução")
            .description("Inicie um jogo na Biblioteca para ver a tela aqui.")
            .render(cx),
    };
    let subtitle = match &v.session {
        Some(_) => "Saída de vídeo do GS (software).",
        None => "Último quadro da execução anterior.",
    };
    page_frame(cx, "Tela", subtitle, Some(stop), body)
}

//! Configurações: pasta de jogos e BIOS.

use crate::app::{Zeremu, page_frame};
use higanbana_gpui::components::*;
use higanbana_gpui::prelude::*;
use std::path::PathBuf;

fn as_path(s: &str) -> Option<PathBuf> {
    let s = s.trim();
    (!s.is_empty()).then(|| PathBuf::from(s))
}

pub fn render(v: &Zeremu, cx: &mut RenderCx<'_, Zeremu>) -> Element<Zeremu> {
    let roms = FileField::new("roms", &v.roms_field, |v: &mut Zeremu| &mut v.roms_field)
        .placeholder("Ex.: D:\\jogos\\PS2")
        .width(520.0)
        .on_browse(|v: &mut Zeremu, cx| {
            if let Some(dir) = rfd::FileDialog::new()
                .set_title("Pasta dos jogos")
                .pick_folder()
            {
                v.roms_field.set_text(dir.display().to_string());
                cx.notify();
            }
        })
        .render(cx);
    let bios = FileField::new("bios", &v.bios_field, |v: &mut Zeremu| &mut v.bios_field)
        .placeholder("Dump da BIOS do seu console (.bin, 4 MiB)")
        .width(520.0)
        .invalid(matches!(v.bios, Some(Err(_))))
        .on_browse(|v: &mut Zeremu, cx| {
            if let Some(f) = rfd::FileDialog::new()
                .set_title("BIOS do PS2")
                .add_filter("BIOS", &["bin", "rom0", "rom"])
                .pick_file()
            {
                v.bios_field.set_text(f.display().to_string());
                cx.notify();
            }
        })
        .render(cx);
    let bios_err = match &v.bios {
        Some(Err(e)) => Some(e.clone()),
        _ => None,
    };
    let roms = Field::new("Pasta dos jogos", roms)
        .description("Imagens .iso nesta pasta aparecem na Biblioteca.")
        .render(cx);
    let bios = Field::new("BIOS", bios)
        .description("Necessária para jogar: o console liga pela BIOS, como um PS2 de verdade.")
        .error(bios_err)
        .render(cx);
    let fast = Switch::new("fast-boot", v.cfg.fast_boot)
        .on_change(|v: &mut Zeremu, on, _| {
            v.cfg.fast_boot = on;
            v.save_config();
        })
        .render(cx);
    let fast = Field::new("Pular o menu da BIOS", fast)
        .description("Carrega o jogo assim que o console liga, sem passar pela tela do PS2.")
        .render(cx);
    let save =
        Button::new("save", "Salvar")
            .icon(icon("check"))
            .on_click(|v: &mut Zeremu, _, cx| {
                let roms = as_path(v.roms_field.text());
                let changed = roms != v.cfg.roms_dir;
                v.cfg.roms_dir = roms;
                v.cfg.bios_path = as_path(v.bios_field.text());
                v.check_bios();
                v.save_config();
                v.toasts.push_success("Configurações salvas");
                if changed {
                    v.games.clear();
                    v.rescan(cx);
                }
                cx.notify();
            });
    let mut body = div()
        .flex_col()
        .gap(20.0)
        .max_w(640.0)
        .child(roms)
        .child(bios)
        .child(fast);
    if let Some(Ok(info)) = &v.bios {
        body = body.child(
            Callout::new(CalloutKind::Success, "BIOS reconhecida")
                .description(format!(
                    "Versão {} · {} · compilada em {}",
                    info.version, info.region, info.date
                ))
                .render(cx),
        );
    }
    body = body.child(div().child(save.render(cx)));
    let note =
        text("A BIOS é protegida por direitos autorais: use apenas o dump do seu próprio console.")
            .text_size(12.0)
            .text_color(cx.theme().muted_foreground);
    page_frame(
        cx,
        "Configurações",
        "Onde ficam seus jogos e a BIOS.",
        None,
        body.child(note),
    )
}

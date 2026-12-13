//! Biblioteca: grade de jogos da pasta configurada.

use crate::app::{Page, Scan, Zeremu, page_frame};
use higanbana_gpui::components::*;
use higanbana_gpui::prelude::*;
use higanbana_gpui::style::{GradientDir, LinearGradient};
use zeremu_core::{GameInfo, Region};

/// Colunas da grade (também usadas pela navegação do controle).
pub const COLUMNS: usize = 4;
const CARD_W: f32 = 196.0;
const COVER_H: f32 = 248.0;

pub fn render(v: &Zeremu, cx: &mut RenderCx<'_, Zeremu>) -> Element<Zeremu> {
    let refresh = Button::new("rescan", "Atualizar")
        .variant(Variant::Outline)
        .icon(icon("refresh-cw"))
        .disabled(v.cfg.roms_dir.is_none() || matches!(v.scan, Scan::Running))
        .on_click(|v: &mut Zeremu, _, cx| v.rescan(cx))
        .render(cx);
    let body = if v.cfg.roms_dir.is_none() {
        EmptyState::new("Escolha a pasta dos jogos")
            .icon("folder-open")
            .description("Aponte para a pasta com suas imagens .iso de PS2.")
            .action(
                Button::new("go-settings", "Abrir configurações")
                    .on_click(|v: &mut Zeremu, _, cx| {
                        v.page = Page::Settings;
                        cx.notify();
                    })
                    .render(cx),
            )
            .render(cx)
    } else if matches!(v.scan, Scan::Running) && v.games.is_empty() {
        div()
            .flex_1()
            .items_center()
            .justify_center()
            .gap(10.0)
            .child(Spinner::new("scan").size(18.0).render(cx))
            .child("Lendo discos…")
    } else if v.games.is_empty() {
        EmptyState::new("Nenhum jogo encontrado")
            .icon("disc-3")
            .description("A pasta não tem imagens .iso de PS2 legíveis. Erros por arquivo ficam no Registro.")
            .render(cx)
    } else {
        grid(v, cx)
    };
    page_frame(
        cx,
        "Biblioteca",
        "Seus jogos de PlayStation 2.",
        Some(refresh),
        body,
    )
}

fn grid(v: &Zeremu, cx: &mut RenderCx<'_, Zeremu>) -> Element<Zeremu> {
    let theme = cx.theme().clone();
    let search = Input::new("search", &v.search, |v: &mut Zeremu| &mut v.search)
        .placeholder("Buscar por nome ou serial")
        .prefix("search")
        .width(320.0)
        .on_change(|_, _, cx| cx.notify())
        .render(cx);
    let visible = v.visible_games();
    let count = text(format!("{} de {} jogos", visible.len(), v.games.len()))
        .text_size(13.0)
        .text_color(theme.muted_foreground);
    let toolbar = div()
        .items_center()
        .justify_between()
        .flex_shrink_0()
        .child(search)
        .child(count);

    let mut rows = div().flex_col().gap(20.0).pb(8.0);
    for chunk in visible.chunks(COLUMNS) {
        let mut row = div().gap(20.0);
        for &i in chunk {
            row = row.child(card(v, i, cx));
        }
        rows = rows.child(row);
    }
    let details = details(v, cx);
    div()
        .flex_1()
        .min_h(0.0)
        .gap(24.0)
        .child(
            div()
                .flex_1()
                .min_w(0.0)
                .flex_col()
                .gap(16.0)
                .child(toolbar)
                .child(scroll("games").flex_1().min_h(0.0).child(rows)),
        )
        .child(details)
}

fn region_color(r: Region, t: &Theme) -> Color {
    match r {
        Region::NtscU => t.base.blue,
        Region::Pal => t.base.green,
        Region::NtscJ => t.base.red,
        Region::NtscK | Region::NtscC => t.base.yellow,
        Region::Unknown => t.muted_foreground,
    }
}

/// Capa gerada: ainda não há capas reais, então usa a cor da região e o serial.
fn cover(g: &GameInfo, t: &Theme) -> Element<Zeremu> {
    let c = region_color(g.region, t);
    div()
        .w_full()
        .h(COVER_H)
        .rounded(t.radius)
        .overflow_hidden()
        .flex_col()
        .justify_between()
        .p(14.0)
        .bg_gradient(LinearGradient::new(
            GradientDir::Down,
            vec![(0.0, c.alpha(0.55)), (1.0, t.card)],
        ))
        .child(
            text("PlayStation 2")
                .text_size(11.0)
                .font_weight(600)
                .text_color(t.foreground.alpha(0.7)),
        )
        .child(
            div().justify_center().child(
                icon("disc-3")
                    .size(56.0)
                    .text_color(t.foreground.alpha(0.5)),
            ),
        )
        .child(
            text(g.title.clone())
                .text_size(15.0)
                .font_bold()
                .line_clamp(3),
        )
}

fn card(v: &Zeremu, i: usize, cx: &mut RenderCx<'_, Zeremu>) -> Element<Zeremu> {
    let t = cx.theme().clone();
    let g = &v.games[i];
    let selected = i == v.selected;
    let running = v.session.as_ref().is_some_and(|s| s.game.path == g.path);
    let mut meta = div()
        .items_center()
        .gap(6.0)
        .child(Tag::outline(g.region.to_string()).xsmall().render(cx));
    if running {
        meta = meta.child(Tag::secondary("rodando").xsmall().render(cx));
    }
    div()
        .id(("game", i))
        .w(CARD_W)
        .flex_col()
        .gap(8.0)
        .p(6.0)
        .rounded(t.radius_lg)
        .cursor_pointer()
        .border(2.0, if selected { t.ring } else { Color::TRANSPARENT })
        .hover(move |s| s.bg(t.accent))
        .on_click(move |v: &mut Zeremu, _, cx| {
            v.selected = i;
            cx.notify();
        })
        .on_double_click(move |v: &mut Zeremu, _, cx| v.start(i, cx))
        .child(cover(g, &t))
        .child(
            div()
                .flex_col()
                .gap(4.0)
                .px(4.0)
                .child(
                    text(g.serial.clone())
                        .text_size(12.0)
                        .text_color(t.muted_foreground),
                )
                .child(meta),
        )
}

fn details(v: &Zeremu, cx: &mut RenderCx<'_, Zeremu>) -> Element<Zeremu> {
    let t = cx.theme().clone();
    let Some(g) = v.games.get(v.selected) else {
        return div();
    };
    let row = |k: &'static str, val: String| {
        div()
            .justify_between()
            .gap(12.0)
            .text_size(13.0)
            .child(text(k).text_color(t.muted_foreground))
            .child(text(val).whitespace_nowrap())
    };
    let gb = g.size_bytes as f64 / 1_073_741_824.0;
    let running = v.session.is_some();
    let action = if running {
        Button::new("stop", "Parar")
            .variant(Variant::Destructive)
            .icon(icon("pause"))
            .full_width()
            .on_click(|v: &mut Zeremu, _, cx| {
                v.stop();
                cx.notify();
            })
    } else {
        Button::new("start", "Iniciar")
            .icon(icon("play"))
            .full_width()
            .on_click(|v: &mut Zeremu, _, cx| v.start(v.selected, cx))
    }
    .render(cx);
    let mut panel = div()
        .w(300.0)
        .flex_shrink_0()
        .flex_col()
        .gap(12.0)
        .p(16.0)
        .rounded(t.radius_lg)
        .border(1.0, t.border)
        .bg(t.card)
        .child(
            text(g.title.clone())
                .text_size(t.typography.lg)
                .font_weight(600),
        )
        .child(row("Serial", g.serial.clone()))
        .child(row("Região", g.region.to_string()))
        .child(row("Executável", g.cnf.boot_path.clone()))
        .child(row(
            "Vídeo",
            g.cnf.video_mode.clone().unwrap_or_else(|| "—".into()),
        ))
        .child(row(
            "Versão",
            g.cnf.version.clone().unwrap_or_else(|| "—".into()),
        ))
        .child(row("Tamanho", format!("{gb:.2} GB")))
        .child(action);
    if running {
        panel = panel.child(Progress::new("running").indeterminate().render(cx));
    }
    if let Some(out) = v.last_run.as_ref().filter(|o| o.serial == g.serial) {
        let kind = if out.ok {
            CalloutKind::Info
        } else {
            CalloutKind::Warning
        };
        let desc = format!(
            "{} — {} instruções em {:.2} s",
            out.summary,
            out.executed,
            out.elapsed.as_secs_f64()
        );
        panel = panel.child(
            Callout::new(kind, "Última execução")
                .description(desc)
                .render(cx),
        );
    }
    panel.child(
        text("Núcleo experimental: com BIOS o jogo dá boot e aparece na página Tela, com o primeiro controle na porta 1; há um memory card na entrada 1; ainda é lento, não há áudio nem vídeos (FMV). Detalhes no Registro.")
            .text_size(11.0)
            .text_color(t.muted_foreground),
    )
}

//! Estado da janela e moldura: barra de título, barra lateral e página ativa.

use crate::config::Config;
use crate::controls::{self, PadEdges};
use crate::emu::{self, Session};
use crate::{library, screen, settings};
use higanbana_gpui::components::*;
use higanbana_gpui::cx::Mailbox;
use higanbana_gpui::prelude::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use zeremu_core::{BiosInfo, GameInfo};
use zeremu_input::{Button as PadButton, Controller, Input};

/// Intervalo de leitura dos controles (~120 Hz).
const POLL: Duration = Duration::from_millis(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Library,
    Screen,
    Controls,
    Settings,
    Log,
}

impl Page {
    const ALL: [(Self, &'static str, &'static str); 5] = [
        (Self::Library, "Biblioteca", "disc-3"),
        (Self::Screen, "Tela", "tv"),
        (Self::Controls, "Controles", "gamepad"),
        (Self::Settings, "Configurações", "settings-2"),
        (Self::Log, "Registro", "scroll-text"),
    ];
}

/// Estado da biblioteca.
#[derive(Debug, Default)]
pub enum Scan {
    #[default]
    Idle,
    Running,
    Done,
}

pub struct Zeremu {
    pub cfg: Config,
    pub page: Page,
    pub side: SidebarState,
    pub toasts: Toasts,
    pub log: LogState,

    pub games: Vec<GameInfo>,
    pub scan: Scan,
    pub selected: usize,
    pub search: TextInputState,

    pub input: Option<Input>,
    pub pads: Vec<Controller>,
    pub pad_view: usize,
    pub edges: PadEdges,

    pub roms_field: TextInputState,
    pub bios_field: TextInputState,
    pub bios: Option<Result<BiosInfo, String>>,

    pub session: Option<Session>,
    pub last_run: Option<emu::Outcome>,
    /// Imagem da tela emulada (atualizada a cada quadro novo).
    pub screen: Option<ImageSource>,
}

impl Zeremu {
    pub fn new(cfg: Config) -> Self {
        let mut log = LogState::new();
        let input = match Input::new() {
            Ok(i) => Some(i),
            Err(e) => {
                log.push(LogLevel::Error, &e.to_string());
                None
            }
        };
        let text = |p: &Option<std::path::PathBuf>| {
            TextInputState::with_text(
                p.as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            )
        };
        let mut v = Self {
            page: Page::Library,
            side: SidebarState::default(),
            toasts: Toasts::new().max_visible(3),
            log,
            games: Vec::new(),
            scan: Scan::Idle,
            selected: 0,
            search: TextInputState::new(),
            input,
            pads: Vec::new(),
            pad_view: 0,
            edges: PadEdges::default(),
            roms_field: text(&cfg.roms_dir),
            bios_field: text(&cfg.bios_path),
            bios: None,
            session: None,
            last_run: None,
            screen: None,
            cfg,
        };
        v.check_bios();
        v
    }

    /// Jogos que batem com a busca.
    pub fn visible_games(&self) -> Vec<usize> {
        let q = self.search.text().trim().to_lowercase();
        (0..self.games.len())
            .filter(|&i| {
                let g = &self.games[i];
                q.is_empty()
                    || g.title.to_lowercase().contains(&q)
                    || g.serial.to_lowercase().contains(&q)
            })
            .collect()
    }

    pub fn check_bios(&mut self) {
        self.bios = self.cfg.bios_path.as_ref().map(|p| {
            BiosInfo::from_file(p)
                .map(|(i, _)| i)
                .map_err(|e| e.to_string())
        });
    }

    /// Relê a pasta de jogos numa thread do pool.
    pub fn rescan(&mut self, cx: &mut EventCx) {
        let Some(dir) = self.cfg.roms_dir.clone() else {
            return;
        };
        self.scan = Scan::Running;
        self.log.push(
            LogLevel::Info,
            &format!("procurando jogos em {}", dir.display()),
        );
        cx.spawn(
            move || zeremu_core::disc::scan_dir(&dir),
            |v: &mut Zeremu, (games, errors), cx| {
                for (p, e) in &errors {
                    v.log.push(LogLevel::Warn, &format!("{}: {e}", p.display()));
                }
                for g in &games {
                    v.log.push(
                        LogLevel::Info,
                        &format!(
                            "{} [{}] {} → {}",
                            g.title, g.serial, g.region, g.cnf.boot_path
                        ),
                    );
                }
                v.log.push(
                    LogLevel::Info,
                    &format!("{} jogo(s) encontrados", games.len()),
                );
                v.games = games;
                v.selected = v.selected.min(v.games.len().saturating_sub(1));
                v.scan = Scan::Done;
                cx.notify();
            },
        );
        cx.notify();
    }

    /// Inicia o jogo `idx` no núcleo.
    pub fn start(&mut self, idx: usize, cx: &mut EventCx) {
        if self.session.is_some() {
            self.toasts.push_error("Já existe um jogo em execução");
            cx.notify();
            return;
        }
        let Some(game) = self.games.get(idx).cloned() else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let bios = self
            .cfg
            .bios_path
            .clone()
            .filter(|_| matches!(self.bios, Some(Ok(_))));
        self.log.push(
            LogLevel::Info,
            &format!("iniciando {} ({})", game.title, game.serial),
        );
        let console = emu::Console::default();
        let screen = emu::Screen::default();
        let pad = emu::PadLink::default();
        if let Some(p) = self.pads.first() {
            *pad.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = emu::pad_input(&p.state);
        }
        let opts = emu::Options {
            fast_boot: self.cfg.fast_boot,
            memcard: crate::config::memcard_path(),
        };
        let (g, c, con, scr, pd) = (
            game.clone(),
            cancel.clone(),
            console.clone(),
            screen.clone(),
            pad.clone(),
        );
        cx.spawn(
            move || emu::run(&g, bios, &c, &con, &scr, &pd, &opts),
            |v: &mut Zeremu, out: emu::Outcome, cx| {
                v.drain_console();
                v.drain_screen();
                v.session = None;
                for d in &out.detail {
                    v.log.push(LogLevel::Info, d);
                }
                let level = if out.ok {
                    LogLevel::Info
                } else {
                    LogLevel::Warn
                };
                v.log
                    .push(level, &format!("{}: {}", out.serial, out.summary));
                let toast = Toast::new(format!("{} parou", out.serial))
                    .description(out.summary.clone())
                    .tone(if out.ok {
                        ToastTone::Info
                    } else {
                        ToastTone::Warning
                    });
                v.toasts.push(toast);
                v.last_run = Some(out);
                cx.notify();
            },
        );
        self.session = Some(Session {
            game,
            cancel,
            console,
            screen,
            pad,
        });
        self.screen = None;
        self.page = Page::Screen;
        cx.notify();
    }

    pub fn stop(&mut self) {
        if let Some(s) = &self.session {
            s.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn save_config(&mut self) {
        if let Err(e) = self.cfg.save() {
            self.log.push(LogLevel::Error, &format!("{e:#}"));
            self.toasts
                .push_error("Não foi possível salvar a configuração");
        }
    }

    /// Chamado pela thread de tick: lê os controles e aplica a navegação por gamepad.
    /// Passa para o registro o texto que o console emulado escreveu.
    fn drain_console(&mut self) -> bool {
        let Some(s) = &self.session else {
            return false;
        };
        let lines = s
            .console
            .lock()
            .map(|mut c| std::mem::take(&mut *c))
            .unwrap_or_default();
        for l in &lines {
            self.log.push(LogLevel::Info, l);
        }
        !lines.is_empty()
    }

    /// Copia para a imagem da UI o último quadro do GS, se houver um novo.
    fn drain_screen(&mut self) -> bool {
        let Some(s) = &self.session else {
            return false;
        };
        let Some(f) = s.screen.lock().ok().and_then(|mut f| f.take()) else {
            return false;
        };
        let (w, h, px) = screen::to_display(f);
        self.screen
            .get_or_insert_with(|| ImageData::dynamic(w, h))
            .set_frame(w, h, px);
        true
    }

    pub fn tick(&mut self, cx: &mut EventCx) {
        if self.drain_screen() && self.page == Page::Screen {
            cx.notify();
        }
        if self.drain_console() {
            cx.notify();
        }
        let Some(input) = self.input.as_mut() else {
            return;
        };
        if !input.poll() {
            return;
        }
        self.pads = input.controllers();
        self.pad_view = self.pad_view.min(self.pads.len().saturating_sub(1));
        let pressed = self.pads.iter().fold(0u16, |acc, p| acc | p.state.buttons);
        let down = self.edges.update(pressed);
        if let Some(s) = &self.session {
            // Jogando: o primeiro controle vai para a porta 1 e a UI não reage aos botões.
            let state = self.pads.first().map(|p| emu::pad_input(&p.state));
            if let Ok(mut p) = s.pad.lock() {
                *p = state.unwrap_or_default();
            }
            if self.page == Page::Screen {
                cx.notify();
                return;
            }
        }
        self.page_cycle(down);
        if self.page == Page::Library {
            self.gamepad_nav(down, cx);
        }
        cx.notify();
    }

    /// Navegação da biblioteca pelo controle: D-pad move, ✕ inicia, ○ para, L1/R1 trocam de página.
    fn gamepad_nav(&mut self, down: u16, cx: &mut EventCx) {
        let hit = |b: PadButton| down & b as u16 != 0;
        let visible = self.visible_games();
        if visible.is_empty() {
            return;
        }
        let pos = visible
            .iter()
            .position(|&i| i == self.selected)
            .unwrap_or(0);
        let cols = library::COLUMNS;
        let next = if hit(PadButton::Right) {
            pos + 1
        } else if hit(PadButton::Left) {
            pos.saturating_sub(1)
        } else if hit(PadButton::Down) {
            pos + cols
        } else if hit(PadButton::Up) {
            pos.saturating_sub(cols)
        } else {
            pos
        };
        self.selected = visible[next.min(visible.len() - 1)];
        if hit(PadButton::Cross) {
            self.start(self.selected, cx);
        }
        if hit(PadButton::Circle) {
            self.stop();
        }
    }

    fn page_cycle(&mut self, down: u16) {
        let idx = Page::ALL
            .iter()
            .position(|(p, ..)| *p == self.page)
            .unwrap_or(0);
        let n = Page::ALL.len();
        if down & PadButton::R1 as u16 != 0 {
            self.page = Page::ALL[(idx + 1) % n].0;
        } else if down & PadButton::L1 as u16 != 0 {
            self.page = Page::ALL[(idx + n - 1) % n].0;
        }
    }
}

/// Thread que pede um `tick` à janela a cada [`POLL`] até ela fechar.
pub fn spawn_ticker(mailbox: Mailbox<Zeremu>) {
    std::thread::Builder::new()
        .name("zeremu-input".into())
        .spawn(move || {
            mailbox.send(|v: &mut Zeremu, cx| {
                if v.cfg.roms_dir.is_some() {
                    v.rescan(cx);
                }
            });
            while mailbox.send(Zeremu::tick) {
                std::thread::sleep(POLL);
            }
        })
        .expect("criar thread de controles");
}

impl View for Zeremu {
    fn render(&mut self, cx: &mut RenderCx<'_, Self>) -> Element<Self> {
        let theme = cx.theme().clone();
        let title = title_bar(self, cx);
        let side = sidebar(self, cx);
        let page = match self.page {
            Page::Library => library::render(self, cx),
            Page::Screen => screen::render(self, cx),
            Page::Controls => controls::render(self, cx),
            Page::Settings => settings::render(self, cx),
            Page::Log => log_page(self, cx),
        };
        let toaster =
            Notifier::new("toasts", &self.toasts, |v: &mut Zeremu| &mut v.toasts).render(cx);
        div()
            .id("root")
            .size_full()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(title)
            .child(
                div()
                    .flex_1()
                    .min_h(0.0)
                    .child(side)
                    .child(div().flex_1().min_w(0.0).flex_col().child(page)),
            )
            .child(toaster)
    }

    fn on_close(&mut self, cx: &mut EventCx) -> bool {
        self.stop();
        self.cfg.placement = cx.window_placement().map(|p| p.encode());
        self.save_config();
        true
    }
}

fn title_bar(v: &Zeremu, cx: &mut RenderCx<'_, Zeremu>) -> Element<Zeremu> {
    let theme = cx.theme().clone();
    let logo = div()
        .size(22.0)
        .rounded(6.0)
        .bg(theme.primary)
        .items_center()
        .justify_center()
        .child(
            text("Z")
                .text_size(13.0)
                .font_bold()
                .text_color(theme.primary_foreground),
        );
    let pads = match v.pads.len() {
        0 => "nenhum controle".to_owned(),
        1 => "1 controle".to_owned(),
        n => format!("{n} controles"),
    };
    let status = div()
        .items_center()
        .gap(6.0)
        .text_size(12.0)
        .text_color(if v.pads.is_empty() {
            theme.muted_foreground
        } else {
            theme.foreground
        })
        .child(icon("gamepad").size(14.0))
        .child(text(pads));
    let running = v
        .session
        .as_ref()
        .map(|s| Badge::new(format!("executando {}", s.game.serial)).render(cx));
    let mut trailing = div().items_center().gap(12.0).pr(8.0);
    if let Some(r) = running {
        trailing = trailing.child(r);
    }
    trailing = trailing.child(status);
    let version = Badge::new("experimental")
        .variant(Variant::Secondary)
        .render(cx);
    TitleBar::new("zeremu")
        .leading(logo)
        .content(version)
        .trailing(trailing)
        .kit()
        .render(cx)
}

fn sidebar(v: &Zeremu, cx: &mut RenderCx<'_, Zeremu>) -> Element<Zeremu> {
    let mut group = SidebarGroup::new("PlayStation 2");
    for (page, label, ic) in Page::ALL {
        group = group.item(
            SidebarItem::new(("nav", page as usize), label)
                .icon(ic)
                .active(v.page == page)
                .on_click(move |v: &mut Zeremu, _, cx| {
                    v.page = page;
                    cx.notify();
                }),
        );
    }
    let toggle = SidebarToggle::new("nav-toggle", v.side.collapsed)
        .on_click(|v: &mut Zeremu, _, cx| {
            v.side.collapsed = !v.side.collapsed;
            cx.notify();
        })
        .render(cx);
    let hint = (!v.side.collapsed).then(|| {
        text("L1/R1 trocam de página")
            .text_size(11.0)
            .text_color(cx.theme().muted_foreground)
    });
    let mut footer = div().flex_col().gap(6.0);
    if let Some(h) = hint {
        footer = footer.child(h);
    }
    Sidebar::new("nav", &v.side, |v: &mut Zeremu| &mut v.side)
        .header(toggle)
        .group(group)
        .footer(footer)
        .render(cx)
}

fn log_page(v: &Zeremu, cx: &mut RenderCx<'_, Zeremu>) -> Element<Zeremu> {
    let clear = Button::new("log-clear", "Limpar")
        .variant(Variant::Outline)
        .on_click(|v: &mut Zeremu, _, cx| {
            v.log.clear();
            cx.notify();
        })
        .render(cx);
    let view = LogView::new("log", &v.log, |v: &mut Zeremu| &mut v.log)
        .show_level(true)
        .empty("Nada registrado ainda.")
        .render(cx);
    page_frame(
        cx,
        "Registro",
        "Eventos da biblioteca e das execuções do núcleo.",
        Some(clear),
        div().flex_1().min_h(0.0).child(view),
    )
}

/// Cabeçalho padrão das páginas.
pub fn page_frame(
    cx: &RenderCx<'_, Zeremu>,
    title: &'static str,
    subtitle: &'static str,
    action: Option<Element<Zeremu>>,
    body: Element<Zeremu>,
) -> Element<Zeremu> {
    let theme = cx.theme();
    let mut head = div()
        .items_center()
        .justify_between()
        .gap(16.0)
        .flex_shrink_0()
        .child(
            div()
                .flex_col()
                .gap(2.0)
                .child(text(title).text_size(theme.typography.xl).font_weight(600))
                .child(
                    text(subtitle)
                        .text_size(13.0)
                        .text_color(theme.muted_foreground),
                ),
        );
    if let Some(a) = action {
        head = head.child(a);
    }
    div()
        .flex_1()
        .min_h(0.0)
        .flex_col()
        .gap(16.0)
        .p(24.0)
        .child(head)
        .child(body)
}

//! What: P2Pool's screens on the ASIC server's page in the window
//! (Overview, Shares, Miners, Blocks, Peers): the rows
//! `crate::p2pool::view::Screens` draws for the terminal, in the window's
//! fonts and colors, under tabs, a miner list and Refresh for the mouse.
//! Why: the terminal opens them with `p`; the window has the same features,
//! and draws P2Pool's own views rather than a second version of them.
//! Look here if: the page differs from the terminal's, its borders do not
//! line up, or the node's API is read while the page is closed.
use crate::config::MiningNetwork;
use crate::p2pool::view::{Run, Screens, Step, TABS};
use crate::stratum_v2::view::P2poolNode;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use eframe::egui;
use ratatui::style::{Color, Modifier, Style};
use std::time::Duration;

/// The page's width in characters: P2Pool's tables need the least, and
/// lines longer than the most are hard to follow.
const MIN_COLUMNS: u16 = 80;
const MAX_COLUMNS: u16 = 140;
/// The fewest rows drawn, which the Overview fills.
const MIN_ROWS: u16 = 24;
/// How often the page is drawn again for the live feed and the ages.
const REDRAW: Duration = Duration::from_millis(500);

/// The screens of one node, open while their page shows.
pub struct Open {
    node: P2poolNode,
    screens: Result<Screens, String>,
}

/// A key the window saw, as the terminal names it.
pub fn terminal_key(key: egui::Key) -> Option<KeyCode> {
    Some(match key {
        egui::Key::ArrowLeft => KeyCode::Left,
        egui::Key::ArrowRight => KeyCode::Right,
        egui::Key::ArrowUp => KeyCode::Up,
        egui::Key::ArrowDown => KeyCode::Down,
        egui::Key::PageUp => KeyCode::PageUp,
        egui::Key::PageDown => KeyCode::PageDown,
        egui::Key::Home => KeyCode::Home,
        egui::Key::End => KeyCode::End,
        egui::Key::Enter => KeyCode::Enter,
        egui::Key::Escape => KeyCode::Esc,
        egui::Key::Tab => KeyCode::Tab,
        _ => return None,
    })
}

/// Gives the open screens `key`; true when it leaves them.
pub fn press(open: &mut Option<Open>, key: KeyCode) -> bool {
    match open.as_mut().map(|open| &mut open.screens) {
        Some(Ok(screens)) => {
            screens.handle_key(KeyEvent::new(key, KeyModifiers::NONE)) != Step::Stay
        }
        _ => matches!(key, KeyCode::Esc | KeyCode::Char('p' | 'P' | 'q' | 'Q')),
    }
}

/// Draws the screens of `node`, opening them the first time.
pub fn show(ui: &mut egui::Ui, open: &mut Option<Open>, node: &P2poolNode, network: MiningNetwork) {
    if open.as_ref().is_none_or(|open| open.node != *node) {
        *open = Some(Open {
            screens: Screens::open(&node.api, network, Some(&node.own), Some("the dashboard")),
            node: node.clone(),
        });
    }
    let screens = match open.as_mut().map(|open| &mut open.screens) {
        Some(Ok(screens)) => screens,
        Some(Err(error)) => return super::style::answer(ui, error, true),
        None => return,
    };
    ui.ctx().request_repaint_after(REDRAW);
    ui.horizontal(|ui| {
        for (tab, name) in TABS.into_iter().enumerate() {
            let shown = screens.tab() == tab;
            if ui
                .selectable_label(shown, name)
                .accessible_name(format!("P2Pool {name}"))
                .clicked()
                && !shown
            {
                screens.open_tab(tab);
            }
        }
        ui.separator();
        if ui
            .button("Refresh")
            .on_hover_text("Reads the node again now; it is read every 5 seconds")
            .clicked()
        {
            screens.refresh();
        }
        ui.weak(screens.api());
        super::style::keys(
            ui,
            "←/→  Tabs · Enter  Pick a miner · r  Refresh · Esc/p  Back to the dashboard",
        );
    });
    if screens.on_miners() {
        miner_choice(ui, screens);
    }
    ui.add_space(4.0);
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    let cell = ui.fonts_mut(|fonts| fonts.glyph_width(&font, 'M')).max(1.0);
    let scroll_bar = ui.spacing().scroll.allocated_width();
    let columns = ((ui.available_width() - scroll_bar) / cell) as u16;
    let rows = screens.rows(columns.clamp(MIN_COLUMNS, MAX_COLUMNS), MIN_ROWS);
    egui::ScrollArea::both()
        .auto_shrink([false, false])
        .id_salt(("p2pool-screen", screens.tab()))
        .show(ui, |ui| {
            // The rows' borders meet.
            ui.spacing_mut().item_spacing.y = 0.0;
            for row in &rows {
                ui.add(egui::Label::new(line(ui.visuals(), &font, row)).extend());
            }
        });
}

/// Chooses whose place in the PPLNS window shows, as Enter on a row does.
fn miner_choice(ui: &mut egui::Ui, screens: &Screens) {
    let shown = screens.shown_miner().unwrap_or_default();
    let mut chosen = shown.clone();
    egui::ComboBox::from_label("in the PPLNS window")
        .selected_text(if shown.is_empty() {
            "Pick a miner"
        } else {
            shown.as_str()
        })
        .width(420.0)
        .show_ui(ui, |ui| {
            for address in screens.miner_addresses() {
                ui.selectable_value(&mut chosen, address.clone(), address);
            }
        });
    if chosen != shown {
        screens.show_miner(&chosen);
    }
}

/// One row of the screens as text of one font, each run in its colors.
fn line(visuals: &egui::Visuals, font: &egui::FontId, row: &[Run]) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    for run in row {
        let (color, background) = colors(visuals, run.style);
        job.append(
            &run.text,
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color,
                background,
                ..Default::default()
            },
        );
    }
    job
}

/// The window's colors for a terminal style: its text and what is behind it.
fn colors(visuals: &egui::Visuals, style: Style) -> (egui::Color32, egui::Color32) {
    let background = match style.bg {
        None | Some(Color::Reset | Color::Black) => egui::Color32::TRANSPARENT,
        // P2Pool marks its highlighted row and cells with a background only.
        Some(_) => visuals.selection.bg_fill,
    };
    let color = if background != egui::Color32::TRANSPARENT {
        visuals.selection.stroke.color
    } else {
        match style.fg {
            Some(Color::Red | Color::LightRed) => visuals.error_fg_color,
            Some(Color::Yellow | Color::LightYellow) => visuals.warn_fg_color,
            Some(Color::Green | Color::LightGreen) => egui::Color32::from_rgb(64, 192, 87),
            Some(Color::Cyan | Color::LightCyan | Color::Blue | Color::LightBlue) => {
                visuals.hyperlink_color
            }
            Some(Color::DarkGray | Color::Gray) => visuals.weak_text_color(),
            _ if style.add_modifier.contains(Modifier::BOLD) => visuals.strong_text_color(),
            _ => visuals.text_color(),
        }
    };
    (color, background)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node() -> P2poolNode {
        P2poolNode {
            // Nothing listens there: port 0 cannot be connected to.
            api: "http://127.0.0.1:0".into(),
            own: "bchtest:qrpayoutexample".into(),
        }
    }

    #[test]
    fn the_terminals_keys_move_between_the_tabs_and_leave() {
        let mut open = Some(Open {
            screens: Screens::open(&node().api, MiningNetwork::Chipnet, None, None),
            node: node(),
        });
        let tab = |open: &Option<Open>| open.as_ref().unwrap().screens.as_ref().unwrap().tab();
        assert!(!press(
            &mut open,
            terminal_key(egui::Key::ArrowRight).unwrap()
        ));
        assert_eq!(tab(&open), 1);
        assert!(!press(&mut open, KeyCode::Char('5')));
        assert_eq!(tab(&open), 4);
        // There is no sixth tab.
        assert!(!press(&mut open, KeyCode::Char('6')));
        assert_eq!(tab(&open), 4);
        for back in [KeyCode::Esc, KeyCode::Char('p'), KeyCode::Char('q')] {
            assert!(press(&mut open, back), "{back:?}");
        }
        assert_eq!(terminal_key(egui::Key::A), None);
    }

    #[test]
    fn a_page_that_cannot_open_can_still_be_left() {
        let mut open = Some(Open {
            node: node(),
            screens: Err("no thread".into()),
        });
        assert!(!press(&mut open, KeyCode::Right));
        assert!(press(&mut open, KeyCode::Esc));
        assert!(press(&mut None, KeyCode::Char('p')));
    }

    #[test]
    fn errors_are_red_and_a_highlighted_row_has_the_accent_behind_it() {
        let visuals = egui::Visuals::dark();
        let plain = egui::Color32::TRANSPARENT;
        assert_eq!(
            colors(&visuals, Style::new().fg(Color::Red)),
            (visuals.error_fg_color, plain)
        );
        assert_eq!(
            colors(&visuals, Style::new()),
            (visuals.text_color(), plain)
        );
        assert_eq!(
            colors(&visuals, Style::new().bg(Color::DarkGray)),
            (visuals.selection.stroke.color, visuals.selection.bg_fill)
        );
    }
}

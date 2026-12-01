//! One file pane (local or remote): path bar, bookmarks, file table,
//! selection and drag-and-drop.

use std::collections::BTreeSet;

use egui::{Align, DragAndDrop, Layout, RichText, Sense};
use egui_extras::{Column, TableBuilder};

use crate::app::Action;
use crate::config::Bookmark;
use crate::remote::{Entry, join_remote};
use crate::util;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Side {
    Local,
    Remote,
}

impl Side {
    pub fn other(self) -> Side {
        match self {
            Side::Local => Side::Remote,
            Side::Remote => Side::Local,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Name,
    Size,
    Modified,
}

/// What is being dragged between panes.
struct DragPayload {
    from: Side,
    names: Vec<String>,
}

pub struct Pane {
    pub side: Side,
    pub path: String,
    pub path_edit: String,
    /// Everything in the directory.
    pub all: Vec<Entry>,
    /// What is shown: filtered and sorted.
    pub entries: Vec<Entry>,
    pub selected: BTreeSet<usize>,
    cursor: Option<usize>,
    sort: Sort,
    asc: bool,
    show_hidden: bool,
    pub loading: bool,
    /// Entry to select once the next listing arrives.
    pub select_after_load: Option<String>,
    scroll_to: Option<usize>,
}

/// Per-frame context a pane needs from the app.
pub struct PaneEnv {
    pub title: String,
    /// False for the remote pane while disconnected.
    pub active: bool,
    pub connected: bool,
    pub focused: bool,
    /// (index in the config list, bookmark)
    pub bookmarks: Vec<(usize, Bookmark)>,
}

impl Pane {
    pub fn new(side: Side) -> Self {
        Pane {
            side,
            path: String::new(),
            path_edit: String::new(),
            all: Vec::new(),
            entries: Vec::new(),
            selected: BTreeSet::new(),
            cursor: None,
            sort: Sort::Name,
            asc: true,
            show_hidden: false,
            loading: false,
            select_after_load: None,
            scroll_to: None,
        }
    }

    pub fn join(&self, name: &str) -> String {
        match self.side {
            Side::Local => util::local_join(&self.path, name),
            Side::Remote => join_remote(&self.path, name),
        }
    }

    pub fn selected_names(&self) -> Vec<String> {
        self.selected.iter().filter_map(|i| self.entries.get(*i)).map(|e| e.name.clone()).collect()
    }

    pub fn set_listing(&mut self, path: String, all: Vec<Entry>, show_hidden: bool, keep_selection: bool) {
        let keep: Vec<String> = match self.select_after_load.take() {
            Some(n) => vec![n],
            None if keep_selection => self.selected_names(),
            None => Vec::new(),
        };
        self.path_edit = path.clone();
        self.path = path;
        self.all = all;
        self.show_hidden = show_hidden;
        self.rebuild(keep);
        if !keep_selection {
            self.scroll_to = Some(self.cursor.unwrap_or(0));
        }
    }

    pub fn refilter(&mut self, show_hidden: bool) {
        self.show_hidden = show_hidden;
        self.rebuild(self.selected_names());
    }

    fn rebuild(&mut self, keep: Vec<String>) {
        let mut v: Vec<Entry> = self.all.iter().filter(|e| self.show_hidden || !e.name.starts_with('.')).cloned().collect();
        let (sort, asc) = (self.sort, self.asc);
        v.sort_by(|a, b| {
            // Folders always first, like every commander-style file manager.
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                let o = match sort {
                    Sort::Name => std::cmp::Ordering::Equal,
                    Sort::Size => a.size.cmp(&b.size),
                    Sort::Modified => a.mtime.cmp(&b.mtime),
                }
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.name.cmp(&b.name));
                if asc { o } else { o.reverse() }
            })
        });
        self.entries = v;
        self.selected = self.entries.iter().enumerate().filter(|(_, e)| keep.contains(&e.name)).map(|(i, _)| i).collect();
        self.cursor = self.selected.iter().next().copied();
    }

    fn set_sort(&mut self, sort: Sort) {
        if self.sort == sort {
            self.asc = !self.asc;
        } else {
            self.sort = sort;
            self.asc = true;
        }
        self.rebuild(self.selected_names());
    }

    pub fn move_cursor(&mut self, delta: i32) {
        if self.entries.is_empty() {
            return;
        }
        let max = self.entries.len() as i32 - 1;
        let next = match self.cursor {
            Some(c) => (c as i32 + delta).clamp(0, max),
            None => 0,
        } as usize;
        self.cursor = Some(next);
        self.selected = BTreeSet::from([next]);
        self.scroll_to = Some(next);
    }

    /// Home / End: put the cursor on the first or last row.
    pub fn jump(&mut self, to_end: bool) {
        if !self.entries.is_empty() {
            self.cursor = Some(if to_end { self.entries.len() - 1 } else { 0 });
            self.move_cursor(0);
        }
    }

    /// Enter key: open the folder under the cursor.
    pub fn open_cursor(&self) -> Option<Action> {
        let e = self.entries.get(self.cursor?)?;
        e.is_dir.then(|| Action::Go(self.side, self.join(&e.name)))
    }

    fn click(&mut self, i: usize, modifiers: egui::Modifiers) {
        if modifiers.shift {
            let a = self.cursor.unwrap_or(i);
            self.selected = (a.min(i)..=a.max(i)).collect();
        } else if modifiers.command {
            if !self.selected.remove(&i) {
                self.selected.insert(i);
            }
            self.cursor = Some(i);
        } else {
            self.selected = BTreeSet::from([i]);
            self.cursor = Some(i);
        }
    }
}

pub fn pane_ui(ui: &mut egui::Ui, pane: &mut Pane, env: &PaneEnv, actions: &mut Vec<Action>) {
    let side = pane.side;
    let ctx = ui.ctx().clone();
    let pane_rect = ui.max_rect();

    if ctx.input(|i| i.pointer.any_pressed())
        && ctx.pointer_interact_pos().is_some_and(|p| pane_rect.contains(p) && ctx.layer_id_at(p) == Some(ui.layer_id())) {
        actions.push(Action::Focus(side));
    }

    // Title strip.
    let title_bg = if env.focused { ui.visuals().selection.bg_fill } else { ui.visuals().faint_bg_color };
    let title_fg = if env.focused { ui.visuals().selection.stroke.color } else { ui.visuals().text_color() };
    egui::Frame::new().fill(title_bg).inner_margin(egui::Margin::symmetric(6, 3)).show(ui, |ui| {
        ui.horizontal(|ui| {
            let icon = if side == Side::Local { "💻" } else { "🖧" };
            ui.label(RichText::new(format!("{icon} {}", env.title)).strong().color(title_fg));
            if pane.loading {
                ui.spinner();
            }
            ui.take_available_width();
        });
    });

    if !env.active {
        ui.centered_and_justified(|ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() / 3.0);
                ui.label("No server connected.");
                ui.add_space(8.0);
                if ui.button("🖧 New session…").clicked() {
                    actions.push(Action::ShowLogin);
                }
            });
        });
        return;
    }

    // Navigation bar.
    ui.horizontal(|ui| {
        if ui.button("⬆").on_hover_text("Parent folder (Backspace)").clicked() {
            actions.push(Action::Up(side));
        }
        if ui.button("🏠").on_hover_text("Home folder").clicked() {
            actions.push(Action::Home(side));
        }
        if ui.button("⟲").on_hover_text("Refresh (Ctrl+R)").clicked() {
            actions.push(Action::Refresh(side));
        }
        ui.menu_button("★ Bookmarks", |ui| {
            ui.set_min_width(240.0);
            if ui.button("➕ Bookmark this folder…").clicked() {
                actions.push(Action::AddBookmark(side));
                ui.close();
            }
            if !env.bookmarks.is_empty() {
                ui.separator();
            }
            for (idx, b) in &env.bookmarks {
                ui.horizontal(|ui| {
                    if ui.small_button("✖").on_hover_text("Remove bookmark").clicked() {
                        actions.push(Action::RemoveBookmark(side, *idx));
                    }
                    if ui.button(format!("🗀 {}", b.name)).on_hover_text(&b.path).clicked() {
                        actions.push(Action::Go(side, b.path.clone()));
                        ui.close();
                    }
                });
            }
        });
        let r = ui.add(egui::TextEdit::singleline(&mut pane.path_edit).desired_width(f32::INFINITY));
        if r.lost_focus() {
            if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                actions.push(Action::Go(side, pane.path_edit.trim().to_string()));
            } else {
                pane.path_edit = pane.path.clone();
            }
        }
    });

    // Footer first so the table can take the remaining height.
    egui::Panel::bottom(egui::Id::new(("pane_footer", side))).show_separator_line(false).show(ui, |ui| {
        let sel_size: u64 = pane.selected.iter().filter_map(|i| pane.entries.get(*i)).filter(|e| !e.is_dir).map(|e| e.size).sum();
        let hidden = pane.all.len() - pane.entries.len();
        let mut text = format!("{} of {} selected", pane.selected.len(), pane.entries.len());
        if !pane.selected.is_empty() {
            text.push_str(&format!(" ({})", util::human_size(sel_size)));
        }
        if hidden > 0 {
            text.push_str(&format!(" · {hidden} hidden"));
        }
        ui.weak(text);
    });

    let payload = DragAndDrop::payload::<DragPayload>(&ctx).filter(|p| p.from != side && env.connected);
    let pointer = ctx.pointer_interact_pos();
    let modifiers = ctx.input(|i| i.modifiers);

    let mut clicked: Option<usize> = None;
    let mut context_on: Option<usize> = None;
    let mut open: Option<usize> = None;
    let mut drag_from: Option<usize> = None;
    let mut drop_dir: Option<String> = None;
    let mut sort_click: Option<Sort> = None;

    let transfer_label = if side == Side::Local { "Upload ➡" } else { "⬅ Download" };
    let menu = |ui: &mut egui::Ui, actions: &mut Vec<Action>, on_item: bool| {
        if on_item {
            if ui.add_enabled(env.connected, egui::Button::new(transfer_label)).clicked() {
                actions.push(Action::TransferSelection(side));
                ui.close();
            }
            if side == Side::Remote && ui.add_enabled(env.connected, egui::Button::new("📦 Download as zip…")).clicked() {
                actions.push(Action::DownloadZip);
                ui.close();
            }
            if ui.button("✏ Rename").clicked() {
                actions.push(Action::Rename(side));
                ui.close();
            }
            if ui.button("🗑 Delete").clicked() {
                actions.push(Action::Delete(side));
                ui.close();
            }
            ui.separator();
        }
        if ui.button("🗀 New folder").clicked() {
            actions.push(Action::Mkdir(side));
            ui.close();
        }
        if ui.button("★ Bookmark this folder").clicked() {
            actions.push(Action::AddBookmark(side));
            ui.close();
        }
        if ui.button("⟲ Refresh").clicked() {
            actions.push(Action::Refresh(side));
            ui.close();
        }
    };

    let table_rect = ui.available_rect_before_wrap();
    // Drop the less important columns as the pane narrows so the names keep
    // the room. Each layout gets its own id so column widths don't clash.
    let ncols = match table_rect.width() {
        w if w < 400.0 => 2,
        w if w < 540.0 => 3,
        _ => 4,
    };
    // Widths are recomputed every frame (rather than stored by the table) so
    // the Name column always absorbs the change when the pane is resized.
    const FIXED: [f32; 3] = [76.0, 124.0, 90.0]; // Size, Changed, Rights
    let spacing = ui.spacing().item_spacing.x;
    let fixed: f32 = FIXED[..ncols - 1].iter().map(|w| w + spacing).sum();
    let name_w = (table_rect.width() - fixed - spacing - 4.0).max(90.0);
    // Registered before the table so that the rows, added later, win clicks.
    let bg = ui.interact(table_rect, egui::Id::new(("pane_bg", side)), Sense::click());
    let (sort, asc) = (pane.sort, pane.asc);
    let mut table = TableBuilder::new(ui)
        .id_salt(("files", side, ncols))
        .striped(true)
        .sense(Sense::click_and_drag())
        .cell_layout(Layout::left_to_right(Align::Center))
        .column(Column::exact(name_w).clip(true))
        .columns(Column::exact(FIXED[0]).clip(true), 1)
        .columns(Column::exact(FIXED[1]).clip(true), (ncols >= 3) as usize)
        .columns(Column::exact(FIXED[2]).clip(true), (ncols >= 4) as usize)
        .min_scrolled_height(0.0)
        .auto_shrink([false, false]);
    if let Some(row) = pane.scroll_to.take() {
        if row < pane.entries.len() {
            table = table.scroll_to_row(row, None);
        }
    }
    table
        .header(22.0, |mut header| {
            for (label, col) in [("Name", Some(Sort::Name)), ("Size", Some(Sort::Size)), ("Changed", Some(Sort::Modified)), ("Rights", None)]
                .into_iter()
                .take(ncols)
            {
                header.col(|ui| {
                    let arrow = if col == Some(sort) { if asc { " ⏶" } else { " ⏷" } } else { "" };
                    let r = ui.add(egui::Label::new(RichText::new(format!("{label}{arrow}")).strong()).sense(Sense::click()));
                    if let (true, Some(c)) = (r.clicked(), col) {
                        sort_click = Some(c);
                    }
                });
            }
        })
        .body(|body| {
            body.rows(20.0, pane.entries.len(), |mut row| {
                let i = row.index();
                let e = &pane.entries[i];
                row.set_selected(pane.selected.contains(&i));
                row.col(|ui| {
                    let icon = if e.is_dir { "🗀" } else if e.is_link { "🔗" } else { "🗋" };
                    ui.add(egui::Label::new(format!("{icon} {}", e.name)).truncate());
                });
                row.col(|ui| {
                    if !e.is_dir {
                        ui.label(util::human_size(e.size));
                    }
                });
                if ncols >= 3 {
                    row.col(|ui| {
                        ui.label(util::format_time(e.mtime));
                    });
                }
                if ncols >= 4 {
                    row.col(|ui| {
                        ui.label(RichText::new(util::format_perms(e.perms, e.is_dir, e.is_link)).monospace());
                    });
                }
                let resp = row.response();
                if resp.double_clicked() {
                    open = Some(i);
                } else if resp.clicked() {
                    clicked = Some(i);
                }
                if resp.secondary_clicked() {
                    context_on = Some(i);
                }
                if resp.drag_started() {
                    drag_from = Some(i);
                }
                // A folder under the pointer becomes the drop target.
                if payload.is_some() && e.is_dir && pointer.is_some_and(|p| resp.rect.contains(p) && table_rect.contains(p)) {
                    drop_dir = Some(e.name.clone());
                    let stroke = egui::Stroke::new(2.0, resp.ctx.global_style().visuals.selection.bg_fill);
                    resp.ctx.layer_painter(resp.layer_id).rect_stroke(resp.rect, 2.0, stroke, egui::StrokeKind::Inside);
                }
                resp.context_menu(|ui| menu(ui, actions, true));
            });
        });

    // Right-click on the empty area below the rows.
    bg.context_menu(|ui| menu(ui, actions, false));

    if let Some(c) = sort_click {
        pane.set_sort(c);
    }
    if let Some(i) = clicked {
        pane.click(i, modifiers);
    }
    if let Some(i) = context_on {
        if !pane.selected.contains(&i) {
            pane.click(i, egui::Modifiers::NONE);
        }
    }
    if let Some(i) = open {
        pane.click(i, egui::Modifiers::NONE);
        if let Some(a) = pane.open_cursor() {
            actions.push(a);
        }
    }
    if let Some(i) = drag_from {
        // Dragging an unselected row drags just that row.
        if !pane.selected.contains(&i) {
            pane.click(i, egui::Modifiers::NONE);
        }
        DragAndDrop::set_payload(&ctx, DragPayload { from: side, names: pane.selected_names() });
    }

    // Drop from the other pane.
    if let (Some(p), Some(pos)) = (payload, pointer) {
        if pane_rect.contains(pos) {
            if drop_dir.is_none() {
                let stroke = egui::Stroke::new(2.0, ui.visuals().selection.bg_fill);
                ui.painter().rect_stroke(table_rect.shrink(1.0), 2.0, stroke, egui::StrokeKind::Inside);
            }
            if ctx.input(|i| i.pointer.any_released()) {
                actions.push(Action::Transfer { from: p.from, names: p.names.clone(), dest: drop_dir.map(|d| pane.join(&d)) });
            }
        }
    }
}

/// Floating label that follows the pointer while files are dragged.
pub fn drag_overlay(ctx: &egui::Context) {
    let Some(p) = DragAndDrop::payload::<DragPayload>(ctx) else { return };
    let Some(pos) = ctx.pointer_interact_pos() else { return };
    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
    let text = match p.names.as_slice() {
        [one] => one.clone(),
        many => format!("{} items", many.len()),
    };
    let verb = if p.from == Side::Local { "Upload" } else { "Download" };
    egui::Area::new(egui::Id::new("drag_overlay"))
        .order(egui::Order::Tooltip)
        .interactable(false)
        .fixed_pos(pos + egui::vec2(14.0, 14.0))
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.label(format!("{verb}: {text}"));
            });
        });
}

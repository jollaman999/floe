//! What the settings window shows: a row for each setting, on the tab with
//! those it belongs to.

use eframe::egui::{self, vec2};
use server::{Align, CrossingSupport};

use super::keys::{self, Listening, Slot};
use super::*;
use crate::config::CrossMode;
use crate::glass;
use proto::{Combo, Mods};

/// Room above and under a row's text and control.
const ROW_PAD: f32 = 7.0;
/// Room between a row's text and its control.
const BESIDE: f32 = 16.0;
/// The least room a row's text gets beside its control: with less, the
/// control goes under it.
const TEXT_LEAST: f32 = 190.0;
/// How high the changes of a new release are shown before they scroll.
const NOTES_HEIGHT: f32 = 170.0;
/// The Floe icon on the update tab.
const ICON: f32 = 72.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Connection,
    Screens,
    Cross,
    /// The files, and on a client its keyboard and mouse.
    Input,
    Program,
    Updates,
}

impl Tab {
    /// Those `role` has settings for.
    pub fn of(role: Role) -> &'static [Tab] {
        use Tab::*;
        match role {
            Role::Server => &[Connection, Screens, Cross, Input, Program, Updates],
            Role::Client => &[Connection, Input, Program, Updates],
        }
    }

    pub fn name(self, role: Role, lang: Lang) -> &'static str {
        match (self, role) {
            (Tab::Connection, _) => T::SectionConnection,
            (Tab::Screens, _) => T::TabScreens,
            (Tab::Cross, _) => T::TabCross,
            (Tab::Input, Role::Server) => T::TabFiles,
            (Tab::Input, Role::Client) => T::TabInput,
            (Tab::Program, _) => T::SectionProgram,
            (Tab::Updates, _) => T::TabUpdates,
        }
        .text(lang)
    }

    /// The one an error at the row of `key` ([`FormError::row`]) is on.
    pub fn of_row(key: &str) -> Option<Tab> {
        Some(match key {
            "listen" | "server" | "name" | "secret" => Tab::Connection,
            "layout" => Tab::Screens,
            "max_copy_size" => Tab::Input,
            _ => return None,
        })
    }
}

fn all_mods() -> Mods {
    Mods::CTRL
        .with(Mods::ALT)
        .with(Mods::SHIFT)
        .with(Mods::META)
}

/// Every way for the cursor to cross.
pub(super) const ALL_CROSSING: CrossingSupport = CrossingSupport {
    held: true,
    held_key: true,
    hotkey: true,
};

/// Whether the input helper needs a look, with the settings wanting it or
/// not: it is off, or not as it should be.
pub fn helper_needs_a_look(available: bool, wanted: bool, s: &crate::service::State) -> bool {
    available && (!s.on || crate::service::gap(wanted, s).is_some())
}

/// A title over a card, and the card with what `add` draws.
pub fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    let text = egui::RichText::new(title)
        .size(13.0)
        .strong()
        .color(glass::Look::of(ui).mute);
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        ui.add(egui::Label::new(text).selectable(false));
    });
    ui.add_space(2.0);
    glass::card(ui, add);
    ui.add_space(CARD_GAP);
}

/// The line between two rows of a card.
fn rule(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 0, glass::Look::of(ui).line);
}

/// A line across a card, as far from its edges as a row.
fn words(ui: &mut egui::Ui, text: &str) {
    ui.add_space(ROW_PAD);
    note(ui, text);
    ui.add_space(ROW_PAD);
}

/// The same for what is wrong.
fn wrong(ui: &mut egui::Ui, text: &str) {
    let color = ui.visuals().error_fg_color;
    let text = egui::RichText::new(text).color(color).small();
    ui.add(egui::Label::new(text).wrap());
    ui.add_space(ROW_PAD);
}

/// What a row says of its control.
#[derive(Default, Clone, Copy)]
pub struct Says<'a> {
    pub title: &'a str,
    /// Under the title, unless `error` is.
    pub note: &'a str,
    pub error: Option<&'a str>,
    /// Set for a red dot at the title.
    pub dot: bool,
}

pub fn says<'a>(title: &'a str, note: &'a str) -> Says<'a> {
    Says {
        title,
        note,
        ..Default::default()
    }
}

/// How a row was laid out the frame before.
#[derive(Clone, Copy, PartialEq)]
struct Laid {
    beside: bool,
    height: f32,
}

/// A row of a card: what it says on the left, and what `add` draws on the
/// right, the first thing rightmost; or under it, from the left, where there
/// is no room beside it. `key` tells it from the others of its card.
pub fn item<R>(
    ui: &mut egui::Ui,
    key: &str,
    says: Says<'_>,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    // Another language has other widths.
    let id = egui::Id::NULL.with(("floe-item", key, says.title));
    let line = ui.spacing().interact_size.y;
    let laid = ui.data(|d| d.get_temp::<Laid>(id));
    let was = laid.unwrap_or(Laid {
        beside: false,
        height: line,
    });
    ui.add_space(ROW_PAD);
    let all = ui.available_rect_before_wrap();
    let text =
        |ui: &mut egui::Ui, width: f32, center: Option<f32>| {
            let k = glass::Look::of(ui);
            let title = egui::WidgetText::from(egui::RichText::new(says.title).color(k.text));
            let wrap = Some(egui::TextWrapMode::Wrap);
            let title = title.into_galley(ui, wrap, width, egui::TextStyle::Body);
            let (under, color) = match says.error {
                Some(e) => (e, ui.visuals().error_fg_color),
                None => (says.note, k.dim),
            };
            let under =
                (!under.is_empty()).then(|| {
                    egui::WidgetText::from(egui::RichText::new(under).small().color(color))
                        .into_galley(ui, wrap, width, egui::TextStyle::Small)
                });
            let gap = 2.0;
            let height = title.size().y + under.as_ref().map_or(0.0, |u| gap + u.size().y);
            let top = center.map_or(all.top(), |c| (c - height / 2.0).max(all.top()));
            let mut rect = egui::Rect::from_min_size(egui::pos2(all.left(), top), title.size());
            ui.put(rect, egui::Label::new(title).selectable(false));
            if says.dot {
                glass::dot(ui, rect);
            }
            if let Some(u) = under {
                rect.set_top(rect.bottom() + gap);
                rect.set_bottom(rect.top() + u.size().y);
                rect.set_width(u.size().x);
                ui.put(rect, egui::Label::new(u));
            }
            height
        };
    let title_width = {
        let font = egui::TextStyle::Body.resolve(ui.style());
        let color = egui::Color32::PLACEHOLDER;
        let galley = ui.painter().layout_no_wrap(says.title.into(), font, color);
        galley.size().x
    };
    let bare = says.note.is_empty() && says.error.is_none();
    let least = if bare {
        title_width.min(TEXT_LEAST)
    } else {
        TEXT_LEAST
    };
    let room = all.width() - least - BESIDE;
    let (made, now);
    if was.beside {
        let place = egui::Rect::from_min_max(
            egui::pos2(all.right() - room, all.top()),
            egui::pos2(all.right(), all.top() + was.height),
        );
        let mut side = ui.new_child(
            egui::UiBuilder::new()
                // The same beside as under: what has the keyboard keeps it.
                .scope_id(id.with("control"))
                .max_rect(place)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        made = add(&mut side);
        let drawn = side.min_rect();
        let used = (all.right() - drawn.left()).max(0.0);
        let left = all.width() - used - BESIDE;
        let h = text(ui, left.max(least), Some(all.top() + was.height / 2.0));
        now = Laid {
            beside: used <= room + 0.5,
            height: h.max(drawn.height()).max(line),
        };
        let rect = egui::Rect::from_min_size(all.min, vec2(all.width(), now.height));
        ui.advance_cursor_after_rect(rect);
    } else {
        let h = text(ui, all.width(), None);
        let top = all.top() + h + 6.0;
        let place = egui::Rect::from_min_size(egui::pos2(all.left(), top), vec2(all.width(), line));
        let mut under = ui.new_child(
            egui::UiBuilder::new()
                .scope_id(id.with("control"))
                .max_rect(place)
                .layout(egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true)),
        );
        made = add(&mut under);
        let drawn = under.min_rect();
        let beside = drawn.width() <= room && drawn.height() < 2.0 * line + 20.0;
        now = Laid {
            beside,
            height: if beside {
                drawn.height().max(line)
            } else {
                h + 6.0 + drawn.height()
            },
        };
        let rect = egui::Rect::from_min_size(all.min, vec2(all.width(), h + 6.0 + drawn.height()));
        ui.advance_cursor_after_rect(rect);
    }
    ui.add_space(ROW_PAD);
    let moved = |l: Laid| l.beside != now.beside || (l.height - now.height).abs() > 0.1;
    if laid.is_none_or(moved) {
        ui.data_mut(|d| d.insert_temp(id, now));
        ui.ctx().request_discard("a row was laid out anew");
        ui.ctx().request_repaint();
    }
    made
}

/// A row with a switch.
fn switch_item(ui: &mut egui::Ui, key: &str, on: &mut bool, says: Says<'_>) -> bool {
    let top = ui.cursor().min;
    let (mut turned, control) = item(ui, key, says, |ui| {
        let r = glass::switch(ui, on, says.title);
        (r.changed(), r.rect)
    });
    // What the row says turns it over as well.
    let row = egui::Rect::from_min_max(top, egui::pos2(control.left(), ui.cursor().top()));
    let id = egui::Id::NULL.with(("floe-switch-row", key));
    if ui.interact(row, id, egui::Sense::CLICK).clicked() {
        *on = !*on;
        turned = true;
    }
    turned
}

/// A choice between a few `options`, by the name of each.
fn choice<V: Copy + PartialEq>(
    ui: &mut egui::Ui,
    key: &str,
    value: &mut V,
    options: &[(V, &str)],
) -> egui::Response {
    let names: Vec<&str> = options.iter().map(|(_, n)| *n).collect();
    let mut at = options
        .iter()
        .position(|(v, _)| v == value)
        .unwrap_or_default();
    let id = egui::Id::NULL.with(("floe-choice", key));
    let r = glass::segmented(ui, id, &names, &mut at);
    if r.changed()
        && let Some((v, _)) = options.get(at)
    {
        *value = *v;
    }
    r
}

/// A field for a line of text, the only one of its row: the same one
/// whichever way the row is laid out, so that it keeps the keyboard.
fn field(text: &mut String, width: f32) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text)
        .id_salt("field")
        .margin(egui::Margin::symmetric(12, 4))
        .min_size(vec2(0.0, glass::CONTROL_HEIGHT))
        .align(egui::Align2::LEFT_CENTER)
        .desired_width(width)
}

impl SettingsApp {
    /// The tab shown: the one chosen, or the first when the role has no
    /// such one.
    pub fn tab(&self) -> Tab {
        let all = Tab::of(self.form.role);
        *all.iter().find(|t| **t == self.tab).unwrap_or(&all[0])
    }

    /// Shows the tab with the row that `error` is about.
    pub(super) fn go_to_error(&mut self) {
        if let Some(tab) = self
            .error
            .as_ref()
            .and_then(FormError::row)
            .and_then(Tab::of_row)
        {
            self.tab = tab;
        }
    }

    /// Whether `tab` has something to look at.
    pub(super) fn needs_a_look(&self, tab: Tab) -> bool {
        match tab {
            Tab::Program => {
                helper_needs_a_look(
                    crate::service::available(),
                    self.form.secure_desktop,
                    &self.around.helper,
                ) || self.helper_left_old()
            }
            Tab::Updates => {
                self.form.update_check && matches!(self.update_state(), UpdateState::Available(_))
            }
            _ => false,
        }
    }

    pub(super) fn update_state(&self) -> UpdateState {
        self.update
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn draw_tabs(&mut self, ui: &mut egui::Ui) {
        let (role, lang) = (self.form.role, self.lang);
        let all = Tab::of(role);
        let shown = self.tab();
        let tabs: Vec<glass::Tab> = all
            .iter()
            .map(|t| glass::Tab {
                label: t.name(role, lang),
                dot: self.needs_a_look(*t).then(|| T::NeedsALook.text(lang)),
            })
            .collect();
        let mut at = all.iter().position(|t| *t == shown).unwrap_or_default();
        // Another role has other tabs: not the same drop going on.
        let id = egui::Id::NULL.with(("floe-tabs", all.len()));
        glass::tabs(ui, id, &tabs, &mut at);
        if all[at] != shown {
            self.tab = all[at];
            self.listening = None;
        }
    }

    /// What is on the tab shown.
    pub(super) fn draw_tab(&mut self, ui: &mut egui::Ui) {
        self.look_for_update(ui.ctx());
        let typing = match self.tab() {
            Tab::Connection => self.draw_connection(ui),
            Tab::Screens => self.draw_screens(ui),
            Tab::Cross => self.draw_cross(ui),
            Tab::Input => self.draw_input(ui),
            Tab::Program => self.draw_program(ui),
            Tab::Updates => self.draw_updates(ui),
        };
        self.esc_taken = typing;
    }

    fn error_of(&self, key: &str) -> Option<String> {
        self.error
            .as_ref()
            .filter(|e| e.row() == Some(key))
            .map(|e| e.text(self.lang))
    }

    fn clipboard_words(&self) -> [&'static str; 3] {
        [T::Cut, T::Copy, T::Paste].map(|k| k.text(self.lang))
    }

    fn draw_connection(&mut self, ui: &mut egui::Ui) -> bool {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let menu = self.clipboard_words();
        let mut typing = false;
        section(ui, t(T::SectionRole), |ui| {
            let role = says(key_label("role", lang), t(T::RoleSummary));
            item(ui, "role", role, |ui| {
                let names = [
                    (Role::Server, t(T::RoleServer)),
                    (Role::Client, t(T::RoleClient)),
                ];
                choice(ui, "role", &mut self.form.role, &names)
            });
            rule(ui);
            let mut line = |ui: &mut egui::Ui,
                            key: &str,
                            says: Says<'_>,
                            text: &mut String,
                            hint: String,
                            error: Option<String>| {
                let says = Says {
                    error: error.as_deref(),
                    ..says
                };
                item(ui, key, says, |ui| {
                    let edit = field(text, INPUT_WIDTH).hint_text(hint);
                    typing |= text_menu(ui, edit, false, menu).has_focus();
                });
            };
            match self.form.role {
                Role::Server => {
                    let e = self.error_of("listen");
                    let s = says(key_label("listen", lang), t(T::ListenSummary));
                    let hint = proto::DEFAULT_PORT.to_string();
                    line(ui, "listen", s, &mut self.form.port, hint, e);
                }
                Role::Client => {
                    let e = self.error_of("server");
                    let s = says(t(T::ServerAddress), t(T::ServerSummary));
                    let hint = "HOST[:PORT]".to_string();
                    line(ui, "server", s, &mut self.form.server, hint, e);
                    rule(ui);
                    let e = self.error_of("name");
                    let s = says(t(T::ClientName), t(T::ClientNameSummary));
                    line(ui, "name", s, &mut self.form.name, host_name(), e);
                }
            }
            rule(ui);
            words(ui, t(T::ConnectionNote));
        });
        section(ui, t(T::SectionPairing), |ui| {
            typing |= self.draw_secret(ui);
            if self.form.role == Role::Server {
                self.draw_known_helpers(ui);
            }
        });
        typing
    }

    /// The input helpers of Windows clients this computer's server knows
    /// (`proto::HelperPins`), each with its key and a button that forgets
    /// it: the next helper that proves itself under that name is taken then.
    /// Nothing while it knows none.
    fn draw_known_helpers(&mut self, ui: &mut egui::Ui) {
        let Some(path) = &self.path else {
            return;
        };
        let pins = proto::HelperPins(path.with_file_name(config::HELPERS_FILE));
        // Read again every other second, not with every frame.
        let id = egui::Id::unique("known input helpers");
        let now = ui.input(|i| i.time);
        let kept: Option<(f64, Vec<(String, String)>)> = ui.data(|d| d.get_temp(id));
        let known = match kept {
            Some((at, known)) if now - at < 2.0 => known,
            _ => {
                let known = pins.all().unwrap_or_default();
                let known: Vec<_> = known
                    .into_iter()
                    .map(|(name, key)| (name, key.to_string()))
                    .collect();
                ui.data_mut(|d| d.insert_temp(id, (now, known.clone())));
                known
            }
        };
        if known.is_empty() {
            return;
        }
        let lang = self.lang;
        rule(ui);
        words(ui, T::KnownHelpers.text(lang));
        let mut forget = None;
        for (name, key) in &known {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(name).strong());
                ui.label(egui::RichText::new(key).monospace());
                if glass::button(ui, T::ForgetHelper.text(lang), false).clicked() {
                    forget = Some(name.clone());
                }
            });
            ui.add_space(ROW_PAD);
        }
        if let Some(name) = forget {
            if let Err(e) = pins.forget(&name) {
                proto::logln!("cannot forget the input helper of {name:?}: {e}");
            }
            ui.data_mut(|d| d.remove::<(f64, Vec<(String, String)>)>(id));
        }
    }

    fn draw_secret(&mut self, ui: &mut egui::Ui) -> bool {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let menu = self.clipboard_words();
        let mut typing = false;
        words(ui, t(T::SecretSummary));
        let show = if self.show_secret { T::Hide } else { T::Show };
        let copied = self
            .copied_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(2));
        let copy = if copied { T::Copied } else { T::Copy };
        let [show, new, copy] = [show, T::New, copy].map(t);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label(key_label("secret", lang));
            // The field takes what the buttons after it leave of the line,
            // so that they stay beside it and end where the other rows do.
            let gap = ui.spacing().item_spacing.x;
            let buttons = measured(ui, "secret.buttons", |ui| {
                for text in [show, new, copy] {
                    glass::button(ui, text, false);
                }
            }) - 2.0 * gap;
            let width = field_beside(ui.available_size_before_wrap().x, buttons, 3, gap);
            let edit = field(&mut self.form.secret, width).font(egui::TextStyle::Monospace);
            typing = text_menu(ui, edit, !self.show_secret, menu).has_focus();
            if glass::button(ui, show, false).clicked() {
                self.show_secret = !self.show_secret;
            }
            if glass::button(ui, new, false).clicked() {
                // A server's names its key; a client's is a secret alone,
                // and the client takes the first server that holds it.
                let made = crate::new_secret()
                    .map_err(|_| FormError::NoRandom)
                    .and_then(|s| match self.form.role {
                        Role::Server => self.pairing_of_this_server(&s),
                        Role::Client => Ok(s),
                    });
                match made {
                    Ok(s) => {
                        self.form.secret = s;
                        self.show_secret = true;
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            let has = !self.form.secret.trim().is_empty();
            // The button says Copied for a moment: no text beside it to be
            // cut off at the edge of the window.
            if unless(ui, !has, |ui| glass::button(ui, copy, false).clicked()) {
                let secret = self.form.secret.trim();
                // A server gives out its key with the secret, whatever the
                // field holds: pasted on a client, it pairs it with this
                // server only.
                let text = match self.form.role {
                    Role::Server if config::check_secret(secret).is_ok() => {
                        self.pairing_of_this_server(secret)
                    }
                    _ => Ok(secret.to_string()),
                };
                match text {
                    Ok(text) => {
                        ui.ctx().copy_text(text);
                        self.copied_at = Some(Instant::now());
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            if copied {
                ui.ctx().request_repaint_after(Duration::from_millis(200));
            }
        });
        ui.add_space(ROW_PAD);
        if let Some(e) = self.error_of("secret") {
            wrong(ui, &e);
        }
        typing
    }

    /// What the large window shows: the layout box as high as the window
    /// leaves, and the field that adds a client.
    pub(super) fn draw_big(&mut self, ui: &mut egui::Ui, big: &mut Big) {
        let lang = self.lang;
        let mut typing = false;
        let card = glass::card(ui, |ui| {
            words(ui, T::LayoutHelp.text(lang));
            let height = (ui.available_height() - big.rest).max(80.0);
            self.draw_canvas(ui, height);
            if let Some(e) = self.error_of("layout") {
                wrong(ui, &e);
            }
            ui.add_space(ROW_PAD);
            self.draw_add_screen(ui, &mut typing);
        });
        let rest = card.response.rect.bottom() - self.canvas.bottom;
        if (rest - big.rest).abs() > 0.5 {
            big.rest = rest;
            ui.ctx()
                .request_discard("what is under the layout has another height");
            ui.ctx().request_repaint();
        }
        big.esc_taken = typing;
    }

    fn draw_screens(&mut self, ui: &mut egui::Ui) -> bool {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let mut typing = false;
        section(ui, t(T::Profile), |ui| self.draw_profile(ui, &mut typing));
        section(ui, t(T::SectionLayout), |ui| {
            words(ui, t(T::LayoutHelp));
            self.draw_canvas(ui, CANVAS_HEIGHT);
            let screens = &self.form.screens;
            let unknown = (0..screens.len()).any(|i| {
                layout::shape_of(screens, i, &self.client_shapes).is_none_or(|list| list.is_empty())
            });
            let mut notes = Vec::new();
            if unknown {
                notes.push(t(T::ClientSizeNote));
            }
            if self.monitors_as_one {
                notes.push(t(T::MonitorsAsOneNote));
            }
            if notes.is_empty() {
                ui.add_space(ROW_PAD);
            } else {
                words(ui, &notes.join(" "));
            }
            if let Some(e) = self.error_of("layout") {
                wrong(ui, &e);
            }
            rule(ui);
            self.draw_add_screen(ui, &mut typing);
        });
        self.selected = self.selected.min(self.form.screens.len().saturating_sub(1));
        if !self.form.screens.is_empty() {
            section(ui, t(T::SectionSelected), |ui| {
                self.draw_selected(ui, &mut typing);
            });
        }
        typing
    }

    /// The profile list with Edit name, Add and Remove, and under it the name
    /// field of a profile being added or renamed. Sets `typing` while that
    /// has the keyboard.
    fn draw_profile(&mut self, ui: &mut egui::Ui, typing: &mut bool) {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let menu = self.clipboard_words();
        let mut chosen = None;
        item(
            ui,
            "profile",
            says(t(T::Profile), t(T::ProfileHelp)),
            |ui| {
                let can_remove = !self.form.profiles.is_empty();
                let can_add = self.form.can_add_profile();
                let why = if can_add {
                    t(T::ProfileAddHelp).to_string()
                } else {
                    t(T::ProfilesFull).replace("{max}", &MAX_PROFILES.to_string())
                };
                let names = self.form.profile_names();
                let in_use = self.form.profile.clone();
                in_order(ui, |ui, i| match i {
                    0 => {
                        pick("profile")
                            .width(PROFILE_PICK_WIDTH)
                            .truncate()
                            .selected_text(profile_label(&in_use, lang))
                            .show_ui(ui, |ui| {
                                for n in &names {
                                    let label = profile_label(n, lang);
                                    if ui.selectable_label(*n == in_use, label).clicked()
                                        && *n != in_use
                                    {
                                        chosen = Some(n.clone());
                                    }
                                }
                            });
                    }
                    1 => {
                        if glass::button(ui, t(T::Rename), false).clicked() {
                            let shown = profile_label(&self.form.profile, lang);
                            self.profile_edit = Some((ProfileEdit::Rename, shown));
                            self.profile_error = None;
                            self.focus_profile_edit = true;
                        }
                    }
                    2 => {
                        let add = unless(ui, !can_add, |ui| glass::button(ui, t(T::Add), false));
                        let add = add.on_hover_text(&why).on_disabled_hover_text(&why);
                        if add.clicked() {
                            let name = self.form.new_profile_name(lang);
                            self.profile_edit = Some((ProfileEdit::Add, name));
                            self.profile_error = None;
                            self.focus_profile_edit = true;
                        }
                    }
                    _ => {
                        let remove = |ui: &mut egui::Ui| glass::button(ui, t(T::Remove), false);
                        if unless(ui, !can_remove, remove).clicked() {
                            self.profile_edit = None;
                            self.profile_error = None;
                            self.asking = Some((Ask::RemoveProfile, 0));
                        }
                    }
                });
            },
        );
        if let Some(n) = chosen {
            self.form.use_profile(&n);
            self.left_profile();
        }
        let Some((kind, mut text)) = self.profile_edit.take() else {
            return;
        };
        rule(ui);
        let (mut done, mut cancel) = (false, false);
        let error = self.profile_error.as_ref().map(|e| e.text(lang));
        let says = Says {
            title: t(T::ProfileName),
            error: error.as_deref(),
            ..Default::default()
        };
        item(ui, "profile name", says, |ui| {
            in_order(ui, |ui, i| match i {
                0 => {
                    let edit = field(&mut text, INPUT_WIDTH);
                    let r = text_menu(ui, edit, false, menu);
                    if std::mem::take(&mut self.focus_profile_edit) {
                        r.request_focus();
                    }
                    *typing |= r.has_focus();
                    done |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                }
                1 => {
                    let ok = match kind {
                        ProfileEdit::Add => T::Add,
                        ProfileEdit::Rename => T::RenameDone,
                    };
                    done |= glass::button(ui, t(ok), false).clicked();
                }
                2 => cancel = glass::button(ui, t(T::Cancel), false).clicked(),
                _ => {}
            });
        });
        let unchanged =
            kind == ProfileEdit::Rename && text.trim() == profile_label(&self.form.profile, lang);
        if cancel || (done && unchanged) {
            self.profile_error = None;
        } else if done {
            let renaming = kind == ProfileEdit::Rename;
            match self.form.check_profile_name(&text, lang, renaming) {
                Ok(name) => {
                    match kind {
                        ProfileEdit::Add => self.form.add_profile(name),
                        ProfileEdit::Rename => self.form.rename_profile(name),
                    }
                    self.profile_error = None;
                }
                Err(e) => {
                    self.profile_error = Some(e);
                    self.profile_edit = Some((kind, text));
                }
            }
        } else {
            self.profile_edit = Some((kind, text));
        }
    }

    fn draw_add_screen(&mut self, ui: &mut egui::Ui, typing: &mut bool) {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let menu = self.clipboard_words();
        let error = self.name_error.as_ref().map(|e| name_error_text(e, lang));
        let says = Says {
            error: error.as_deref(),
            ..says(t(T::AddClient), t(T::ScreensSummary))
        };
        let mut add = false;
        // Each window has its own width, and so its own row.
        let key = if self.canvas.big { "add large" } else { "add" };
        item(ui, key, says, |ui| {
            in_order(ui, |ui, i| match i {
                0 => {
                    let edit = field(&mut self.new_name, NAME_WIDTH).hint_text(t(T::NewName));
                    let r = text_menu(ui, edit, false, menu);
                    *typing |= r.has_focus();
                    add |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                }
                1 => add |= glass::button(ui, t(T::Add), false).clicked(),
                _ => {}
            });
        });
        if add {
            match layout::check_name(&self.form.screens, &self.new_name) {
                Ok(name) => {
                    let mons = self.rects();
                    layout::add(&mons, &mut self.form.screens, name);
                    self.selected = self.form.screens.len() - 1;
                    self.new_name.clear();
                    self.name_error = None;
                }
                Err(e) => self.name_error = Some(e),
            }
        }
    }

    /// The name of the selected screen, or the field that edits it.
    fn draw_name(&mut self, ui: &mut egui::Ui, typing: &mut bool) {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let menu = self.clipboard_words();
        // Another screen chosen: its name is not the one typed.
        if (self.renaming.as_ref()).is_some_and(|(i, _)| *i != self.selected) {
            self.renaming = None;
            self.rename_error = None;
        }
        let error = self.rename_error.as_ref().map(|e| name_error_text(e, lang));
        let of = match self.form.screens.get(self.selected).map(|s| &s.of) {
            Some(Of::Client(n)) => n.as_str(),
            _ => t(T::ThisComputer),
        };
        let about = format!("{}\n{}: {of}", t(T::SelectedSummary), t(T::OfSummary));
        let says = Says {
            error: error.as_deref(),
            ..says(key_label("name", lang), &about)
        };
        if let Some((_, text)) = self.renaming.as_mut() {
            let (mut done, mut cancel) = (false, false);
            item(ui, "renaming", says, |ui| {
                in_order(ui, |ui, i| match i {
                    0 => {
                        let r = text_menu(ui, field(text, NAME_WIDTH), false, menu);
                        *typing |= r.has_focus();
                        done |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    }
                    1 => done |= glass::button(ui, t(T::RenameDone), false).clicked(),
                    2 => cancel = glass::button(ui, t(T::Cancel), false).clicked(),
                    _ => {}
                });
            });
            if done {
                let typed = text.clone();
                match layout::rename(&mut self.form.screens, self.selected, &typed) {
                    Ok(()) => {
                        self.renaming = None;
                        self.rename_error = None;
                    }
                    Err(e) => self.rename_error = Some(e),
                }
            } else if cancel {
                self.renaming = None;
                self.rename_error = None;
            }
            return;
        }
        let names: Vec<String> = self.form.screens.iter().map(|s| s.name.clone()).collect();
        let mut remove = false;
        item(ui, "name", says, |ui| {
            in_order(ui, |ui, i| match i {
                0 => {
                    pick("selected")
                        .width(NAME_WIDTH)
                        .truncate()
                        .selected_text(names[self.selected].as_str())
                        .show_ui(ui, |ui| {
                            for (i, n) in names.iter().enumerate() {
                                ui.selectable_value(&mut self.selected, i, n.as_str());
                            }
                        });
                }
                1 => {
                    if glass::button(ui, t(T::Rename), false).clicked() {
                        self.renaming = Some((self.selected, names[self.selected].clone()));
                    }
                }
                2 => remove = glass::button(ui, t(T::Remove), false).clicked(),
                _ => {}
            });
        });
        if remove {
            layout::remove(&mut self.form.screens, self.selected);
            self.selected = self.selected.min(self.form.screens.len().saturating_sub(1));
        }
    }

    fn draw_selected(&mut self, ui: &mut egui::Ui, typing: &mut bool) {
        self.draw_name(ui, typing);
        if self.form.screens.is_empty() {
            return;
        }
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let label = |k: &'static str| key_label(k, lang);
        let i = self.selected;
        let mons = self.rects();
        let monitors = &self.monitors;
        let as_one = self.monitors_as_one;
        let screens_now = self.form.screens.clone();
        let shapes = &self.client_shapes;
        let to_server = screens_now[i].of == Of::Server;
        let p = &mut self.form.screens[i].placement;
        rule(ui);
        item(ui, "side", says(label("side"), t(T::SideSummary)), |ui| {
            // Only where the client has room beside that monitor; the side
            // it is on in any case.
            let open: Vec<_> = layout::SIDES
                .into_iter()
                .filter(|s| {
                    *s == p.side
                        || match p.server_monitor {
                            Some(n) if to_server && n < mons.len() => {
                                layout::open_side(&mons, n, *s)
                            }
                            _ => true,
                        }
                })
                .map(|s| (s, side_label(s, lang)))
                .collect();
            choice(ui, "side", &mut p.side, &open);
        });
        let (mut align, side) = (p.align, p.side);
        rule(ui);
        item(
            ui,
            "align",
            says(label("align"), t(T::AlignSummary)),
            |ui| {
                let all = [
                    Align::Proportional,
                    Align::Top,
                    Align::Center,
                    Align::Bottom,
                ]
                .map(|a| (a, align_label(a, side, lang)));
                choice(ui, "align", &mut align, &all);
            },
        );
        if align != p.align {
            *p = layout::with_align(&mons, &screens_now, i, align, shapes);
        }
        let proportional = p.align == Align::Proportional;
        let summary = if proportional {
            t(T::OffsetUnused)
        } else {
            t(T::OffsetSummary)
        };
        rule(ui);
        item(ui, "offset", says(label("offset"), summary), |ui| {
            let mut v = if proportional { 0 } else { p.offset };
            let drag = egui::DragValue::new(&mut v).speed(1.0).suffix(" px");
            if ui.add_enabled(!proportional, drag).changed() {
                p.offset = v;
            }
        });
        if to_server && (monitors.len() > 1 || p.server_monitor.is_some()) {
            let name = |n: Option<usize>| match n {
                None => t(T::WholeDesktop).to_string(),
                Some(i) => {
                    let s = T::Monitor.text(lang).replace("{n}", &(i + 1).to_string());
                    match monitors.get(i) {
                        Some(m) if m.primary => format!("{s} ({})", t(T::Primary)),
                        None if !as_one => format!("{s} ({})", t(T::NotHere)),
                        _ => s,
                    }
                }
            };
            rule(ui);
            let about = says(label("server_monitor"), t(T::MonitorSummary));
            item(ui, "server_monitor", about, |ui| {
                let mut sel = p.server_monitor;
                pick("server_monitor")
                    .width(INPUT_WIDTH)
                    .truncate()
                    .selected_text(name(sel))
                    .show_ui(ui, |ui| {
                        let mut items: Vec<Option<usize>> = vec![None];
                        items.extend((0..monitors.len()).map(Some));
                        if let Some(n) = p.server_monitor
                            && n >= monitors.len()
                        {
                            items.push(Some(n));
                        }
                        for n in items {
                            ui.selectable_value(&mut sel, n, name(n));
                        }
                    });
                if sel != p.server_monitor {
                    *p = layout::on_monitor(&mons, *p, sel);
                }
            });
        }
        if to_server {
            let (choices, why) = split_choices(&mons, &screens_now, i, shapes, lang);
            rule(ui);
            item(
                ui,
                "split",
                says(label("split"), t(T::SplitSummary)),
                |ui| {
                    let mut now = split_now(p);
                    let shown = choices
                        .iter()
                        .find(|c| c.to == now)
                        .map_or("", |c| c.label.as_str());
                    pick("split")
                        .width(INPUT_WIDTH)
                        .truncate()
                        .selected_text(shown)
                        .show_ui(ui, |ui| {
                            // As wide as the longest, but within the window:
                            // those that are longer go on more lines.
                            let font = egui::TextStyle::Button.resolve(ui.style());
                            let pad = ui.spacing().button_padding.x * 2.0 + 2.0;
                            let longest = choices
                                .iter()
                                .map(|c| &c.label)
                                .chain(&why)
                                .map(|l| {
                                    let color = egui::Color32::WHITE;
                                    let line =
                                        ui.painter().layout_no_wrap(l.clone(), font.clone(), color);
                                    line.size().x + pad
                                })
                                .fold(ui.min_size().x, f32::max);
                            let room = ui.ctx().content_rect().width() - 40.0;
                            ui.set_max_width(longest.min(room));
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                            for c in &choices {
                                let line = egui::Button::selectable(now == c.to, c.label.as_str());
                                if ui.add_enabled(!c.blocked, line).clicked() {
                                    now = c.to;
                                }
                            }
                            if let Some(why) = &why {
                                let why = egui::Button::selectable(false, why.as_str());
                                ui.add_enabled(false, why);
                            }
                        });
                    if now != split_now(p) {
                        *p = split_to(*p, now);
                    }
                },
            );
        }
    }

    /// Asks once what of crossing the desktop allows, away from the window as
    /// it may take seconds, and takes the answer once it is there.
    pub(super) fn ask_crossing(&mut self, ctx: &egui::Context) {
        let said = self.crossing_said.get_or_insert_with(|| {
            let (tell, said) = std::sync::mpsc::channel();
            let ctx = ctx.clone();
            let ask = move || {
                if tell.send(server::crossing_support()).is_ok() {
                    ctx.request_repaint();
                }
            };
            let started = std::thread::Builder::new().name("crossing".into());
            if let Err(e) = started.spawn(ask) {
                eprintln!("floe: cannot ask how the cursor can cross: {e}");
            }
            said
        });
        if let Ok(can) = said.try_recv() {
            self.crossing = can;
        }
    }

    fn draw_cross(&mut self, ui: &mut egui::Ui) -> bool {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let can = self.crossing;
        section(ui, t(T::AtTheEdge), |ui| {
            item(ui, "cross", says(t(T::CrossHow), ""), |ui| {
                let mut all = vec![
                    (CrossMode::Free, t(T::CrossFree)),
                    (CrossMode::Held, t(T::CrossHeld)),
                    (CrossMode::Hotkey, t(T::CrossHotkey)),
                ];
                // Still there while the file has it, to be changed from.
                all.retain(|(m, _)| {
                    *m != CrossMode::Held || can.held || self.form.cross == CrossMode::Held
                });
                if choice(ui, "cross", &mut self.form.cross, &all).changed() {
                    self.listening = None;
                }
            });
            match (can.held, self.form.cross) {
                (false, CrossMode::Held) => warn(ui, t(T::HeldUnknown)),
                (false, _) => words(ui, t(T::HeldUnknown)),
                (true, CrossMode::Held) => self.draw_held_keys(ui),
                (true, _) => {}
            }
        });
        section(ui, t(T::SectionHotkey), |ui| {
            let about = says(t(T::NextScreen), t(T::NextScreenNote));
            item(ui, "next", about, |ui| {
                in_order(ui, |ui, i| match i {
                    0 => self.draw_combo(ui, Slot::Next, self.form.next_screen),
                    1 if self.form.next_screen.is_some()
                        && self.listening.is_none()
                        && glass::button(ui, t(T::Clear), false).clicked() =>
                    {
                        self.form.next_screen = None;
                    }
                    _ => {}
                });
            });
            self.draw_refused(ui, Slot::Next);
            let only = self.form.cross == CrossMode::Hotkey;
            if only && self.form.next_screen.is_none() {
                warn(ui, t(T::HotkeyMissing));
            }
            if !can.hotkey {
                // The cursor then never leaves this computer.
                match only {
                    true => warn(ui, t(T::HotkeyOnClientOnly)),
                    false => words(ui, t(T::HotkeyOnClientOnly)),
                }
            } else if !can.held_key {
                // Through the desktop portal, which has the user allow it.
                words(ui, t(T::HotkeyAsks));
            }
        });
        false
    }

    fn draw_held_keys(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let one = |mods| Combo { mods, key: None };
        let presets = [Mods::CTRL, Mods::ALT, Mods::SHIFT].map(one);
        rule(ui);
        item(ui, "held", says(t(T::HeldKey), t(T::HeldNote)), |ui| {
            let names = presets.map(|c| keys::combo_text(c, lang, true));
            let mut all: Vec<(Option<Combo>, &str)> = presets
                .iter()
                .zip(&names)
                .map(|(c, n)| (Some(*c), n.as_str()))
                .collect();
            all.push((None, t(T::OwnKeys)));
            let now = self.form.cross_keys;
            let mut chosen = presets.contains(&now).then_some(now);
            if choice(ui, "held", &mut chosen, &all).changed() {
                self.listening = None;
                // One of its own to start from, not the preset left.
                self.form.cross_keys = chosen.unwrap_or(one(Mods::CTRL.with(Mods::SHIFT)));
            }
        });
        if !presets.contains(&self.form.cross_keys) {
            rule(ui);
            item(ui, "own", says(t(T::OwnCombo), ""), |ui| {
                self.draw_combo(ui, Slot::Held, Some(self.form.cross_keys));
            });
            let refused = self.listening.as_ref().is_some_and(|l| l.refused);
            if !self.crossing.held_key && (refused || self.form.cross_keys.key.is_some()) {
                let names = keys::mods_text(all_mods(), ", ");
                warn(ui, &t(T::HeldModifiersOnly).replace("{keys}", &names));
            } else {
                self.draw_refused(ui, Slot::Held);
            }
        }
    }

    /// The button that says the combination `now` of `slot`, and takes
    /// another once pressed.
    fn draw_combo(&mut self, ui: &mut egui::Ui, slot: Slot, now: Option<Combo>) {
        let lang = self.lang;
        let font = egui::TextStyle::Button.resolve(ui.style());
        let arrows = "\u{2190}\u{2191}\u{2192}\u{2193}";
        let arrows = ui.ctx().fonts_mut(|f| f.has_glyphs(&font, arrows));
        let waiting = self.listening.as_ref().filter(|l| l.slot == slot);
        let text = match (waiting, now) {
            (Some(l), _) if !l.held.is_empty() => {
                format!("{} + \u{2026}", keys::mods_text(l.held, " + "))
            }
            (Some(_), _) => T::PressKeys.text(lang).to_string(),
            (None, Some(c)) => keys::combo_text(c, lang, arrows),
            (None, None) => T::NoHotkey.text(lang).to_string(),
        };
        let waits = waiting.is_some();
        let r = glass::button(ui, &text, waits);
        if r.clicked() {
            self.listening = (!waits).then(|| Listening {
                modifiers_only: slot == Slot::Held && !self.crossing.held_key,
                ..Listening::new(slot)
            });
            // Else the keys to take would press it, or go to another one.
            r.surrender_focus();
        }
    }

    /// Why the key just pressed for `slot` was not taken.
    fn draw_refused(&self, ui: &mut egui::Ui, slot: Slot) {
        if self
            .listening
            .as_ref()
            .is_some_and(|l| l.slot == slot && l.refused)
        {
            let mods = match slot {
                Slot::Held => Mods::CTRL.with(Mods::ALT).with(Mods::SHIFT),
                Slot::Next => Mods::CTRL.with(Mods::ALT),
            };
            let names = keys::mods_text(mods.with(Mods::META), ", ");
            let why = T::HoldAModifier.text(self.lang).replace("{keys}", &names);
            warn(ui, &why);
        }
    }

    fn draw_input(&mut self, ui: &mut egui::Ui) -> bool {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let menu = self.clipboard_words();
        let mut typing = false;
        if self.form.role == Role::Client {
            section(ui, t(T::SectionInput), |ui| {
                let form = &mut self.form;
                let about = says(t(T::ReverseWheel), t(T::ReverseWheelSummary));
                switch_item(ui, "wheel", &mut form.reverse_wheel, about);
                if form_shows_swap_control_command(form.role) {
                    rule(ui);
                    let about = says(t(T::SwapControlCommand), t(T::SwapControlCommandSummary));
                    switch_item(ui, "swap", &mut form.swap_control_command, about);
                }
            });
        }
        section(ui, t(T::SectionFiles), |ui| {
            let e = self.error_of("max_copy_size");
            let form = &mut self.form;
            let about = says(t(T::NotifyOn), t(T::NotifySummary));
            switch_item(ui, "notify", &mut form.notify, about);
            rule(ui);
            let about = Says {
                error: e.as_deref(),
                ..says(t(T::MaxCopy), t(T::MaxCopySummary))
            };
            item(ui, "max_copy_size", about, |ui| {
                let edit = field(&mut form.max_copy, NAME_WIDTH).hint_text("64G");
                typing = text_menu(ui, edit, false, menu).has_focus();
            });
        });
        typing
    }

    fn draw_program(&mut self, ui: &mut egui::Ui) -> bool {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        section(ui, t(T::SectionWindow), |ui| {
            let form = &mut self.form;
            item(
                ui,
                "language",
                says(key_label("language", lang), t(T::LanguageSummary)),
                |ui| {
                    let system = t(T::SystemLanguage);
                    let name = |l: Option<Lang>| l.map_or(system, Lang::native_name);
                    pick("language")
                        .width(INPUT_WIDTH)
                        .selected_text(name(form.language))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut form.language, None, system);
                            for l in Lang::ALL {
                                ui.selectable_value(&mut form.language, Some(l), l.native_name());
                            }
                        });
                },
            );
            rule(ui);
            let about = says(key_label("theme", lang), t(T::ThemeSummary));
            item(ui, "theme", about, |ui| {
                let all = Theme::ALL.map(|v| (v, v.name(lang)));
                choice(ui, "theme", &mut form.theme, &all);
            });
        });
        self.draw_install(ui);
        if crate::service::available() {
            // Floe's update puts the helper in place too: the one of the
            // installed copy, or of a newer release.
            let floe = self.install_status().button == Some(T::Update)
                || matches!(self.update_state(), UpdateState::Available(_));
            section(ui, t(T::Helper), |ui| {
                self.draw_helper(ui, floe);
                if let Some(n) = &self.install_note {
                    words(ui, n);
                }
            });
        }
        false
    }

    /// What the install card shows of the Floe installed here.
    fn install_status(&self) -> InstallStatus {
        let (seen, lang, role) = (&self.around, self.lang, self.form.role);
        let running = seen.running.as_ref().map(|(r, _)| r.as_str());
        let own = crate::install::OWN_VERSION;
        // A Floe a package manager put in place is installed whether or not
        // it starts at login: its switch does that.
        match kept_by() {
            Some(k) => kept_status(k, own, running, role, lang),
            None => {
                let version = seen.version.as_deref();
                install_status(seen.installed, version, own, running, role, lang)
            }
        }
    }

    fn draw_install(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let status = self.install_status();
        let installed = self.around.installed;
        let busy = self.job.is_some();
        let (mut install, mut uninstall) = (false, false);
        section(ui, t(T::SectionInstall), |ui| {
            let about = says(&status.installed.0, status.hint.as_deref().unwrap_or(""));
            item(ui, "installed", about, |ui| {
                in_order(ui, |ui, i| match i {
                    0 => badge(ui, status.running.0, status.running.1),
                    // The main one, or installing this version again and
                    // uninstalling, only once it is installed.
                    1 => match status.button {
                        Some(b) => {
                            install |=
                                unless(ui, busy, |ui| glass::button(ui, t(b), true).clicked());
                        }
                        None if status.again => {
                            let again = t(T::InstallAgain);
                            install |=
                                unless(ui, busy, |ui| glass::button(ui, again, false).clicked());
                        }
                        None => {}
                    },
                    2 if installed => {
                        let text = t(T::Uninstall);
                        uninstall |=
                            unless(ui, busy, |ui| glass::button(ui, text, false).clicked());
                    }
                    _ => {}
                });
            });
            rule(ui);
            let turned = unless(ui, busy, |ui| {
                let about = says(t(T::StartAtLogin), "");
                switch_item(ui, "login", &mut self.autostart, about)
            });
            if turned && let Err(e) = crate::install::set_autostart(self.autostart) {
                self.autostart = !self.autostart;
                let e = crate::error_text::install(&e, lang);
                self.report(E::AutostartFailed.fill(lang, &e, ""), true);
            }
            if self.around.walled {
                warn(ui, E::MacFirewallBlocksAll.text(lang));
            }
            if !crate::service::available()
                && let Some(n) = &self.install_note
            {
                words(ui, n);
            }
        });
        // Installed already, the running one quits for the program put in
        // place, and so it does to uninstall: asked first while it has
        // copies going.
        if install {
            match crate::live::copies_going() {
                n if installed && n > 0 => self.asking = Some((Ask::InstallAgain, n)),
                _ => self.install_now(ui.ctx()),
            }
        }
        if uninstall {
            match crate::live::copies_going() {
                0 => self.uninstall_now(ui.ctx()),
                n => self.asking = Some((Ask::Uninstall, n)),
            }
        }
    }

    /// The input helper's switch (service.rs), as the settings want it;
    /// under it why the helper is not so, or that it has the settings from
    /// before a change, with a button that mends it. While the
    /// window offers to update Floe (`floe_update`), a helper on another
    /// version has no Update of its own: Floe's puts it in place too.
    pub(super) fn draw_helper(&mut self, ui: &mut egui::Ui, floe_update: bool) {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let state = self.around.helper.clone();
        let wanted = self.form.secure_desktop;
        let mut on = wanted;
        let (label, about) = match self.form.role {
            Role::Client => (T::SecureDesktop, T::SecureDesktopNote),
            Role::Server => (T::ServerHelper, T::ServerHelperNote),
        };
        // Not turned on by itself, a file without the key included: the
        // user presses the button, which asks for administrator approval.
        let gap = crate::service::gap(wanted, &state);
        let with_floe = gap == Some(crate::service::Gap::OtherVersion)
            && !updates_shown(floe_update.then_some(T::Update), gap).1;
        let (status, tone, action) = match gap {
            Some(g) => {
                let (why, button) = gap_text(g, state.version.as_deref(), lang);
                let mends = !with_floe && mended_here(g);
                (Some(why), Tone::Warn, mends.then_some(button))
            }
            None if self.helper_left_old() => (
                Some(t(T::HelperOldSettings).to_string()),
                Tone::Warn,
                Some(t(T::TryAgain)),
            ),
            None if wanted && state.on => (Some(t(T::HelperOn).to_string()), Tone::Ok, None),
            None => (None, Tone::Off, None),
        };
        let busy = self.job.is_some();
        let says = Says {
            title: t(label),
            dot: helper_needs_a_look(true, wanted, &state) || self.helper_left_old(),
            ..Default::default()
        };
        let turned = unless(ui, busy, |ui| switch_item(ui, "helper", &mut on, says));
        let mut pressed = false;
        if status.is_some() || action.is_some() {
            chip_row(ui, |ui| {
                if let Some(status) = &status {
                    badge(ui, status, tone);
                }
                if let Some(b) = action {
                    let main = gap != Some(crate::service::Gap::StillOn);
                    pressed = unless(ui, busy, |ui| glass::button(ui, b, main).clicked());
                }
            });
            ui.add_space(ROW_PAD - 2.0);
        }
        if with_floe {
            words(ui, t(T::HelperWithFloe));
        }
        rule(ui);
        words(ui, t(about));
        if turned {
            if on {
                self.helper_on(ui.ctx(), state.on);
            } else {
                self.helper_off(ui.ctx(), state.on);
            }
        }
        if pressed {
            match gap {
                Some(crate::service::Gap::StillOn) => self.helper_off(ui.ctx(), true),
                Some(_) => self.helper_on(ui.ctx(), state.on),
                None => self.start_job(ui.ctx(), || {
                    Did::HelperGiven(Some(crate::service::give_settings()))
                }),
            }
        }
    }

    /// Looks for a newer release once the window opens.
    fn look_for_update(&mut self, ctx: &egui::Context) {
        if !self.update_checked {
            self.update_checked = true;
            check_update(&self.update, ctx);
        }
    }

    /// This Floe's version, what the update check found and one button for
    /// what can be done now; under it how often is looked.
    fn draw_updates(&mut self, ui: &mut egui::Ui) -> bool {
        let lang = self.lang;
        let t = |k: T| k.text(lang);
        let state = self.update_state();
        let helper = self
            .update_helper_note
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let busy = self.job.is_some();
        let mut pressed = false;
        glass::card(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.add_space(16.0);
                floe_icon(ui, ICON);
                ui.label(egui::RichText::new("Floe").size(20.0).strong());
                let version = format!("{} {}", t(T::Version), env!("CARGO_PKG_VERSION"));
                ui.label(egui::RichText::new(version).weak());
                let got = match state {
                    UpdateState::Installing => crate::update::downloaded(),
                    _ => None,
                };
                let (text, failed) = update_text(&state, got, lang);
                let color = if failed {
                    ui.visuals().warn_fg_color
                } else {
                    glass::Look::of(ui).text
                };
                ui.add(egui::Label::new(egui::RichText::new(text).color(color)).wrap());
                if let UpdateState::Available(r) = &state
                    && !r.notes.is_empty()
                {
                    release_notes(ui, &r.notes);
                }
                if let Some((done, all)) = got {
                    progress(ui, done as f32 / all.max(1) as f32);
                }
                if matches!(state, UpdateState::Installing) {
                    // How far it is changes as long as it goes on.
                    ui.ctx().request_repaint_after(Duration::from_millis(100));
                }
                if let Some(n) = &helper {
                    note(ui, n);
                }
                let waits = matches!(state, UpdateState::Checking | UpdateState::Installing);
                let (label, main) = match &state {
                    _ if waits => (t(T::PleaseWait).to_string(), false),
                    UpdateState::Available(r) => {
                        (t(T::InstallNew).replace("{version}", &r.version), true)
                    }
                    _ => (t(T::CheckNow).to_string(), false),
                };
                pressed = unless(ui, busy || waits, |ui| {
                    ui.vertical_centered(|ui| glass::button(ui, &label, main).clicked())
                        .inner
                });
                ui.add_space(4.0);
            });
        });
        ui.add_space(CARD_GAP);
        if pressed {
            match state {
                UpdateState::Available(r) => {
                    self.choose_update(r, crate::live::copies_going(), ui.ctx());
                }
                _ => {
                    *self.update.lock().unwrap_or_else(|e| e.into_inner()) = UpdateState::Checking;
                    check_update(&self.update, ui.ctx());
                }
            }
        }
        glass::card(ui, |ui| {
            let form = &mut self.form;
            let about = says(t(T::UpdateCheck), "");
            switch_item(ui, "check", &mut form.update_check, about);
            rule(ui);
            ui.add_enabled_ui(form.update_check, |ui| {
                item(ui, "every", says(t(T::CheckEvery), ""), |ui| {
                    let shown = UPDATE_EVERY
                        .iter()
                        .find(|(h, _)| *h == form.update_every)
                        .map_or_else(
                            || config::every_value(form.update_every),
                            |(_, k)| t(*k).to_string(),
                        );
                    pick("update_every")
                        .width(NAME_WIDTH)
                        .selected_text(shown)
                        .show_ui(ui, |ui| {
                            for (h, k) in UPDATE_EVERY {
                                ui.selectable_value(&mut form.update_every, h, t(k));
                            }
                        });
                });
            });
        });
        ui.add_space(CARD_GAP);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
            if ui.link(t(T::InfoTitle)).clicked() {
                tray::open_info();
            }
        });
        false
    }

    /// Under every tab: an error that has no row of its own, and Close.
    pub(super) fn draw_foot(&mut self, ui: &mut egui::Ui) {
        if let Some(e) = self.error.as_ref().filter(|e| e.row().is_none())
            && self.failed.is_none()
        {
            let e = e.text(self.lang);
            ui.colored_label(ui.visuals().error_fg_color, e);
            ui.add_space(4.0);
        }
        button_row(ui, |ui| {
            let close = glass::button(ui, T::Close.text(self.lang), false);
            if close.on_hover_text("Esc").clicked() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
    }

    /// Over every tab: that the other side's Floe is another version, which
    /// may keep them from connecting.
    pub(super) fn draw_mismatch(&mut self, ui: &mut egui::Ui) {
        let Some(m) = &self.around.versions.mismatch else {
            return;
        };
        let text = crate::peer_version::mismatch_text(m, self.lang);
        // This one is behind: its update is on a tab.
        let newer = m.newer() && self.tab() != Tab::Updates;
        glass::card(ui, |ui| {
            let about = Says {
                title: &text,
                ..Default::default()
            };
            item(ui, "mismatch", about, |ui| {
                if newer && glass::button(ui, T::TabUpdates.text(self.lang), true).clicked() {
                    self.tab = Tab::Updates;
                }
            });
        });
        ui.add_space(CARD_GAP);
    }
}

/// Draws the four things (at most) `draw` has by number, the first one
/// leftmost whichever way `ui` goes: beside a row's text it goes from the
/// right, under it from the left.
fn in_order(ui: &mut egui::Ui, mut draw: impl FnMut(&mut egui::Ui, usize)) {
    if ui.layout().prefer_right_to_left() {
        (0..4).rev().for_each(|i| draw(ui, i));
    } else {
        (0..4).for_each(|i| draw(ui, i));
    }
}

/// Something to put right, across a card.
fn warn(ui: &mut egui::Ui, text: &str) {
    let color = ui.visuals().warn_fg_color;
    let text = egui::RichText::new(text).color(color).small();
    ui.add(egui::Label::new(text).wrap());
    ui.add_space(ROW_PAD);
}

/// What `state` says, with `got` of the download, and whether something
/// failed.
fn update_text(state: &UpdateState, got: Option<(u64, u64)>, lang: Lang) -> (String, bool) {
    let t = |k: T| k.text(lang).to_string();
    match state {
        UpdateState::Checking => (t(T::Checking), false),
        UpdateState::UpToDate => (t(T::UpToDate), false),
        UpdateState::Available(r) => (
            t(T::UpdateAvailable).replace("{version}", &r.version),
            false,
        ),
        UpdateState::Installing => match got {
            Some((done, all)) if done < all => {
                let mb = |n: u64| format!("{:.1}", n as f64 / 1e6);
                let text = t(T::Downloading).replace("{done}", &mb(done));
                (text.replace("{all}", &mb(all)), false)
            }
            _ => (t(T::Installing), false),
        },
        // macOS asks again for the permissions of a program it does not know
        // as the one before.
        UpdateState::Done if cfg!(target_os = "macos") => (t(T::UpdatedMac), false),
        UpdateState::Done => (t(T::Updated), false),
        UpdateState::CheckFailed(e) => {
            let e = crate::error_text::update(e, lang);
            (E::CheckFailed.fill(lang, &e, ""), true)
        }
        UpdateState::Failed(e) => {
            let e = crate::error_text::update(e, lang);
            (E::UpdateFailed.fill(lang, &e, ""), true)
        }
    }
}

/// The changes of a new release, which scroll where they are many.
fn release_notes(ui: &mut egui::Ui, notes: &[String]) {
    let k = glass::Look::of(ui);
    egui::Frame::new()
        .fill(k.sunken)
        .corner_radius(CONTROL_ROUNDING)
        .inner_margin(egui::Margin::symmetric(14, 10))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .max_height(NOTES_HEIGHT)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        for n in notes {
                            ui.horizontal_top(|ui| {
                                ui.label(egui::RichText::new("\u{2022}").small());
                                ui.add(egui::Label::new(egui::RichText::new(n).small()).wrap());
                            });
                        }
                    });
                });
        });
}

/// A bar filled up to `part` of it.
fn progress(ui: &mut egui::Ui, part: f32) {
    let k = glass::Look::of(ui);
    let width = ui.available_width().min(360.0);
    let (rect, _) = ui.allocate_exact_size(vec2(width, 8.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 4, k.line);
    let filled = rect.width() * part.clamp(0.0, 1.0);
    let done = egui::Rect::from_min_size(rect.min, vec2(filled, rect.height()));
    ui.painter().rect_filled(done, 4, k.accent);
}

#[cfg(test)]
mod tests {
    use super::super::tests::*;
    use super::*;
    use crate::service::State;

    /// A text drawn, where, and whether it was cut short to fit.
    type Drawn = (String, egui::Rect, bool);

    /// What a frame of `app` as big as its window, but `h` high, shows, and
    /// how long the window is then left alone.
    fn drawn(
        ctx: &egui::Context,
        app: &mut SettingsApp,
        (h, time): (f32, f64),
        events: Vec<egui::Event>,
    ) -> (Vec<Drawn>, Duration) {
        fn find(shape: &egui::Shape, out: &mut Vec<Drawn>) {
            match shape {
                egui::Shape::Vec(v) => v.iter().for_each(|s| find(s, out)),
                egui::Shape::Text(t) if !t.galley.text().is_empty() => out.push((
                    t.galley.text().to_string(),
                    t.galley.rect.translate(t.pos.to_vec2()),
                    t.galley.elided,
                )),
                _ => {}
            }
        }
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                vec2(WINDOW_SIZE[0], h),
            )),
            time: (time > 0.0).then_some(time),
            events,
            ..Default::default()
        };
        let view = input.viewports.entry(egui::ViewportId::ROOT).or_default();
        view.monitor_size = Some(vec2(1920.0, 1080.0));
        let mut out = ctx.run_ui(input, |ui| layout(app, ui));
        out.textures_delta.clear();
        let mut all = Vec::new();
        for c in &out.shapes {
            find(&c.shape, &mut all);
        }
        let rest = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        (all, rest)
    }

    /// `app` on `tab`, drawn until it settled.
    fn settled_on(ctx: &egui::Context, app: &mut SettingsApp, tab: Tab, h: f32) -> Vec<Drawn> {
        app.tab = tab;
        let start = ctx.input(|i| i.time) + 10.0;
        let mut last = Vec::new();
        for i in 0..8 {
            last = drawn(ctx, app, (h, start + f64::from(i) * 10.0), vec![]).0;
        }
        last
    }

    fn app_as(role: Role, lang: Lang, path: &Path) -> (egui::Context, SettingsApp) {
        let mut app = SettingsApp::new(Some(path.to_path_buf()))
            .with_system_language(lang)
            .with_monitors(vec![
                Monitor {
                    rect: Rect::new(0, 0, 2560, 1440),
                    primary: true,
                },
                Monitor {
                    rect: Rect::new(2560, 0, 4480, 1080),
                    primary: false,
                },
            ]);
        let form = app.form_mut();
        form.role = role;
        form.secret = SECRET.into();
        form.language = Some(lang);
        form.server = "desktop:24900".into();
        app.last_form = app.form.clone();
        set_update(
            &app,
            UpdateState::Available(crate::update::Release::unreachable("9.9.9")),
        );
        let ctx = egui::Context::default();
        drawn(&ctx, &mut app, (2400.0, 0.0), vec![]);
        // Said in it whether or not this system has a font for it.
        app.lang = lang;
        (ctx, app)
    }

    #[test]
    fn every_setting_is_on_its_tab() {
        let lang = Lang::En;
        let t = |k: T| k.text(lang).to_string();
        let l = |k: &str| key_label(k, lang).to_string();
        let (path, dir) = temp_conf("tabs-all");
        for role in [Role::Server, Role::Client] {
            let (ctx, mut app) = app_as(role, lang, &path);
            app.form_mut().cross = CrossMode::Held;
            app.form_mut().cross_keys = "ctrl+shift".parse().unwrap();
            app.form_mut().next_screen = "ctrl+alt+right".parse().ok();
            app.install_note = Some("a note on installing".into());
            for tab in Tab::of(role) {
                let texts = settled_on(&ctx, &mut app, *tab, 2400.0);
                let mut want = match (tab, role) {
                    (Tab::Connection, Role::Server) => vec![l("listen")],
                    (Tab::Connection, Role::Client) => {
                        vec![t(T::ServerAddress), t(T::ClientName)]
                    }
                    (Tab::Screens, _) => vec![
                        t(T::Profile),
                        t(T::AddClient),
                        t(T::Rename),
                        t(T::Remove),
                        t(T::ThisComputer),
                        l("side"),
                        l("align"),
                        l("offset"),
                        l("server_monitor"),
                        l("split"),
                        t(T::LayoutHelp),
                    ],
                    (Tab::Cross, _) => vec![
                        t(T::CrossHow),
                        t(T::CrossFree),
                        t(T::CrossHeld),
                        t(T::CrossHotkey),
                        t(T::HeldKey),
                        t(T::OwnKeys),
                        t(T::OwnCombo),
                        t(T::NextScreen),
                        t(T::Clear),
                    ],
                    (Tab::Input, _) => vec![t(T::NotifyOn), t(T::MaxCopy)],
                    (Tab::Program, _) => {
                        vec![
                            l("language"),
                            l("theme"),
                            t(T::ThemeLight),
                            t(T::StartAtLogin),
                            "a note on installing".to_string(),
                        ]
                    }
                    (Tab::Updates, _) => vec![
                        format!("{} {}", t(T::Version), env!("CARGO_PKG_VERSION")),
                        t(T::InstallNew).replace("{version}", "9.9.9"),
                        t(T::UpdateCheck),
                        t(T::CheckEvery),
                        t(T::InfoTitle),
                    ],
                };
                match tab {
                    Tab::Connection => want.extend([
                        l("role"),
                        l("secret"),
                        t(T::Show),
                        t(T::New),
                        t(T::Copy),
                        t(T::ConnectionNote),
                    ]),
                    Tab::Input if role == Role::Client => {
                        want.push(t(T::ReverseWheel));
                        if cfg!(target_os = "macos") {
                            want.push(t(T::SwapControlCommand));
                        }
                    }
                    Tab::Program if crate::service::available() => want.push(t(T::Helper)),
                    _ => {}
                }
                want.push(t(T::Close));
                want.extend(Tab::of(role).iter().map(|t| t.name(role, lang).to_string()));
                for w in want {
                    let there = texts.iter().any(|(t, ..)| *t == w);
                    assert!(there, "{role:?} {tab:?}: no {w:?} in {texts:?}");
                }
            }
        }
        remove(&path, &dir);
    }

    #[test]
    fn nothing_is_cut_short_or_over_something_else_in_any_language() {
        let (path, dir) = temp_conf("tabs-cut");
        let mut wrong = Vec::new();
        for lang in Lang::ALL {
            for role in [Role::Server, Role::Client] {
                let (ctx, mut app) = app_as(role, lang, &path);
                app.form_mut().cross = CrossMode::Held;
                app.form_mut().cross_keys = "ctrl+shift".parse().unwrap();
                app.form_mut().next_screen = "ctrl+alt+shift+pagedown".parse().ok();
                // Not saved in the middle, which says so over the form.
                app.last_form = app.form.clone();
                let gnome = CrossingSupport {
                    held: false,
                    held_key: false,
                    hotkey: true,
                };
                let sway = CrossingSupport {
                    hotkey: false,
                    ..ALL_CROSSING
                };
                let tabs = Tab::of(role).iter().map(|t| (t, ALL_CROSSING));
                let more = [(&Tab::Cross, gnome), (&Tab::Cross, sway)];
                let more = more.into_iter().filter(|_| role == Role::Server);
                for (tab, can) in tabs.chain(more) {
                    app.crossing = can;
                    let texts = settled_on(&ctx, &mut app, *tab, 2400.0);
                    let at = |t: &str| format!("{lang:?} {role:?} {tab:?} {t:?}");
                    for (i, (text, r, cut)) in texts.iter().enumerate() {
                        if *cut {
                            wrong.push(format!("cut: {}", at(text)));
                        }
                        if r.left() < 12.0 || r.right() > WINDOW_SIZE[0] - 12.0 {
                            wrong.push(format!("past the edge: {} {r:?}", at(text)));
                        }
                        for (other, o, _) in &texts[..i] {
                            // The words under a drop are drawn twice.
                            let over = r.shrink(1.5).intersects(o.shrink(1.5));
                            if over && other != text {
                                wrong.push(format!("over {other:?}: {}", at(text)));
                            }
                        }
                    }
                }
            }
        }
        remove(&path, &dir);
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_window_left_alone_is_not_drawn_again() {
        let (path, dir) = temp_conf("tabs-idle");
        for role in [Role::Server, Role::Client] {
            let (ctx, mut app) = app_as(role, Lang::En, &path);
            for tab in Tab::of(role) {
                app.tab = *tab;
                // The drops come to rest first.
                let start = ctx.input(|i| i.time);
                let rest = (1..400)
                    .map(|i| start + f64::from(i) / 30.0)
                    .map(|now| drawn(&ctx, &mut app, (760.0, now), vec![]).1)
                    .last()
                    .unwrap();
                let why = ctx.repaint_causes();
                assert_eq!(rest, Duration::MAX, "{role:?} {tab:?} {why:?}");
            }
        }
        // Nor one that never learns how big its monitor is.
        let (ctx, mut app) = app_as(Role::Client, Lang::En, &path);
        app.sized_for = None;
        let mut rest = Duration::ZERO;
        for i in 0..100 {
            let mut input = egui::RawInput {
                time: Some(2000.0 + f64::from(i)),
                ..Default::default()
            };
            input.viewports.entry(egui::ViewportId::ROOT).or_default();
            let mut out = ctx.run_ui(input, |ui| layout(&mut app, ui));
            out.textures_delta.clear();
            rest = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        }
        remove(&path, &dir);
        assert_eq!(rest, Duration::MAX);
    }

    fn place(texts: &[Drawn], text: &str) -> egui::Pos2 {
        texts
            .iter()
            .find(|(t, ..)| t == text)
            .unwrap_or_else(|| panic!("no {text:?}: {texts:?}"))
            .1
            .center()
    }

    fn key(key: egui::Key, pressed: bool, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn a_hotkey_is_pressed_into_its_field_and_esc_there_leaves_the_window_open() {
        let (path, dir) = temp_conf("tabs-hotkey");
        let (ctx, mut app) = server_app(&path);
        let ctrl = egui::Modifiers::CTRL;
        let texts = settled_on(&ctx, &mut app, Tab::Cross, WINDOW_SIZE[1]);
        click(&ctx, &mut app, place(&texts, T::NoHotkey.text(Lang::En)));
        let texts = settled_on(&ctx, &mut app, Tab::Cross, WINDOW_SIZE[1]);
        place(&texts, T::PressKeys.text(Lang::En));
        // Esc calls it off and does not close the window.
        let esc = vec![key(egui::Key::Escape, true, egui::Modifiers::NONE)];
        frame(&ctx, &mut app, esc);
        assert!(app.listening.is_none() && app.form().next_screen.is_none());
        let closes = window_commands(&ctx, &mut app, false);
        assert!(!closes.contains(&egui::ViewportCommand::Close));
        // Ctrl+S is taken as the hotkey, and saves nothing.
        let texts = settled_on(&ctx, &mut app, Tab::Cross, WINDOW_SIZE[1]);
        click(&ctx, &mut app, place(&texts, T::NoHotkey.text(Lang::En)));
        let press = |k| vec![key(k, true, ctrl)];
        frame(&ctx, &mut app, press(egui::Key::ControlLeft));
        frame(&ctx, &mut app, press(egui::Key::S));
        assert!(app.listening.is_none() && !path.exists());
        assert_eq!(app.form().next_screen, "ctrl+s".parse().ok());
        // Cleared again.
        let texts = settled_on(&ctx, &mut app, Tab::Cross, WINDOW_SIZE[1]);
        click(&ctx, &mut app, place(&texts, T::Clear.text(Lang::En)));
        assert_eq!(app.form().next_screen, None);
        remove(&path, &dir);
    }

    #[test]
    fn what_the_desktop_does_not_allow_is_not_offered_and_says_why() {
        let (path, dir) = temp_conf("tabs-desktop");
        let en = |k: T| k.text(Lang::En).to_string();
        let (ctx, mut app) = server_app(&path);
        let shown = |app: &mut SettingsApp| -> Vec<String> {
            let texts = settled_on(&ctx, app, Tab::Cross, WINDOW_SIZE[1]);
            texts.into_iter().map(|(t, ..)| t).collect()
        };
        let notes = [T::HeldUnknown, T::HotkeyOnClientOnly, T::HotkeyAsks].map(en);
        let all = shown(&mut app);
        assert!(all.contains(&en(T::CrossHeld)));
        assert!(!notes.iter().any(|n| all.contains(n)), "{all:?}");

        // GNOME.
        app.crossing = CrossingSupport {
            held: false,
            held_key: false,
            hotkey: true,
        };
        let gnome = shown(&mut app);
        assert!(!gnome.contains(&en(T::CrossHeld)), "{gnome:?}");
        assert!(gnome.contains(&notes[0]) && gnome.contains(&notes[2]));
        // One the file has can be changed from.
        app.form_mut().cross = CrossMode::Held;
        let kept = shown(&mut app);
        assert!(kept.contains(&en(T::CrossHeld)) && kept.contains(&notes[0]));
        assert!(!kept.contains(&en(T::HeldKey)), "{kept:?}");

        // Sway.
        app.crossing = CrossingSupport {
            hotkey: false,
            ..ALL_CROSSING
        };
        let sway = shown(&mut app);
        assert!(sway.contains(&en(T::HeldKey)) && sway.contains(&notes[1]));
        assert!(!sway.contains(&notes[0]) && !sway.contains(&notes[2]));
        remove(&path, &dir);
    }

    #[test]
    fn where_the_desktop_tells_only_modifiers_no_other_key_is_taken_to_hold() {
        let (path, dir) = temp_conf("tabs-kde");
        let (ctx, mut app) = server_app(&path);
        app.crossing = CrossingSupport {
            held_key: false,
            ..ALL_CROSSING
        };
        app.form_mut().cross = CrossMode::Held;
        app.form_mut().cross_keys = "ctrl+shift".parse().unwrap();
        let why = T::HeldModifiersOnly
            .text(Lang::En)
            .replace("{keys}", &keys::mods_text(all_mods(), ", "));
        let ctrl = egui::Modifiers::CTRL;
        let said = |texts: &[Drawn]| texts.iter().any(|(t, ..)| *t == why);

        let texts = settled_on(&ctx, &mut app, Tab::Cross, WINDOW_SIZE[1]);
        assert!(!said(&texts), "{texts:?}");
        let now = keys::combo_text(app.form().cross_keys, Lang::En, true);
        click(&ctx, &mut app, place(&texts, &now));
        frame(
            &ctx,
            &mut app,
            vec![key(egui::Key::ControlLeft, true, ctrl)],
        );
        frame(&ctx, &mut app, vec![key(egui::Key::Space, true, ctrl)]);
        assert!(app.listening.is_some(), "still waits");
        assert_eq!(app.form().cross_keys, "ctrl+shift".parse().unwrap());
        assert!(said(&settled_on(
            &ctx,
            &mut app,
            Tab::Cross,
            WINDOW_SIZE[1]
        )));
        frame(&ctx, &mut app, vec![key(egui::Key::AltLeft, true, ctrl)]);
        frame(&ctx, &mut app, vec![key(egui::Key::AltLeft, false, ctrl)]);
        assert_eq!(app.form().cross_keys, "ctrl+alt".parse().unwrap());
        // One the file has with another key says so by itself.
        app.form_mut().cross_keys = "ctrl+space".parse().unwrap();
        assert!(said(&settled_on(
            &ctx,
            &mut app,
            Tab::Cross,
            WINDOW_SIZE[1]
        )));
        remove(&path, &dir);
    }

    #[test]
    fn how_the_cursor_crosses_goes_into_a_server_s_file_unless_it_is_the_default() {
        let (path, dir) = temp_conf("tabs-cross");
        let (_ctx, mut app) = server_app(&path);
        assert!(app.save(), "{:?}", app.error());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("cross") && !text.contains("next_screen"));
        let form = app.form_mut();
        form.cross = CrossMode::Held;
        form.cross_keys = "ctrl+shift".parse().unwrap();
        form.next_screen = "ctrl+alt+right".parse().ok();
        assert!(app.save(), "{:?}", app.error());
        let cfg = config::load(&path).unwrap();
        assert_eq!(cfg.cross, Some(CrossMode::Held));
        assert_eq!(cfg.cross_keys, "ctrl+shift".parse().ok());
        assert_eq!(cfg.next_screen_hotkey, "ctrl+alt+right".parse().ok());
        // Read back into the form, and kept while the computer is a client.
        let mut app = SettingsApp::new(Some(path.clone()));
        assert_eq!(app.form().cross, CrossMode::Held);
        app.form_mut().role = Role::Client;
        app.form_mut().server = "desktop".into();
        assert!(app.save(), "{:?}", app.error());
        let cfg = config::load(&path).unwrap();
        remove(&path, &dir);
        assert_eq!(cfg.cross_keys, "ctrl+shift".parse().ok());
        assert_eq!(cfg.next_screen_hotkey, "ctrl+alt+right".parse().ok());
    }

    #[test]
    fn a_wrong_value_on_another_tab_is_gone_to() {
        let (path, dir) = temp_conf("tabs-error");
        let (_ctx, mut app) = server_app(&path);
        for (tab, spoil) in [
            (
                Tab::Connection,
                (|f: &mut Form| f.port = "0".into()) as fn(&mut Form),
            ),
            (Tab::Input, |f| f.max_copy = "much".into()),
        ] {
            let good = app.form().clone();
            spoil(app.form_mut());
            app.tab = Tab::Updates;
            assert!(!app.save());
            assert_eq!(app.tab(), tab);
            *app.form_mut() = good;
        }
        // One the file holds as the window opens.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "role = server\nsecret = password\n").unwrap();
        app.tab = Tab::Updates;
        app.reload();
        let gone_to = app.tab();
        // A tab the role does not have gives way to the first.
        app.tab = Tab::Cross;
        app.form_mut().role = Role::Client;
        remove(&path, &dir);
        assert_eq!((gone_to, app.tab()), (Tab::Connection, Tab::Connection));
    }

    #[test]
    fn red_dots_show_what_needs_a_look() {
        let on = State {
            on: true,
            running: true,
            ..Default::default()
        };
        let other = State {
            other_version: true,
            ..on.clone()
        };
        assert!(!helper_needs_a_look(true, true, &on));
        assert!(helper_needs_a_look(true, true, &other), "another version");
        assert!(helper_needs_a_look(true, true, &State::default()), "off");
        assert!(helper_needs_a_look(true, false, &State::default()), "off");
        assert!(!helper_needs_a_look(false, true, &other), "not on Windows");

        let (path, dir) = temp_conf("tabs-dots");
        let (_ctx, mut app) = server_app(&path);
        set_update(&app, UpdateState::UpToDate);
        assert!(!app.needs_a_look(Tab::Updates));
        let r = crate::update::Release::unreachable("9.9.9");
        set_update(&app, UpdateState::Available(r));
        assert!(app.needs_a_look(Tab::Updates));
        for tab in [Tab::Connection, Tab::Screens, Tab::Cross, Tab::Input] {
            assert!(!app.needs_a_look(tab));
        }
        // Not looked for: not pointed at either.
        app.form_mut().update_check = false;
        assert!(!app.needs_a_look(Tab::Updates));
        remove(&path, &dir);
    }

    #[test]
    fn a_new_profile_is_named_by_typing_at_once() {
        let (path, dir) = temp_conf("tabs-profile");
        for lang in [Lang::En, Lang::De] {
            let (ctx, mut app) = app_as(Role::Server, lang, &path);
            let texts = settled_on(&ctx, &mut app, Tab::Screens, WINDOW_SIZE[1]);
            click(&ctx, &mut app, place(&texts, T::Add.text(lang)));
            frame(&ctx, &mut app, vec![]);
            type_in(&ctx, &mut app, " desk");
            let name = app.form().profile.clone();
            assert!(name.ends_with(" desk"), "{name:?}");
        }
        remove(&path, &dir);
    }

    #[test]
    fn a_switch_turns_with_a_click_on_what_its_row_says() {
        let (path, dir) = temp_conf("tabs-switch");
        let (ctx, mut app) = server_app(&path);
        for text in [T::NotifyOn, T::NotifySummary, T::NotifyOn] {
            let was = app.form().notify;
            let texts = settled_on(&ctx, &mut app, Tab::Input, WINDOW_SIZE[1]);
            click(&ctx, &mut app, place(&texts, text.text(Lang::En)));
            assert_eq!(app.form().notify, !was);
        }
        remove(&path, &dir);
    }
}

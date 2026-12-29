//! The controls of the settings window that are drops of water: the tabs, a
//! choice of a few and the switch, with the card and the buttons around them.
//!
//! A drop runs on springs: its speed stretches it and thins its tail, and the
//! stretch has a softer spring of its own, so it wobbles where it stops. Once
//! it is still, nothing here asks for another frame.

use std::sync::Arc;

use eframe::egui::{
    self, Color32, CursorIcon, EventFilter, Galley, Id, InnerResponse, Key, Mesh, Modifiers, Pos2,
    Rect, Response, Role, Sense, Shape, Stroke, StrokeKind, TextStyle, Ui, Vec2, WidgetInfo, pos2,
    vec2,
};

/// The colors of the window, named by what they are for.
#[derive(Clone, Copy)]
pub struct Look {
    /// The background, from its top to its bottom.
    pub page: (Color32, Color32),
    pub card: Color32,
    /// Around a card and the tabs.
    pub edge: Color32,
    /// The shadow under what lies on the page.
    pub cast: Color32,
    pub text: Color32,
    /// Titles above cards, and choices that are not made.
    pub mute: Color32,
    /// Notes under the name of a row.
    pub dim: Color32,
    /// Between two rows of a card, and around fields.
    pub line: Color32,
    /// The inside of a field.
    pub sunken: Color32,
    pub accent: Color32,
    /// The dot on what needs a look.
    pub red: Color32,
    /// A badge that all is well: its text and what is behind it.
    pub ok: (Color32, Color32),
    pub warn: (Color32, Color32),
    /// What the tabs lie on.
    bar: Color32,
    button: (Color32, Color32),
    button_text: Color32,
    main: (Color32, Color32),
    main_text: Color32,
    /// The drop, from its top over its middle to its bottom.
    water: [Color32; 3],
    /// The light that gathers at the bottom of the drop.
    glow: Color32,
    water_text: Color32,
    /// The same of the switch's knob.
    knob: [Color32; 3],
    knob_glow: Color32,
    knob_cast: Color32,
    off: Color32,
    on: Color32,
}

/// 0xRRGGBBAA.
const fn hex(c: u32) -> Color32 {
    let [r, g, b, a] = c.to_be_bytes();
    Color32::from_rgba_unmultiplied_const(r, g, b, a)
}

impl Look {
    /// The colors for the theme `ui` is drawn in.
    pub fn of(ui: &Ui) -> Look {
        if ui.visuals().dark_mode {
            Look {
                page: (hex(0x191722ff), hex(0x101620ff)),
                card: hex(0x2e3242c7),
                edge: hex(0xffffff1c),
                cast: hex(0x00000073),
                text: hex(0xe8eaedff),
                mute: hex(0xb6bcc6ff),
                dim: hex(0x9ba1acff),
                line: hex(0x343a43ff),
                sunken: hex(0x0e1017b0),
                accent: hex(0xb6a0fbff),
                red: hex(0xff6a61ff),
                ok: (hex(0x5eead4ff), hex(0x2dd4bf24)),
                warn: (hex(0xfcd28aff), hex(0xf59e0b1c)),
                bar: hex(0x2a2d3cb8),
                button: (hex(0x6a5f9eff), hex(0x574d85ff)),
                button_text: hex(0xf1ecffff),
                main: (hex(0xc3adfdff), hex(0x9077f4ff)),
                main_text: hex(0x11151aff),
                water: [hex(0x8f7ce0d9), hex(0x8270d4c4), hex(0xa593f5cc)],
                glow: hex(0xd8ccffa6),
                water_text: hex(0xffffffff),
                knob: [hex(0xffffffff), hex(0xffffffff), hex(0xe2dbfaff)],
                knob_glow: hex(0xefeaff8c),
                knob_cast: hex(0x0000004d),
                off: hex(0x3b414cff),
                on: hex(0x8471d8ff),
            }
        } else {
            Look {
                page: (hex(0xeef0f6ff), hex(0xe8e8f2ff)),
                card: hex(0xfffffff0),
                edge: hex(0xffffffe6),
                cast: hex(0x564a8229),
                text: hex(0x1c1c1cff),
                mute: hex(0x4a4f57ff),
                dim: hex(0x646971ff),
                line: hex(0xdcdfe4ff),
                sunken: hex(0xf3f4f8ff),
                accent: hex(0x6f52e0ff),
                red: hex(0xe0312bff),
                ok: (hex(0x0d6f66ff), hex(0x2dd4bf29)),
                warn: (hex(0x8d5a0bff), hex(0xf59e0b1f)),
                bar: hex(0xffffffb8),
                button: (hex(0xe7dffcff), hex(0xd5caf8ff)),
                button_text: hex(0x4a2bb8ff),
                main: (hex(0x8058e6ff), hex(0x6141d6ff)),
                main_text: hex(0xffffffff),
                water: [hex(0xbda9fad9), hex(0xcdbefcc4), hex(0xdccffecc)],
                glow: hex(0xffffffe6),
                water_text: hex(0x40239fff),
                knob: [hex(0xffffffff), hex(0xffffffff), hex(0xefeaffff)],
                knob_glow: hex(0xffffffff),
                knob_cast: hex(0x3a1fa01c),
                off: hex(0xdfe2e8ff),
                on: hex(0x8f70f2ff),
            }
        }
    }
}

/// One of the [`tabs`].
pub struct Tab<'a> {
    pub label: &'a str,
    /// A red dot on the tab, and what a screen reader says for it.
    pub dot: Option<&'a str>,
}

const TABS_HEIGHT: f32 = 38.0;
/// How high a button, a choice, a field and a list are.
pub const CONTROL_HEIGHT: f32 = 30.0;
const SWITCH: Vec2 = vec2(44.0, 24.0);
const CARD_ROUNDING: f32 = 16.0;
const DOT: f32 = 4.0;

/// Room at both sides of a word in a choice that has all the room it wants,
/// and the least there is before the letters get smaller.
const PAD: f32 = 16.0;
const LEAST_PAD: f32 = 4.0;
/// The smallest letters before a word is cut short.
const LEAST_TEXT: f32 = 10.0;

/// The tabs, as wide as `ui`. The drop does not leave their bar. The response
/// is `changed()` when another tab was chosen.
pub fn tabs(ui: &mut Ui, id: Id, tabs: &[Tab<'_>], selected: &mut usize) -> Response {
    let size = vec2(ui.available_width(), TABS_HEIGHT);
    let words = Words::fit(
        ui,
        tabs.iter().map(|t| t.label),
        size.x - 2.0 * TAB.inset,
        0.0,
    );
    let (_, rect) = ui.allocate_space(size);
    let dots: Vec<_> = tabs.iter().map(|t| t.dot).collect();
    strip(ui, id, rect, &TAB, words, &dots, selected)
}

/// A choice between a few `labels`. The drop does not leave its track.
pub fn segmented(ui: &mut Ui, id: Id, labels: &[&str], selected: &mut usize) -> Response {
    let rim = 2.0 * CHOICE.inset;
    let words = Words::fit(ui, labels.iter().copied(), room(ui) - rim, PAD);
    let width = words.boxes.last().map_or(0.0, |b| b.1) + rim;
    let (_, rect) = ui.allocate_space(vec2(width, CONTROL_HEIGHT));
    strip(ui, id, rect, &CHOICE, words, &[], selected)
}

/// A switch. `label` is its name for a screen reader.
pub fn switch(ui: &mut Ui, on: &mut bool, label: &str) -> Response {
    let (rect, mut response) = ui.allocate_exact_size(SWITCH, Sense::click_and_drag());
    let mut water = Water::of(ui, response.id, knob_place(*on));
    let was = *on;
    let (held, let_go) = water.hold(ui, &response, &KNOB);
    if let Some(hand) = let_go {
        if hand.drag {
            *on = water.p.x > SWITCH.x / 2.0;
        } else if rect.contains(pos2(rect.left() + hand.x, hand.y)) {
            *on = !*on;
        }
    } else if !held && response.clicked() {
        *on = !*on;
    }
    if *on != was {
        response.mark_changed();
    }
    let (enabled, value) = (ui.is_enabled(), *on);
    response.widget_info(|| WidgetInfo::selected(Role::Switch, enabled, value, label));
    water.run(ui, response.id, rect, knob_place(*on), &KNOB);

    if ui.is_rect_visible(rect) {
        let k = Look::of(ui);
        let (from, to) = (middle(knob_place(false)), middle(knob_place(true)));
        let part = ((water.p.x - from) / (to - from)).clamp(0.0, 1.0);
        let track = k.off.lerp_to_gamma(k.on, part);
        ui.painter().rect_filled(rect, rect.height() / 2.0, track);
        let body = water.body(rect.size(), &KNOB);
        ui.painter().add(body.shade(rect, k.knob_cast));
        ui.painter()
            .add(body.mesh(rect.min, pixel(ui), k.knob, k.knob_glow, 0.06));
        focus_ring(ui, &response, rect.expand(1.0));
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// A button, with `main` the one that matters most.
pub fn button(ui: &mut Ui, text: &str, main: bool) -> Response {
    let k = Look::of(ui);
    let font = TextStyle::Button.resolve(ui.style());
    let galley = line(ui, text, font, room(ui) - 2.0 * PAD);
    let size = vec2(galley.size().x + 2.0 * PAD, CONTROL_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, text));
    if ui.is_rect_visible(rect) {
        let ease = |salt: &str, on: bool| {
            let time = if calm(ui) { 0.0 } else { 0.15 };
            ui.ctx()
                .animate_bool_with_time(response.id.with(salt), on, time)
        };
        let over = ease("over", response.hovered());
        let down = ease("down", response.is_pointer_button_down_on());
        let light = 1.0 + 0.05 * over - 0.09 * down;
        let scale = 1.0 - 0.03 * down;
        let ((top, bottom), color) = if main {
            (k.main, k.main_text)
        } else {
            (k.button, k.button_text)
        };
        let shown = Rect::from_center_size(rect.center(), rect.size() * scale);
        let radius = shown.height() / 2.0;
        if enabled {
            let (drop, blur) = if main { (4.0, 12.0) } else { (3.0, 9.0) };
            ui.painter().add(shadow(shown, radius, drop, blur, k.cast));
        }
        let colors = (lit(top, light), lit(bottom, light));
        ui.painter().add(gradient(shown, radius, colors, pixel(ui)));
        let at = rect.center() - galley.size() / 2.0;
        if scale == 1.0 {
            ui.painter().galley(at, galley, color);
        } else {
            let about = (rect.center(), scale);
            ui.painter()
                .add(through(ui, &galley, at, color, about, None));
        }
        focus_ring(ui, &response, rect);
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// Draws the round face of a button with no words in `r`, lit while the
/// pointer is over it (`response`). Gives the colour to draw on it with.
pub fn disc(ui: &Ui, r: Rect, response: &Response) -> Color32 {
    let k = Look::of(ui);
    let light = if response.hovered() { 1.05 } else { 1.0 };
    let radius = r.height() / 2.0;
    ui.painter().add(shadow(r, radius, 2.0, 7.0, k.cast));
    let colors = (lit(k.button.0, light), lit(k.button.1, light));
    ui.painter().add(gradient(r, radius, colors, pixel(ui)));
    k.button_text
}

/// A card as wide as `ui` around what `add` draws. The room between two
/// cards is left to the caller.
pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    let k = Look::of(ui);
    // Its size is known only once its contents are drawn.
    let under = ui.painter().add(Shape::Noop);
    let shown = egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(16, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        });
    let rect = shown.response.rect;
    let edge = Stroke::new(1.0, k.edge);
    let shapes = vec![
        shadow(rect, CARD_ROUNDING, 6.0, 18.0, k.cast),
        Shape::rect_filled(rect, CARD_ROUNDING, k.card),
        Shape::rect_stroke(rect, CARD_ROUNDING, edge, StrokeKind::Outside),
    ];
    ui.painter().set(under, Shape::Vec(shapes));
    shown
}

/// The red dot on what needs a look, at the right top of a word at
/// `right_top_of`.
pub fn dot(ui: &Ui, right_top_of: Rect) {
    let at = right_top_of.right_top() + vec2(1.0 + DOT, DOT);
    ui.painter().circle_filled(at, DOT, Look::of(ui).red);
}

/// The width a control may take: what is left of the line, or all of one
/// where the next line is free.
fn room(ui: &Ui) -> f32 {
    if ui.layout().main_wrap() {
        ui.max_rect().width()
    } else {
        ui.available_width()
    }
}

fn pixel(ui: &Ui) -> f32 {
    1.0 / ui.ctx().pixels_per_point()
}

/// Whether nothing is to move: without time for animations there are none.
fn calm(ui: &Ui) -> bool {
    ui.style().animation_time <= 0.0
}

fn middle((left, right): (f32, f32)) -> f32 {
    (left + right) / 2.0
}

fn knob_place(on: bool) -> (f32, f32) {
    let wide = SWITCH.y;
    let left = if on {
        SWITCH.x - KNOB.inset - wide
    } else {
        KNOB.inset
    };
    (left, left + wide)
}

fn focus_ring(ui: &Ui, response: &Response, rect: Rect) {
    if response.has_focus() {
        let rect = rect.expand(2.0);
        let ring = Stroke::new(2.0, Look::of(ui).accent);
        ui.painter()
            .rect_stroke(rect, rect.height() / 2.0, ring, StrokeKind::Outside);
    }
}

/// `text` on one line, cut short where it is wider than `room`.
fn line(ui: &Ui, text: &str, font: egui::FontId, room: f32) -> Arc<Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.into(), font, Color32::PLACEHOLDER);
    job.wrap = egui::text::TextWrapping::truncate_at_width(room.max(1.0));
    ui.painter().layout_job(job)
}

/// The words of a strip and where each lies, from the left of the first.
struct Words {
    names: Vec<String>,
    galleys: Vec<Arc<Galley>>,
    boxes: Vec<(f32, f32)>,
}

impl Words {
    /// `names` side by side in `room`: with `pad` at their sides, or over all
    /// of it with 0. Where they are too long there is less room around them,
    /// then their letters get smaller, and only then they are cut short.
    fn fit<'a>(ui: &Ui, names: impl Iterator<Item = &'a str>, room: f32, pad: f32) -> Words {
        let names: Vec<String> = names.map(str::to_string).collect();
        let mut font = TextStyle::Button.resolve(ui.style());
        let all = |font: &egui::FontId, most: f32| -> Vec<Arc<Galley>> {
            names
                .iter()
                .map(|n| line(ui, n, font.clone(), most))
                .collect()
        };
        let count = names.len().max(1) as f32;
        let least = room - 2.0 * LEAST_PAD * count;
        let sum = |g: &[Arc<Galley>]| g.iter().map(|g| g.size().x).sum::<f32>();
        let mut galleys = all(&font, f32::INFINITY);
        while sum(&galleys) > least && font.size > LEAST_TEXT {
            font.size = (font.size - 0.5).max(LEAST_TEXT);
            galleys = all(&font, f32::INFINITY);
        }
        if sum(&galleys) > least {
            let widths: Vec<f32> = galleys.iter().map(|g| g.size().x).collect();
            galleys = all(&font, longest(&widths, least));
        }
        let free = ((room - sum(&galleys)) / count / 2.0).max(0.0);
        let pad = if pad > 0.0 { free.min(pad) } else { free };
        let mut left = 0.0;
        let boxes = galleys.iter().map(|g| {
            let from = left;
            left += g.size().x + 2.0 * pad;
            (from, left)
        });
        Words {
            boxes: boxes.collect(),
            galleys,
            names,
        }
    }
}

/// The width to cut `widths` at for them to fit into `room` together: only
/// the longest ones lose something.
fn longest(widths: &[f32], room: f32) -> f32 {
    let mut sorted = widths.to_vec();
    sorted.sort_by(f32::total_cmp);
    let mut left = room.max(0.0);
    for (i, w) in sorted.iter().enumerate() {
        let each = left / (sorted.len() - i) as f32;
        if *w > each {
            return each;
        }
        left -= w;
    }
    f32::INFINITY
}

/// A row of words, the chosen one seen through the drop.
fn strip(
    ui: &mut Ui,
    id: Id,
    rect: Rect,
    how: &How,
    words: Words,
    dots: &[Option<&str>],
    selected: &mut usize,
) -> Response {
    // Only the pointer uses the track: the keyboard goes to its words.
    let mut track = ui.interact(rect, id, Sense::DRAG);
    let count = words.boxes.len();
    if count == 0 {
        return track;
    }
    let place = |i: usize| (words.boxes[i].0 + how.inset, words.boxes[i].1 + how.inset);
    let was = *selected;
    *selected = was.min(count - 1);
    let mut water = Water::of(ui, id, place(*selected));

    let focused = (0..count).find(|&i| ui.memory(|m| m.has_focus(id.with(i))));
    if focused.is_some() && ui.is_enabled() {
        let last = count - 1;
        let at = *selected;
        ui.input_mut(|i| {
            for (key, to) in [
                (Key::ArrowRight, (at + 1) % count),
                (Key::ArrowLeft, (at + last) % count),
                (Key::Home, 0),
                (Key::End, last),
            ] {
                if i.consume_key(Modifiers::NONE, key) {
                    *selected = to;
                }
            }
        });
    }
    let (held, let_go) = water.hold(ui, &track, how);
    let near = |x: f32| {
        let far = |i: &usize| (middle(place(*i)) - x).abs();
        (0..count)
            .min_by(|a, b| far(a).total_cmp(&far(b)))
            .unwrap_or(0)
    };
    if let Some(hand) = &let_go {
        if hand.drag {
            *selected = near(water.p.x);
        } else if rect
            .expand(4.0)
            .contains(pos2(rect.left() + hand.x, hand.y))
        {
            let on = (0..count).find(|&i| place(i).0 <= hand.x && hand.x < place(i).1);
            *selected = on.unwrap_or_else(|| near(hand.x));
        }
    }

    // The focus stays on the chosen word, the only one that takes it. Moved
    // before the others are drawn: egui takes it from one that does not.
    let follow = |selected: usize| {
        if focused.is_some_and(|f| f != selected) {
            ui.memory_mut(|m| m.request_focus(id.with(selected)));
        }
    };
    follow(*selected);

    let part = |i: usize| {
        let (left, right) = place(i);
        let y = rect.y_range().shrink(how.inset);
        Rect::from_x_y_ranges(rect.left() + left..=rect.left() + right, y)
    };
    let sense = |i: usize, selected: usize| {
        if i == selected {
            Sense::click()
        } else {
            Sense::CLICK
        }
    };
    let mut parts = Vec::new();
    let at = *selected;
    for i in 0..count {
        let response = ui.interact(part(i), id.with(i), sense(i, at));
        // The track has seen to the pointer unless a press and its release
        // came at once.
        if response.clicked() && !held && let_go.is_none() {
            *selected = i;
        }
        parts.push(response);
    }
    if *selected != was {
        track.mark_changed();
    }
    if *selected != at {
        follow(*selected);
    }
    let filter = EventFilter {
        horizontal_arrows: true,
        ..Default::default()
    };
    ui.memory_mut(|m| m.set_focus_lock_filter(id.with(*selected), filter));
    if parts.iter().any(Response::gained_focus) {
        // The arrows are the strip's own only from the next frame on.
        ui.ctx().request_repaint();
    }
    let (enabled, role) = (
        ui.is_enabled(),
        if how.bar {
            Role::Tab
        } else {
            Role::RadioButton
        },
    );
    for (i, response) in parts.iter().enumerate() {
        let on = i == *selected;
        response.widget_info(|| WidgetInfo::selected(role, enabled, on, &words.names[i]));
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_selected(on);
            if let Some(Some(dot)) = dots.get(i) {
                node.set_description(*dot);
            }
        });
        if enabled && response.contains_pointer() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if words.galleys[i].elided {
            response.clone().on_hover_text(&words.names[i]);
        }
    }
    water.run(ui, id, rect, place(*selected), how);
    if !ui.is_rect_visible(rect) {
        return track;
    }

    let k = Look::of(ui);
    let radius = rect.height() / 2.0;
    let painter = ui.painter();
    if how.bar {
        painter.add(shadow(rect, radius, 6.0, 18.0, k.cast));
        painter.rect_filled(rect, radius, k.bar);
        painter.add(inner_shadow(rect, radius, 1.0, 3.0, k.cast));
        painter.rect_stroke(rect, radius, Stroke::new(1.0, k.edge), StrokeKind::Inside);
    } else {
        let edge = Stroke::new(1.0, k.line);
        painter.rect(rect, radius, k.sunken, edge, StrokeKind::Inside);
    }
    let body = water.body(rect.size(), how);
    painter.add(body.mesh(rect.min, pixel(ui), k.water, k.glow, 0.25));
    let about = (
        rect.min + vec2(body.cx, rect.height() / 2.0),
        1.0 + 0.09 * body.up.max(0.0),
    );
    let soft = pixel(ui) / 2.0;
    for (i, galley) in words.galleys.iter().enumerate() {
        let word = Rect::from_center_size(part(i).center(), galley.size());
        let on = i == *selected;
        let reach = word.x_range().expand(word.width() * 0.09 + body.a * 0.09);
        let apart = rect.left() + body.cx - body.a > reach.max
            || rect.left() + body.cx + body.a < reach.min;
        if water.still() || apart {
            let color = if on && !apart { k.water_text } else { k.mute };
            painter.galley(word.min, galley.clone(), color);
        } else {
            // A word is there once in the drop and once out of it, each
            // only where the other is not.
            let half = |x: f32| body.half_at(x - rect.left());
            let out = Cut {
                half: &half,
                middle: rect.center().y,
                soft,
                inside: false,
            };
            let within = Cut {
                inside: true,
                ..out
            };
            let none = (Pos2::ZERO, 1.0);
            painter.add(through(ui, galley, word.min, k.mute, none, Some(out)));
            painter.add(through(
                ui,
                galley,
                word.min,
                k.water_text,
                about,
                Some(within),
            ));
        }
        if let Some(Some(_)) = dots.get(i) {
            // Next to the word, but over its corner where that would be outside
            // of its tab.
            let free = (part(i).right() - word.right()).max(0.0);
            let close = (1.0 + 2.0 * DOT - free).clamp(0.0, 6.0);
            let at = word.right_top() + vec2(1.0 + DOT - close, DOT - close * 0.75);
            let deep = body.half_at(at.x - rect.left()) - (at.y - rect.center().y).abs();
            let wet = (deep / DOT).clamp(0.0, 1.0);
            let at = at.lerp(about.0 + (at - about.0) * about.1, wet);
            if wet > 0.0 {
                painter.circle_filled(at, DOT + 1.5, Color32::WHITE.gamma_multiply(wet));
            }
            painter.circle_filled(at, DOT, k.red);
        }
    }
    focus_ring(ui, &parts[*selected], part(*selected));
    track
}

/// What sets one kind of drop apart from another.
struct How {
    /// Between the track and the drop at rest.
    inset: f32,
    /// How much its speed stretches it.
    gain: f32,
    /// How much it grows while it is held.
    lift: f32,
    /// Whether its track is the bar of the tabs, which lies on the page.
    bar: bool,
    /// How far the pointer moves before it drags.
    slack: f32,
    /// Whether it can be dragged from anywhere on the track.
    anywhere: bool,
}

const TAB: How = How {
    inset: 4.0,
    gain: 1.0,
    lift: 0.1,
    bar: true,
    slack: 5.0,
    anywhere: false,
};
const CHOICE: How = How {
    inset: 3.0,
    bar: false,
    ..TAB
};
const KNOB: How = How {
    inset: 3.0,
    gain: 1.5,
    lift: 0.16,
    bar: false,
    slack: 3.0,
    anywhere: true,
};

#[derive(Clone, Copy, Default)]
struct Spring {
    x: f32,
    v: f32,
}

impl Spring {
    fn at(x: f32) -> Spring {
        Spring { x, v: 0.0 }
    }

    fn pull(&mut self, to: f32, stiff: f32, damp: f32, dt: f32) {
        self.v += ((to - self.x) * stiff - self.v * damp) * dt;
        self.x += self.v * dt;
    }

    fn off(&self, to: f32) -> f32 {
        (self.x - to).abs() + self.v.abs() * 0.05
    }
}

/// The pointer on a drop. Its places are from the left of the track.
#[derive(Clone, Copy)]
struct Hand {
    x: f32,
    /// On the screen.
    y: f32,
    start: f32,
    /// From the middle of the drop to where it was taken.
    off: f32,
    own: bool,
    drag: bool,
}

/// One body of water, kept from frame to frame.
#[derive(Clone, Copy)]
struct Water {
    /// Its middle, from the left of the track.
    p: Spring,
    w: Spring,
    /// How much it is stretched, how thin its tail is and to which side, and
    /// how far it is lifted.
    e: Spring,
    t: Spring,
    up: Spring,
    hand: Option<Hand>,
    /// The last frame it was in.
    frame: u64,
}

impl Water {
    fn at(place: (f32, f32)) -> Water {
        let none = Spring::default();
        let (p, w) = (Spring::at(middle(place)), Spring::at(place.1 - place.0));
        Water {
            p,
            w,
            e: none,
            t: none,
            up: none,
            hand: None,
            frame: 0,
        }
    }

    /// The drop `id` as the last frame left it, or at `place` when it was not
    /// in that frame.
    fn of(ui: &Ui, id: Id, place: (f32, f32)) -> Water {
        let now = ui.ctx().cumulative_frame_nr();
        ui.data(|d| d.get_temp::<Water>(id))
            .filter(|w| w.frame + 1 >= now)
            .unwrap_or_else(|| Water::at(place))
    }

    fn still(&self) -> bool {
        self.hand.is_none() && self.e.x == 0.0 && self.t.x == 0.0 && self.up.x == 0.0
    }

    /// Follows the pointer on `track`. Whether it is held, and the hand that
    /// let it go now.
    fn hold(&mut self, ui: &Ui, track: &Response, how: &How) -> (bool, Option<Hand>) {
        let left = track.rect.left();
        let (at, primary, released) = ui.input(|i| {
            (
                i.pointer.latest_pos(),
                i.pointer.primary_down(),
                i.pointer.primary_released(),
            )
        });
        let down = track.is_pointer_button_down_on() && primary && ui.is_enabled();
        if down && self.hand.is_none() {
            let from = ui
                .input(|i| i.pointer.press_origin())
                .or(at)
                .unwrap_or(track.rect.min);
            let (x, off) = (from.x - left, from.x - left - self.p.x);
            let own = how.anywhere || off.abs() < self.w.x / 2.0;
            self.hand = Some(Hand {
                x,
                y: from.y,
                start: x,
                off,
                own,
                drag: false,
            });
        }
        if let (Some(hand), Some(at)) = (&mut self.hand, at) {
            (hand.x, hand.y) = (at.x - left, at.y);
            hand.drag |= hand.own && (hand.x - hand.start).abs() > how.slack;
        }
        if down {
            return (true, None);
        }
        (
            false,
            self.hand.take().filter(|_| released && ui.is_enabled()),
        )
    }

    /// Moves the drop on towards `place`, keeps it, and asks for the next
    /// frame while it moves.
    fn run(&mut self, ui: &Ui, id: Id, track: Rect, place: (f32, f32), how: &How) {
        let now = ui.ctx().cumulative_frame_nr();
        if !ui.is_rect_visible(track) || (calm(ui) && self.hand.is_none()) {
            *self = Water::at(place);
        } else if self.frame != now {
            // Not again when egui draws the same frame twice.
            let dt = ui.input(|i| i.stable_dt).clamp(0.001, 0.032);
            if self.step(place, track.width(), how, dt) {
                ui.ctx().request_repaint();
            }
        }
        self.frame = now;
        ui.data_mut(|d| d.insert_temp(id, *self));
    }

    /// Whether it still moves.
    fn step(&mut self, place: (f32, f32), track: f32, how: &How, dt: f32) -> bool {
        const PARTS: u8 = 6;
        let wide = (place.1 - place.0).max(1.0);
        let mut to = middle(place);
        let drag = self.hand.filter(|h| h.drag);
        if let Some(hand) = drag {
            let low = how.inset + wide / 2.0;
            let high = (track - low).max(low);
            let x = hand.x - hand.off;
            let free = x.clamp(low, high);
            to = free + (x - free) * 0.18;
        }
        let held = self.hand.is_some();
        let (stiff, damp) = if drag.is_some() {
            (620.0, 40.0)
        } else {
            (205.0, 21.5)
        };
        let h = dt / f32::from(PARTS);
        for _ in 0..PARTS {
            self.p.pull(to, stiff, damp, h);
            self.w.pull(wide, 300.0, 30.0, h);
            let q = self.p.v / (wide * 11.0) * how.gain;
            self.e.pull(0.46 * (q.abs() * 1.15).tanh(), 310.0, 10.5, h);
            self.t.pull((q * 1.9).tanh(), 240.0, 26.0, h);
            let up = if held {
                1.0
            } else {
                0.8 * (q.abs() * 1.5).tanh()
            };
            self.up.pull(up, 360.0, 24.0, h);
        }
        let up = if held { 1.0 } else { 0.0 };
        let moves = (self.p.x - to).abs() >= 0.15
            || self.p.v.abs() >= 3.0
            || self.w.off(wide) >= 0.2
            || self.e.off(0.0) + self.t.off(0.0) + self.up.off(up) >= 0.012;
        if !moves && !held {
            *self = Water {
                frame: self.frame,
                ..Water::at(place)
            };
        }
        moves
    }

    /// The shape it has now in a track of `size`.
    fn body(&self, size: Vec2, how: &How) -> Body {
        let high = size.y - 2.0 * how.inset;
        let e = self.e.x.clamp(-0.3, 0.8);
        let t = self.t.x.clamp(-1.0, 1.0);
        let up = self.up.x.clamp(-0.1, 1.2);
        let (tail, dir) = (t.abs(), if t < 0.0 { -1.0 } else { 1.0 });
        let mut b = high / 2.0 * (1.0 + how.lift * up) / (1.0 + e).sqrt();
        let mut a = self.w.x / 2.0 * (1.0 + e) + high * how.lift / 2.0 * up;
        let mut cx = self.p.x - t * e.max(0.0) * self.w.x * 0.16;
        let round = size.y / 2.0 - 1.0;
        // Pressed against the end of its track it flattens there.
        let least = (self.w.x * 0.74).min(size.x - 2.0);
        let (mut l, mut r) = ((cx - a).max(1.0), (cx + a).min(size.x - 1.0));
        if r - l < least {
            if cx < size.x / 2.0 {
                r = l + least
            } else {
                l = r - least
            }
        }
        (l, r) = (l.max(1.0), r.min(size.x - 1.0));
        (cx, a) = ((l + r) / 2.0, (r - l) / 2.0);
        b = b.min(round);
        let wall = |x: f32| {
            let far = (x - 1.0).min(size.x - 1.0 - x);
            if far >= round {
                round
            } else {
                (round * round - (round - far).powi(2)).max(0.0).sqrt()
            }
        };
        let egg = (e.abs() * 2.3 + tail * 0.75).clamp(0.0, 1.0);
        let r = a.min(b).max(0.01);
        let edge = std::array::from_fn(|i| {
            let u = -(std::f32::consts::PI * i as f32 / (POINTS - 1) as f32).cos();
            let far = (1.0 - u.abs()) * a;
            let cap = if far >= r {
                b
            } else {
                (r * r - (r - far).powi(2)).max(0.0).sqrt() * b / r
            };
            let back = ((1.0 - u * dir) / 2.0).clamp(0.0, 1.0);
            let thin = 1.0 - 0.44 * tail * back.powf(1.15);
            let oval = b * 1.02 * (1.0 - u * u).max(0.0).powf(0.4 + 0.12 * tail * back) * thin;
            let x = cx + u * a;
            (x, (cap + (oval - cap) * egg).min(wall(x)))
        });
        Body {
            edge,
            y: size.y / 2.0,
            cx,
            a,
            b,
            t,
            up,
        }
    }
}

/// How many places along a drop its height is taken at.
const POINTS: usize = 49;

/// The shape of a drop, as high above its middle line as below it.
struct Body {
    /// From left to right, how far from the left of the track and how far
    /// from the middle line.
    edge: [(f32, f32); POINTS],
    /// The middle line.
    y: f32,
    cx: f32,
    a: f32,
    b: f32,
    t: f32,
    up: f32,
}

impl Body {
    /// How far it reaches from its middle line at `x`; less than nothing
    /// next to it.
    fn half_at(&self, x: f32) -> f32 {
        let i = self.edge.partition_point(|p| p.0 <= x);
        if i == 0 || i == POINTS {
            return -1.0;
        }
        let ((x0, h0), (x1, h1)) = (self.edge[i - 1], self.edge[i]);
        h0 + (h1 - h0) * (x - x0) / (x1 - x0).max(1e-6)
    }

    /// Its edge moved out by `by`, along the edge's own direction.
    fn moved(&self, by: f32) -> [(f32, f32); POINTS] {
        let e = &self.edge;
        std::array::from_fn(|i| {
            // The edge goes on below the middle line at both ends.
            let (x0, h0) = if i == 0 { (e[1].0, -e[1].1) } else { e[i - 1] };
            let (x1, h1) = if i == POINTS - 1 {
                (e[i - 1].0, -e[i - 1].1)
            } else {
                e[i + 1]
            };
            let out = vec2(h0 - h1, x1 - x0);
            let out = if out == Vec2::ZERO {
                vec2(0.0, 1.0)
            } else {
                out.normalized()
            };
            (e[i].0 + out.x * by, (e[i].1 + out.y * by).max(0.0))
        })
    }

    /// The water: `colors` from top to bottom, the light in it, and `clear`
    /// the part it loses of its colors when it is lifted. A mesh gets no soft
    /// edge from egui, so the outermost pixel fades out here. The higher the
    /// drop, the more bands its colors are drawn in.
    fn mesh(
        &self,
        origin: Pos2,
        pixel: f32,
        [top, mid, bottom]: [Color32; 3],
        glow: Color32,
        clear: f32,
    ) -> Shape {
        let up = self.up.clamp(0.0, 1.0);
        let high = self.edge.iter().map(|p| p.1).fold(0.01, f32::max);
        let light = pos2(self.cx + self.t * self.a * 0.34, self.b * 0.62);
        let reach = vec2(self.a * (0.72 + 0.1 * up), self.b * 0.42).max(Vec2::splat(0.01));
        let color = |x: f32, y: f32| {
            let part = ((y / high + 1.0) / 2.0).clamp(0.0, 1.0);
            let body = if part < 0.55 {
                top.lerp_to_gamma(mid, part / 0.55)
            } else {
                mid.lerp_to_gamma(bottom, (part - 0.55) / 0.45)
            };
            let body = body.gamma_multiply(1.0 - clear * up);
            let far = ((pos2(x, y) - light) / reach).length_sq();
            if far >= 1.0 {
                return body;
            }
            body.blend(glow.gamma_multiply((1.0 - far.sqrt()) * (0.7 + 0.3 * up)))
        };
        let mut inner = self.moved(-pixel / 2.0);
        let outer = self.moved(pixel / 2.0);
        let (first, last) = (inner[0].0, inner[POINTS - 1].0);
        for p in &mut inner {
            p.0 = p.0.max(first).min(last.max(first));
        }
        let bands = (high * 0.7).clamp(8.0, 14.0) as usize;
        let mut mesh = Mesh::default();
        mesh.reserve_vertices(POINTS * (bands + 3));
        mesh.reserve_triangles((POINTS - 1) * (bands + 2) * 2);
        let zero = origin + vec2(0.0, self.y);
        for ((x, h), (ox, oh)) in inner.into_iter().zip(outer) {
            mesh.colored_vertex(zero + vec2(ox, -oh), Color32::TRANSPARENT);
            for band in 0..=bands {
                let y = h * (2.0 * band as f32 / bands as f32 - 1.0);
                mesh.colored_vertex(zero + vec2(x, y), color(x, y));
            }
            mesh.colored_vertex(zero + vec2(ox, oh), Color32::TRANSPARENT);
        }
        weave(&mut mesh, POINTS, bands + 3, false);
        Shape::mesh(mesh)
    }

    /// The soft shadow of the knob, on its `track` only.
    fn shade(&self, track: Rect, color: Color32) -> Shape {
        /// How far from the edge, and how much of the color is there: a line
        /// 4 wide, blurred by 1.6.
        const FADE: [(f32, f32); 6] = [
            (-2.0, 0.49),
            (0.0, 0.79),
            (1.0, 0.7),
            (2.0, 0.49),
            (3.5, 0.17),
            (5.5, 0.0),
        ];
        const LOWER: f32 = 1.5;
        let (width, round) = (track.width(), track.height() / 2.0);
        let mut mesh = Mesh::default();
        for side in [-1.0, 1.0] {
            let mut part = Mesh::default();
            let rings = FADE.map(|(by, much)| (self.moved(by), color.gamma_multiply(much)));
            for i in 0..POINTS {
                for (ring, color) in &rings {
                    let x = ring[i].0.clamp(0.0, width);
                    let far = (round - x.min(width - x)).max(0.0);
                    let most = (round * round - far * far).max(0.0).sqrt();
                    let y = (ring[i].1 * side + LOWER).clamp(-most, most);
                    part.colored_vertex(track.min + vec2(x, self.y + y), *color);
                }
            }
            weave(&mut part, POINTS, FADE.len(), false);
            mesh.append(part);
        }
        Shape::mesh(mesh)
    }
}

/// Joins `lines` of `each` vertices to a surface, the last line to the first
/// one with `closed`.
fn weave(mesh: &mut Mesh, lines: usize, each: usize, closed: bool) {
    mesh.reserve_triangles(2 * lines * each);
    let (lines, each) = (lines as u32, each as u32);
    for i in 0..if closed { lines } else { lines - 1 } {
        let (a, b) = (i * each, (i + 1) % lines * each);
        for j in 0..each - 1 {
            mesh.add_triangle(a + j, b + j, a + j + 1);
            mesh.add_triangle(b + j, a + j + 1, b + j + 1);
        }
    }
}

/// The part of a text to draw: what is `inside` a drop as high as `half` at
/// each x around `middle`, or what is not.
#[derive(Clone, Copy)]
struct Cut<'a> {
    half: &'a dyn Fn(f32) -> f32,
    middle: f32,
    /// Half the width of the edge it fades over.
    soft: f32,
    inside: bool,
}

/// `galley` at `at` in `color`, grown by `about` its place, and cut.
fn through(
    ui: &Ui,
    galley: &Arc<Galley>,
    at: Pos2,
    color: Color32,
    (about, scale): (Pos2, f32),
    cut: Option<Cut<'_>>,
) -> Shape {
    // Where egui puts the text it is given.
    let at = egui::emath::GuiRounding::round_to_pixels(at, ui.ctx().pixels_per_point());
    let mut shown = Galley::clone(galley);
    let mut bounds = Rect::NOTHING;
    for placed in &mut shown.rows {
        let from = at + placed.pos.to_vec2();
        let row = Arc::make_mut(&mut placed.row);
        let letters = std::mem::take(&mut row.visuals.mesh);
        let mut mesh = Mesh::default();
        // Each letter is a rectangle: left top, right top, left bottom,
        // right bottom.
        for letter in letters.vertices.as_chunks::<4>().0 {
            let grow = |p: Pos2| about + (from + p.to_vec2() - about) * scale;
            let place = Rect::from_min_max(grow(letter[0].pos), grow(letter[3].pos));
            let uv = Rect::from_min_max(letter[0].uv, letter[3].uv);
            match &cut {
                None => mesh.add_rect_with_uv(place, uv, color),
                Some(cut) => cut_letter(&mut mesh, place, uv, color, cut),
            }
        }
        mesh.translate(-from.to_vec2());
        row.visuals.mesh_bounds = mesh.calc_bounds();
        row.visuals.glyph_vertex_range = 0..0;
        bounds = bounds.union(row.visuals.mesh_bounds.translate(placed.pos.to_vec2()));
        row.visuals.mesh = mesh;
    }
    shown.mesh_bounds = bounds;
    shown.num_vertices = shown
        .rows
        .iter()
        .map(|r| r.visuals.mesh.vertices.len())
        .sum();
    shown.num_indices = shown
        .rows
        .iter()
        .map(|r| r.visuals.mesh.indices.len())
        .sum();
    egui::epaint::TextShape::new(at, Arc::new(shown), color).into()
}

/// Adds the part of a letter at `place` that `cut` leaves, in columns narrow
/// enough to follow the drop's edge.
fn cut_letter(mesh: &mut Mesh, place: Rect, uv: Rect, color: Color32, cut: &Cut<'_>) {
    const COLUMN: f32 = 1.0;
    if !place.is_positive() {
        return;
    }
    let seen = |half: f32, y: f32| {
        let deep = (half + cut.soft - (y - cut.middle).abs()) / (2.0 * cut.soft);
        let deep = if half < 0.0 {
            0.0
        } else {
            deep.clamp(0.0, 1.0)
        };
        if cut.inside { deep } else { 1.0 - deep }
    };
    let columns = (place.width() / COLUMN).ceil().max(1.0) as usize;
    let x_at = |i: usize| place.left() + place.width() * i as f32 / columns as f32;
    let halves: Vec<f32> = (0..=columns).map(|i| (cut.half)(x_at(i))).collect();
    // All of it on one side of the edge.
    let far = (place.top() - cut.middle)
        .abs()
        .max((place.bottom() - cut.middle).abs());
    let within = halves.iter().all(|h| *h >= far + cut.soft);
    if within || halves.iter().all(|h| *h < 0.0) {
        if within == cut.inside {
            mesh.add_rect_with_uv(place, uv, color);
        }
        return;
    }
    let start = mesh.vertices.len() as u32;
    for (i, half) in halves.iter().enumerate() {
        let x = x_at(i);
        let h = half.max(0.0);
        let levels = [
            place.top(),
            cut.middle - h - cut.soft,
            cut.middle - (h - cut.soft).max(0.0),
            cut.middle + (h - cut.soft).max(0.0),
            cut.middle + h + cut.soft,
            place.bottom(),
        ];
        for y in levels {
            let y = y.clamp(place.top(), place.bottom());
            let part = (pos2(x, y) - place.min) / place.size();
            mesh.vertices.push(egui::epaint::Vertex {
                pos: pos2(x, y),
                uv: uv.min + part * uv.size(),
                color: color.gamma_multiply(seen(*half, y)),
            });
        }
    }
    for i in 0..columns as u32 {
        for j in 0..5 {
            let (a, b) = (start + i * 6 + j, start + (i + 1) * 6 + j);
            mesh.add_triangle(a, b, a + 1);
            mesh.add_triangle(b, a + 1, b + 1);
        }
    }
}

/// `color` with `by` of its light.
fn lit(color: Color32, by: f32) -> Color32 {
    let of = |c: u8| (f32::from(c) * by).round().min(255.0) as u8;
    Color32::from_rgb(of(color.r()), of(color.g()), of(color.b()))
}

/// The edge of `rect` with round corners, and the way out of it at each
/// place.
fn outline(rect: Rect, radius: f32) -> Vec<(Pos2, Vec2)> {
    const STEPS: usize = 12;
    let r = radius
        .min(rect.width() / 2.0)
        .min(rect.height() / 2.0)
        .max(0.0);
    let inner = rect.shrink(r);
    let corners = [
        inner.right_top(),
        inner.right_bottom(),
        inner.left_bottom(),
        inner.left_top(),
    ];
    let point = |corner: usize, step: usize| {
        let turn = corner as f32 - 1.0 + step as f32 / STEPS as f32;
        let out = Vec2::angled(turn * std::f32::consts::FRAC_PI_2);
        (corners[corner] + r * out, out)
    };
    (0..4)
        .flat_map(|c| (0..=STEPS).map(move |s| (c, s)))
        .map(|(c, s)| point(c, s))
        .collect()
}

/// `rect` with round corners in the first color at its top fading to the
/// second one. egui fills a shape with one color only.
fn gradient(rect: Rect, radius: f32, (top, bottom): (Color32, Color32), pixel: f32) -> Shape {
    let color =
        |y: f32| top.lerp_to_gamma(bottom, ((y - rect.top()) / rect.height()).clamp(0.0, 1.0));
    let edge = outline(rect, radius);
    let count = edge.len();
    let mut mesh = Mesh::default();
    for (p, out) in edge {
        let inner = p - out * pixel / 2.0;
        mesh.colored_vertex(inner, color(inner.y));
        mesh.colored_vertex(p + out * pixel / 2.0, Color32::TRANSPARENT);
    }
    weave(&mut mesh, count, 2, true);
    let center = mesh.vertices.len() as u32;
    mesh.colored_vertex(rect.center(), color(rect.center().y));
    for i in 0..count as u32 {
        mesh.add_triangle(center, 2 * i, 2 * ((i + 1) % count as u32));
    }
    Shape::mesh(mesh)
}

/// The shadow of `rect`, `lower` than it and blurred by `blur`, only around
/// it: egui's own shadow would show through what is see-through.
fn shadow(rect: Rect, radius: f32, lower: f32, blur: f32, color: Color32) -> Shape {
    const RINGS: usize = 8;
    let reach = blur + lower;
    let ways = std::array::from_fn::<f32, RINGS, _>(|i| reach * i as f32 / (RINGS - 1) as f32);
    halo(rect, radius, &ways, |p| {
        let far = distance(p - vec2(0.0, lower), rect, radius);
        // It ends where its last ring is.
        let end = 1.0 - (distance(p, rect, radius) / reach).clamp(0.0, 1.0).powi(4);
        color.gamma_multiply(under(-far / (blur / 2.0)) * end)
    })
}

/// The shadow the edge of `rect` throws into it.
fn inner_shadow(rect: Rect, radius: f32, lower: f32, blur: f32, color: Color32) -> Shape {
    halo(rect, radius, &[0.0, -1.0, -2.0, -3.0, -4.5], |p| {
        let far = distance(p - vec2(0.0, lower), rect, radius);
        let end = if distance(p, rect, radius) < -4.0 {
            0.0
        } else {
            1.0
        };
        color.gamma_multiply(under(far / (blur / 2.0)) * end)
    })
}

/// Rings around `rect`, so far `ways` out of its edge.
fn halo(rect: Rect, radius: f32, ways: &[f32], color: impl Fn(Pos2) -> Color32) -> Shape {
    let edge = outline(rect, radius);
    let mut mesh = Mesh::default();
    for (p, out) in &edge {
        for way in ways {
            let at = *p + *out * *way;
            mesh.colored_vertex(at, color(at));
        }
    }
    weave(&mut mesh, edge.len(), ways.len(), true);
    Shape::mesh(mesh)
}

/// How far `p` is outside of `rect` with round corners.
fn distance(p: Pos2, rect: Rect, radius: f32) -> f32 {
    let r = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let q = (p - rect.center()).abs() - (rect.size() / 2.0 - Vec2::splat(r));
    q.max(Vec2::ZERO).length() + q.x.max(q.y).min(0.0) - r
}

/// The part of a normal distribution under `z`.
fn under(z: f32) -> f32 {
    1.0 / (1.0 + (-1.6 * z - 0.07 * z * z * z).exp())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DT: f32 = 1.0 / 60.0;

    /// Lets `water` run to `place` until it is still, `each` step looked at.
    /// How many steps that took.
    fn settle(
        water: &mut Water,
        place: (f32, f32),
        track: Vec2,
        how: &How,
        dt: f32,
        mut each: impl FnMut(&Body),
    ) -> usize {
        for i in 1..2000 {
            let moves = water.step(place, track.x, how, dt);
            each(&water.body(track, how));
            if !moves {
                return i;
            }
        }
        panic!("it never comes to rest");
    }

    /// Whether all of `body` is in the round track of `size`.
    fn assert_within(body: &Body, size: Vec2) {
        let round = size.y / 2.0;
        for &(x, half) in &body.edge {
            assert!((0.0..=size.x).contains(&x), "{x} of {size}");
            let far = (round - x.min(size.x - x)).max(0.0);
            let most = (round * round - far * far).max(0.0).sqrt();
            assert!(half <= most + 0.01, "{half} high at {x} of {size}");
        }
    }

    #[test]
    fn a_drop_on_its_way_stays_on_its_track_and_comes_to_rest_where_it_should() {
        let choice = vec2(220.0, CONTROL_HEIGHT);
        let tabs = vec2(600.0, TABS_HEIGHT);
        for (how, track, from, to) in [
            (&KNOB, SWITCH, knob_place(false), knob_place(true)),
            (&KNOB, SWITCH, knob_place(true), knob_place(false)),
            (&CHOICE, choice, (3.0, 60.0), (150.0, 217.0)),
            (&CHOICE, choice, (150.0, 217.0), (3.0, 60.0)),
            (&TAB, tabs, (4.0, 94.0), (506.0, 596.0)),
            (&TAB, tabs, (506.0, 596.0), (4.0, 94.0)),
        ] {
            for dt in [0.001, DT, 0.032] {
                let mut water = Water::at(from);
                let steps = settle(&mut water, to, track, how, dt, |body| {
                    assert_within(body, track)
                });
                assert!(steps as f32 * dt < 2.0, "{steps} steps of {dt}");
                assert!(water.still());
                assert_eq!((water.p.x, water.p.v), (middle(to), 0.0));
                assert_eq!(water.w.x, to.1 - to.0);
            }
        }
    }

    #[test]
    fn a_drop_pulled_past_the_end_of_its_track_does_not_leave_it() {
        for (how, track, place) in [
            (&KNOB, SWITCH, knob_place(true)),
            (&CHOICE, vec2(220.0, CONTROL_HEIGHT), (3.0, 60.0)),
            (&TAB, vec2(600.0, TABS_HEIGHT), (4.0, 94.0)),
        ] {
            for x in [-400.0, 1000.0] {
                let mut water = Water::at(place);
                let hand = Hand {
                    x,
                    y: 0.0,
                    start: 0.0,
                    off: 0.0,
                    own: true,
                    drag: true,
                };
                water.hand = Some(hand);
                for _ in 0..200 {
                    water.step(place, track.x, how, DT);
                    assert_within(&water.body(track, how), track);
                }
                water.hand = None;
                settle(&mut water, place, track, how, DT, |body| {
                    assert_within(body, track)
                });
            }
        }
    }

    #[test]
    fn a_drop_held_without_moving_asks_for_no_more_frames() {
        let place = (4.0, 90.0);
        let mut water = Water::at(place);
        water.hand = Some(Hand {
            x: 40.0,
            y: 0.0,
            start: 40.0,
            off: 0.0,
            own: true,
            drag: false,
        });
        assert!((0..200).any(|_| !water.step(place, 600.0, &TAB, DT)));
        assert!(water.up.x > 0.9, "it stays lifted");
    }

    #[test]
    fn a_speeding_drop_is_longer_and_thinner_behind() {
        let (track, to) = (vec2(600.0, TABS_HEIGHT), (450.0, 540.0));
        let mut water = Water::at((4.0, 94.0));
        let (mut longest, mut behind, mut ahead) = (0.0_f32, 0.0, 0.0);
        settle(&mut water, to, track, &TAB, DT, |body| {
            if body.a > longest {
                longest = body.a;
                behind = body.half_at(body.cx - body.a * 0.8);
                ahead = body.half_at(body.cx + body.a * 0.8);
            }
        });
        assert!(longest > 45.0 * 1.3, "{longest}");
        assert!(behind < ahead * 0.8, "{behind} behind, {ahead} ahead");
    }

    #[test]
    fn only_the_longest_words_are_cut() {
        assert_eq!(longest(&[10.0, 20.0], 40.0), f32::INFINITY);
        assert_eq!(longest(&[10.0, 60.0, 80.0], 90.0), 40.0);
    }

    /// The window the controls are tried in.
    struct Page {
        ctx: egui::Context,
        tab: usize,
        choice: usize,
        on: bool,
        clicks: usize,
        enabled: bool,
        labels: Vec<&'static str>,
        width: f32,
        time: f64,
        changed: usize,
        /// Of the tabs, the choice, the switch and the button.
        rects: [Rect; 4],
    }

    const KO: [&str; 6] = ["연결", "화면", "커서 전환", "파일", "프로그램", "업데이트"];

    impl Page {
        fn new() -> Page {
            let mut page = Page {
                ctx: egui::Context::default(),
                tab: 0,
                choice: 0,
                on: false,
                clicks: 0,
                enabled: true,
                labels: KO.to_vec(),
                width: 680.0,
                time: 0.0,
                changed: 0,
                rects: [Rect::NOTHING; 4],
            };
            page.rest();
            page
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
            self.time += f64::from(DT);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(self.width, 400.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let ctx = self.ctx.clone();
            let mut out = ctx.run_ui(input, |ui| {
                if !self.enabled {
                    ui.disable();
                }
                let all: Vec<_> = self
                    .labels
                    .iter()
                    .map(|label| Tab { label, dot: None })
                    .collect();
                let tabs = tabs(ui, Id::unique("tabs"), &all, &mut self.tab);
                let labels = ["Server", "Client"];
                let choice = segmented(ui, Id::unique("role"), &labels, &mut self.choice);
                let switch = switch(ui, &mut self.on, "Start at login");
                let button = button(ui, "Install", true);
                self.clicks += usize::from(button.clicked());
                self.changed += [&tabs, &choice, &switch]
                    .into_iter()
                    .filter(|r| r.changed())
                    .count();
                self.rects = [tabs.rect, choice.rect, switch.rect, button.rect];
            });
            out.textures_delta.clear();
            out
        }

        /// Whether egui is to draw again right away.
        fn goes_on(out: &egui::FullOutput) -> bool {
            out.viewport_output
                .values()
                .any(|v| v.repaint_delay.is_zero())
        }

        /// Frames until none is asked for.
        fn rest(&mut self) -> usize {
            for i in 0..300 {
                let out = self.frame(vec![]);
                if !Page::goes_on(&out) {
                    return i;
                }
            }
            panic!("it is drawn without end");
        }

        fn pointer(&mut self, at: Pos2, pressed: bool) {
            let button = egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            self.frame(vec![egui::Event::PointerMoved(at), button]);
        }

        fn click(&mut self, at: Pos2) {
            self.frame(vec![egui::Event::PointerMoved(at)]);
            self.pointer(at, true);
            self.pointer(at, false);
            self.rest();
        }

        fn drag(&mut self, from: Pos2, to: Pos2) {
            self.frame(vec![egui::Event::PointerMoved(from)]);
            self.pointer(from, true);
            for i in 1..=20 {
                self.frame(vec![egui::Event::PointerMoved(
                    from.lerp(to, i as f32 / 20.0),
                )]);
            }
            for _ in 0..60 {
                self.frame(vec![]);
            }
            self.pointer(to, false);
            self.rest();
        }

        fn key(&mut self, key: Key) {
            for pressed in [true, false] {
                self.frame(vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }]);
            }
            self.rest();
        }

        fn at(&self, which: usize, part: f32) -> Pos2 {
            let rect = self.rects[which];
            pos2(rect.left() + rect.width() * part, rect.center().y)
        }

        fn focus(&self) -> Option<Id> {
            self.ctx.memory(|m| m.focused())
        }
    }

    #[test]
    fn a_press_chooses_and_the_drop_then_comes_to_rest() {
        let mut page = Page::new();
        page.click(page.at(0, 0.99));
        page.click(page.at(1, 0.8));
        page.click(page.at(2, 0.5));
        page.click(page.at(3, 0.5));
        assert_eq!(
            (page.tab, page.choice, page.on, page.clicks),
            (5, 1, true, 1)
        );
        assert_eq!(page.changed, 3);
        assert_eq!(page.rest(), 0, "nothing moves any more");
        page.click(page.at(2, 0.5));
        assert!(!page.on);
    }

    #[test]
    fn a_drag_takes_the_drop_to_the_nearest_choice() {
        let mut page = Page::new();
        page.drag(page.at(0, 0.05), page.at(0, 0.95));
        page.drag(page.at(1, 0.2), page.at(1, 3.0));
        assert_eq!((page.tab, page.choice), (5, 1));
        page.drag(page.at(2, 0.3), page.at(2, 2.0));
        assert!(page.on);
        page.drag(page.at(2, 0.7), page.at(2, 0.9));
        assert!(page.on, "dragged to the side it is on");
        page.drag(page.at(2, 0.7), page.at(2, 0.1));
        assert!(!page.on);
        // Only the drop itself can be dragged.
        page.drag(page.at(0, 0.05), page.at(0, 0.6));
        assert_eq!(page.tab, 5 - 2);
    }

    #[test]
    fn the_keyboard_goes_through_the_controls_and_the_arrows_through_a_strip() {
        let mut page = Page::new();
        page.key(Key::Tab);
        assert_eq!(page.focus(), Some(Id::unique("tabs").with(0usize)));
        page.key(Key::ArrowRight);
        page.key(Key::ArrowRight);
        assert_eq!(page.tab, 2);
        assert_eq!(page.focus(), Some(Id::unique("tabs").with(2usize)));
        page.key(Key::End);
        page.key(Key::ArrowRight);
        assert_eq!(page.tab, 0);
        page.key(Key::ArrowLeft);
        assert_eq!(page.tab, 5);
        // One stop for all the tabs, then the choice, the switch, the button.
        page.key(Key::Tab);
        page.key(Key::ArrowRight);
        assert_eq!((page.tab, page.choice), (5, 1));
        page.key(Key::Tab);
        page.key(Key::Space);
        assert!(page.on);
        page.key(Key::Enter);
        assert!(!page.on);
        page.key(Key::Tab);
        page.key(Key::Enter);
        assert_eq!(page.clicks, 1);
    }

    #[test]
    fn what_is_disabled_does_nothing() {
        let mut page = Page::new();
        page.enabled = false;
        page.rest();
        for (which, part) in [(0, 0.99), (1, 0.8), (2, 0.5), (3, 0.5)] {
            page.click(page.at(which, part));
        }
        page.drag(page.at(0, 0.05), page.at(0, 0.95));
        page.key(Key::Tab);
        page.key(Key::ArrowRight);
        assert_eq!(
            (page.tab, page.choice, page.on, page.clicks),
            (0, 0, false, 0)
        );
        assert_eq!(page.changed, 0);
    }

    #[test]
    fn without_animations_the_drop_is_there_at_once() {
        let mut page = Page::new();
        page.ctx.all_styles_mut(|s| s.animation_time = 0.0);
        page.rest();
        page.tab = 4;
        page.on = true;
        assert!(!Page::goes_on(&page.frame(vec![])));
    }

    #[test]
    fn a_drop_that_was_out_of_sight_does_not_travel() {
        let place = (10.0, 50.0);
        let page = Page::new();
        let id = Id::unique("tabs");
        let first = page.ctx.data(|d| d.get_temp::<Water>(id)).unwrap();
        for _ in 0..3 {
            page.ctx
                .run_ui(egui::RawInput::default(), |_| {})
                .textures_delta
                .clear();
        }
        let mut now = first;
        page.ctx
            .run_ui(egui::RawInput::default(), |ui| {
                now = Water::of(ui, id, place)
            })
            .textures_delta
            .clear();
        assert_ne!(first.p.x, 30.0);
        assert_eq!(now.p.x, 30.0);
    }

    #[test]
    fn long_words_fit_into_a_narrow_window() {
        let page = Page::new();
        let german = [
            "Verbindung",
            "Bildschirme",
            "Cursorwechsel",
            "Dateien",
            "Programm",
            "Aktualisierung",
        ];
        let french = [
            "Connexion",
            "Écrans",
            "Passage du curseur",
            "Fichiers",
            "Programme",
            "Mises à jour",
        ];
        let ctx = page.ctx.clone();
        for names in [german, french, KO] {
            for width in [512.0, 712.0] {
                ctx.run_ui(egui::RawInput::default(), |ui| {
                    for font in ui.style_mut().text_styles.values_mut() {
                        font.size = 15.0;
                    }
                    let room = width - 2.0 * TAB.inset;
                    let words = Words::fit(ui, names.into_iter(), room, 0.0);
                    assert!(
                        words.galleys.iter().all(|g| !g.elided),
                        "{names:?} in {width}"
                    );
                    let end = words.boxes.last().unwrap().1;
                    assert!((end - room).abs() < 0.1, "{end} of {room}");
                    for (word, at) in words.galleys.iter().zip(&words.boxes) {
                        assert!(at.1 - at.0 >= word.size().x + 2.0 * LEAST_PAD - 0.1);
                    }
                    // And with no room at all they are cut, not drawn over
                    // each other.
                    let words = Words::fit(ui, names.into_iter(), 100.0, 0.0);
                    assert!(words.galleys.iter().any(|g| g.elided));
                    assert!(words.boxes.last().unwrap().1 <= 101.0);
                })
                .textures_delta
                .clear();
            }
        }
    }

    #[test]
    fn a_letter_is_drawn_once_where_the_edge_of_the_drop_goes_through_it() {
        let place = Rect::from_min_size(pos2(10.0, 0.0), vec2(8.0, 20.0));
        let uv = Rect::from_min_size(pos2(100.0, 50.0), vec2(8.0, 20.0));
        let half = |x: f32| if x < 14.0 { -1.0 } else { (x - 14.0) * 2.0 };
        let area = |inside: bool| {
            let mut mesh = Mesh::default();
            let cut = Cut {
                half: &half,
                middle: 10.0,
                soft: 0.5,
                inside,
            };
            cut_letter(&mut mesh, place, uv, Color32::WHITE, &cut);
            let seen = |t: [u32; 3]| {
                let [a, b, c] = t.map(|i| mesh.vertices[i as usize]);
                let (u, v) = (b.pos - a.pos, c.pos - a.pos);
                let alpha = [a, b, c]
                    .iter()
                    .map(|v| f32::from(v.color.a()))
                    .sum::<f32>()
                    / 765.0;
                (u.x * v.y - u.y * v.x).abs() / 2.0 * alpha
            };
            for v in &mesh.vertices {
                assert!(place.expand(0.01).contains(v.pos));
                assert!(
                    (v.uv - v.pos - vec2(90.0, 50.0)).length() < 0.01,
                    "not stretched"
                );
            }
            mesh.triangles().map(seen).sum::<f32>()
        };
        let (within, without) = (area(true), area(false));
        assert!(within > 10.0 && without > 100.0, "{within} {without}");
        assert!(
            (within + without - 160.0).abs() < 1.0,
            "{within} + {without}"
        );
    }

    #[test]
    fn a_screen_reader_hears_the_choice_and_what_a_dot_means() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let (mut tab, mut on) = (1, true);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let all = [
                Tab {
                    label: "Connection",
                    dot: None,
                },
                Tab {
                    label: "Updates",
                    dot: Some("New version"),
                },
            ];
            tabs(ui, Id::unique("tabs"), &all, &mut tab);
            switch(ui, &mut on, "Start at login");
        });
        out.textures_delta.clear();
        let nodes = out.platform_output.accesskit_update.unwrap().nodes;
        let named = |name: &str| {
            &nodes
                .iter()
                .find(|(_, n)| n.label() == Some(name))
                .expect("it is there")
                .1
        };
        assert_eq!(named("Updates").role(), Role::Tab);
        assert_eq!(named("Updates").is_selected(), Some(true));
        assert_eq!(named("Updates").description(), Some("New version"));
        assert_eq!(named("Connection").is_selected(), Some(false));
        assert_eq!(named("Connection").description(), None);
        assert_eq!(named("Start at login").role(), Role::Switch);
    }
}

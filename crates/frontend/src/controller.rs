//! A virtual DualShock 2 in its own window, plus the keyboard mapping.
//!
//! The layout (button hit regions, sticks, highlight colours and keys)
//! follows the CodeDesigner joker page's controller, defined in a
//! 1000×750 reference space and drawn here at half size with simple
//! shapes. Mouse: hold a button to press it, drag a stick to move it,
//! right-click a stick for L3/R3.

use minifb::{Key, MouseButton, MouseMode, Window, WindowOptions};
use ps2_sio2::{Button, STICK_CENTER};

use crate::input::{Buttons, STICKS_CENTERED, Sticks, bit};

/// Reference coordinates are scaled by this to window pixels.
const SCALE: f32 = 0.5;
const WIDTH: usize = 500;
const HEIGHT: usize = 375;

const BACKGROUND: u32 = 0x1e1e1e;
const BODY: u32 = 0x3c3c3c;
const BUTTON: u32 = 0x252526;
const OUTLINE: u32 = 0x6e6e6e;
const PRESSED_SYMBOL: u32 = 0xffffff;

/// Keyboard shortcuts (the joker page's set).
const KEYS: [(Key, Button); 16] = [
    (Key::Up, Button::Up),
    (Key::Down, Button::Down),
    (Key::Left, Button::Left),
    (Key::Right, Button::Right),
    (Key::W, Button::Triangle),
    (Key::A, Button::Square),
    (Key::D, Button::Circle),
    (Key::S, Button::Cross),
    (Key::Q, Button::L1),
    (Key::Key1, Button::L2),
    (Key::E, Button::R1),
    (Key::Key3, Button::R2),
    (Key::Z, Button::L3),
    (Key::C, Button::R3),
    (Key::Enter, Button::Start),
    (Key::RightShift, Button::Select),
];

/// Keys listed in the controller window's title.
pub(crate) const KEY_HELP: &str = "arrows, W/A/S/D = triangle/square/cross/circle, Q/E/1/3 = L1/R1/L2/R2, Z/C = L3/R3, \
     Enter = Start, Right Shift = Select";

/// Buttons held on the keyboard while `window` has focus.
pub(crate) fn keyboard_buttons(window: &Window) -> Buttons {
    KEYS.iter().filter(|(key, _)| window.is_key_down(*key)).fold(0, |set, (_, b)| set | bit(*b))
}

#[derive(Debug, Clone, Copy)]
enum Shape {
    Rect { x: f32, y: f32, w: f32, h: f32 },
    Circle { x: f32, y: f32, r: f32 },
}

impl Shape {
    fn contains(self, px: f32, py: f32) -> bool {
        match self {
            Shape::Rect { x, y, w, h } => px >= x && px < x + w && py >= y && py < y + h,
            Shape::Circle { x, y, r } => (px - x).powi(2) + (py - y).powi(2) <= r * r,
        }
    }
}

const fn rect(x: f32, y: f32, w: f32, h: f32) -> Shape {
    Shape::Rect { x, y, w, h }
}

const fn circle(x: f32, y: f32, r: f32) -> Shape {
    Shape::Circle { x, y, r }
}

/// Button hit regions and highlight colours (no PS button: it is not part
/// of the pad word).
const LAYOUT: [(Button, Shape, u32); 14] = [
    (Button::L2, rect(186.0, 84.0, 104.0, 36.0), 0x569cd6),
    (Button::L1, rect(178.0, 120.0, 127.0, 52.0), 0x569cd6),
    (Button::R2, rect(709.0, 84.0, 104.0, 36.0), 0x569cd6),
    (Button::R1, rect(695.0, 120.0, 127.0, 52.0), 0x569cd6),
    (Button::Up, rect(204.0, 198.0, 60.0, 70.0), 0xdcdcaa),
    (Button::Down, rect(204.0, 314.0, 60.0, 70.0), 0xdcdcaa),
    (Button::Left, rect(148.0, 254.0, 70.0, 56.0), 0xdcdcaa),
    (Button::Right, rect(250.0, 254.0, 70.0, 56.0), 0xdcdcaa),
    (Button::Select, rect(388.0, 252.0, 36.0, 30.0), 0x9cdcfe),
    (Button::Start, rect(546.0, 252.0, 40.0, 38.0), 0x9cdcfe),
    (Button::Triangle, circle(760.0, 207.0, 40.0), 0x4ec9b0),
    (Button::Square, circle(680.0, 290.0, 40.0), 0xc586c0),
    (Button::Circle, circle(840.0, 290.0, 40.0), 0xf48771),
    (Button::Cross, circle(760.0, 373.0, 40.0), 0x569cd6),
];

struct Stick {
    x: f32,
    y: f32,
    hit_r: f32,
    max_offset: f32,
    cap_r: f32,
    press: Button,
}

const STICKS: [Stick; 2] = [
    Stick { x: 363.0, y: 425.0, hit_r: 80.0, max_offset: 32.0, cap_r: 50.0, press: Button::L3 },
    Stick { x: 638.0, y: 425.0, hit_r: 80.0, max_offset: 32.0, cap_r: 50.0, press: Button::R3 },
];
const STICK_GLOW: u32 = 0xc586c0;

/// What the mouse is holding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grab {
    Button(Button),
    Stick(usize),
    StickPress(usize),
}

/// The controller window and its mouse state.
pub(crate) struct Controller {
    window: Window,
    canvas: Canvas,
    grab: Option<Grab>,
    sticks: Sticks,
    /// What was drawn last (buttons shown pressed, sticks), to skip redraws.
    drawn: Option<(Buttons, Sticks)>,
}

impl Controller {
    /// Opens the controller window.
    pub(crate) fn open() -> Result<Self, String> {
        let window = Window::new(
            &format!("ps2 - controller | keys: {KEY_HELP}"),
            WIDTH,
            HEIGHT,
            WindowOptions::default(),
        )
        .map_err(|e| format!("cannot open the controller window: {e}"))?;
        let canvas = Canvas { pixels: vec![BACKGROUND; WIDTH * HEIGHT] };
        Ok(Self { window, canvas, grab: None, sticks: STICKS_CENTERED, drawn: None })
    }

    /// Whether the window is still open.
    pub(crate) fn is_open(&self) -> bool {
        self.window.is_open()
    }

    /// Reads the mouse; returns the buttons held through this window
    /// (mouse and keyboard) and the stick positions.
    pub(crate) fn poll(&mut self) -> (Buttons, Sticks) {
        let left = self.window.get_mouse_down(MouseButton::Left);
        let right = self.window.get_mouse_down(MouseButton::Right);
        let mouse =
            self.window.get_mouse_pos(MouseMode::Discard).map(|(x, y)| (x / SCALE, y / SCALE));

        match (self.grab, mouse) {
            (None, Some((x, y))) if left || right => self.grab = hit(x, y, right),
            (Some(Grab::Stick(n)), Some((x, y))) if left => {
                self.sticks = drag(n, self.sticks, x, y);
            }
            (Some(Grab::Stick(_) | Grab::Button(_)), _) if left => {}
            (Some(Grab::StickPress(_)), _) if right => {}
            (Some(grab), _) => {
                if let Grab::Stick(n) = grab {
                    self.sticks[2 * n..2 * n + 2].fill(STICK_CENTER);
                }
                self.grab = None;
            }
            _ => {}
        }

        let mouse_buttons = match self.grab {
            Some(Grab::Button(button)) => bit(button),
            Some(Grab::StickPress(n)) => bit(STICKS[n].press),
            _ => 0,
        };
        (mouse_buttons | keyboard_buttons(&self.window), self.sticks)
    }

    /// Shows `held` (from every input source) and pumps window events.
    pub(crate) fn show(&mut self, held: Buttons) -> Result<(), String> {
        let state = (held, self.sticks);
        if self.drawn == Some(state) {
            self.window.update();
            return Ok(());
        }
        self.canvas.draw_controller(held, self.sticks);
        self.drawn = Some(state);
        self.window
            .update_with_buffer(&self.canvas.pixels, WIDTH, HEIGHT)
            .map_err(|e| format!("cannot draw the controller window: {e}"))
    }
}

/// What a click at reference point (`x`, `y`) grabs; `right` = right button.
fn hit(x: f32, y: f32, right: bool) -> Option<Grab> {
    let stick =
        STICKS.iter().position(|s| (x - s.x).powi(2) + (y - s.y).powi(2) <= s.hit_r * s.hit_r);
    match (stick, right) {
        (Some(n), true) => Some(Grab::StickPress(n)),
        (Some(n), false) => Some(Grab::Stick(n)),
        (None, true) => None,
        (None, false) => {
            LAYOUT.iter().find(|(_, shape, _)| shape.contains(x, y)).map(|(b, ..)| Grab::Button(*b))
        }
    }
}

/// Stick `n` pulled towards reference point (`x`, `y`), clamped to its range.
fn drag(n: usize, mut sticks: Sticks, x: f32, y: f32) -> Sticks {
    let stick = &STICKS[n];
    let (mut dx, mut dy) = (x - stick.x, y - stick.y);
    let length = dx.hypot(dy);
    if length > stick.max_offset {
        (dx, dy) = (dx * stick.max_offset / length, dy * stick.max_offset / length);
    }
    let axis =
        |d: f32| (f32::from(STICK_CENTER) + d / stick.max_offset * 128.0).clamp(0.0, 255.0) as u8;
    sticks[2 * n] = axis(dx);
    sticks[2 * n + 1] = axis(dy);
    sticks
}

/// A pixel buffer drawn in reference coordinates.
struct Canvas {
    pixels: Vec<u32>,
}

impl Canvas {
    fn draw_controller(&mut self, held: Buttons, sticks: Sticks) {
        self.pixels.fill(BACKGROUND);
        // Body: two grips and the bridge between them.
        for (x, y, r) in [
            (250.0, 270.0, 170.0),
            (750.0, 270.0, 170.0),
            (300.0, 480.0, 150.0),
            (700.0, 480.0, 150.0),
        ] {
            self.fill(circle(x, y, r), BODY);
        }
        self.fill(rect(250.0, 150.0, 500.0, 330.0), BODY);

        for (button, shape, glow) in LAYOUT {
            let pressed = held & bit(button) != 0;
            self.fill(shape, if pressed { glow } else { BUTTON });
            self.outline(shape, OUTLINE);
            let symbol = if pressed { PRESSED_SYMBOL } else { glow };
            self.symbol(button, shape, symbol);
        }

        for (n, stick) in STICKS.iter().enumerate() {
            let pressed = held & bit(stick.press) != 0;
            self.fill(circle(stick.x, stick.y, stick.cap_r + stick.max_offset), BUTTON);
            let offset =
                |v: u8| (f32::from(v) - f32::from(STICK_CENTER)) / 128.0 * stick.max_offset;
            let (cx, cy) = (stick.x + offset(sticks[2 * n]), stick.y + offset(sticks[2 * n + 1]));
            self.fill(circle(cx, cy, stick.cap_r), if pressed { STICK_GLOW } else { OUTLINE });
            self.ring(cx, cy, stick.cap_r * 0.6, 3.0, BODY);
        }
    }

    /// Draws a face button's symbol, or an arrow-less mark for the rest.
    fn symbol(&mut self, button: Button, shape: Shape, color: u32) {
        let Shape::Circle { x, y, r } = shape else { return };
        let s = r * 0.5;
        let width = 5.0;
        match button {
            Button::Triangle => {
                let (top, left, right) = ((x, y - s), (x - s, y + s * 0.75), (x + s, y + s * 0.75));
                self.line(top, left, width, color);
                self.line(left, right, width, color);
                self.line(right, top, width, color);
            }
            Button::Circle => self.ring(x, y, s, width, color),
            Button::Cross => {
                self.line((x - s, y - s), (x + s, y + s), width, color);
                self.line((x - s, y + s), (x + s, y - s), width, color);
            }
            Button::Square => {
                let corners = [(x - s, y - s), (x + s, y - s), (x + s, y + s), (x - s, y + s)];
                for k in 0..4 {
                    self.line(corners[k], corners[(k + 1) % 4], width, color);
                }
            }
            _ => {}
        }
    }

    /// Sets every window pixel whose reference-space centre passes `inside`.
    fn plot(
        &mut self,
        bounds: (f32, f32, f32, f32),
        color: u32,
        inside: impl Fn(f32, f32) -> bool,
    ) {
        let (x0, y0, x1, y1) = bounds;
        let to_px = |v: f32, max: usize| ((v * SCALE).max(0.0) as usize).min(max);
        for py in to_px(y0, HEIGHT)..to_px(y1, HEIGHT).saturating_add(1).min(HEIGHT) {
            for px in to_px(x0, WIDTH)..to_px(x1, WIDTH).saturating_add(1).min(WIDTH) {
                let (rx, ry) = ((px as f32 + 0.5) / SCALE, (py as f32 + 0.5) / SCALE);
                if inside(rx, ry) {
                    self.pixels[py * WIDTH + px] = color;
                }
            }
        }
    }

    fn fill(&mut self, shape: Shape, color: u32) {
        let bounds = match shape {
            Shape::Rect { x, y, w, h } => (x, y, x + w, y + h),
            Shape::Circle { x, y, r } => (x - r, y - r, x + r, y + r),
        };
        self.plot(bounds, color, |px, py| shape.contains(px, py));
    }

    fn outline(&mut self, shape: Shape, color: u32) {
        match shape {
            Shape::Circle { x, y, r } => self.ring(x, y, r, 3.0, color),
            Shape::Rect { x, y, w, h } => {
                let corners = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)];
                for k in 0..4 {
                    self.line(corners[k], corners[(k + 1) % 4], 3.0, color);
                }
            }
        }
    }

    fn ring(&mut self, x: f32, y: f32, r: f32, width: f32, color: u32) {
        let (inner, outer) = (r - width / 2.0, r + width / 2.0);
        self.plot((x - outer, y - outer, x + outer, y + outer), color, |px, py| {
            let d = (px - x).hypot(py - y);
            d >= inner && d <= outer
        });
    }

    fn line(&mut self, (x0, y0): (f32, f32), (x1, y1): (f32, f32), width: f32, color: u32) {
        let half = width / 2.0;
        let (dx, dy) = (x1 - x0, y1 - y0);
        let length_sq = (dx * dx + dy * dy).max(f32::EPSILON);
        let bounds = (x0.min(x1) - half, y0.min(y1) - half, x0.max(x1) + half, y0.max(y1) + half);
        self.plot(bounds, color, |px, py| {
            let t = (((px - x0) * dx + (py - y0) * dy) / length_sq).clamp(0.0, 1.0);
            (px - (x0 + t * dx)).hypot(py - (y0 + t * dy)) <= half
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicks_find_buttons_and_sticks() {
        assert_eq!(hit(760.0, 373.0, false), Some(Grab::Button(Button::Cross)));
        assert_eq!(hit(560.0, 270.0, false), Some(Grab::Button(Button::Start)));
        assert_eq!(hit(230.0, 220.0, false), Some(Grab::Button(Button::Up)));
        assert_eq!(hit(363.0, 425.0, false), Some(Grab::Stick(0)));
        assert_eq!(hit(638.0, 425.0, true), Some(Grab::StickPress(1)));
        assert_eq!(hit(500.0, 50.0, false), None);
        assert_eq!(hit(760.0, 373.0, true), None, "right-click only presses sticks");
    }

    #[test]
    fn dragging_a_stick_clamps_to_its_range() {
        let sticks = drag(0, STICKS_CENTERED, 363.0 + 100.0, 425.0);
        assert_eq!(sticks[0], 0xff, "full right");
        assert_eq!(sticks[1], STICK_CENTER);
        let sticks = drag(1, STICKS_CENTERED, 638.0, 425.0 - 16.0);
        assert_eq!(sticks[2], STICK_CENTER);
        assert_eq!(sticks[3], STICK_CENTER - 64, "half up");
    }

    #[test]
    fn drawing_highlights_pressed_buttons() {
        let mut canvas = Canvas { pixels: vec![0; WIDTH * HEIGHT] };
        let at = |canvas: &Canvas, x: f32, y: f32| {
            canvas.pixels[(y * SCALE) as usize * WIDTH + (x * SCALE) as usize]
        };
        canvas.draw_controller(0, STICKS_CENTERED);
        assert_eq!(at(&canvas, 560.0, 260.0), BUTTON);
        canvas.draw_controller(bit(Button::Start), STICKS_CENTERED);
        assert_eq!(at(&canvas, 560.0, 260.0), 0x9cdcfe);
    }
}

//! A console window showing EE and IOP console text as it arrives.
//!
//! Text is kept as lines tagged with their source (EE `KPUTCHAR` or the
//! IOP console), at most [`MAX_LINES`], and drawn with the 8×8 `font8x8`
//! glyphs doubled vertically (8×16 cells, like a VGA text screen). Long
//! lines wrap to the window width; the window can be resized.
//!
//! Scrolling: mouse wheel, PgUp/PgDn, Home (oldest) and End (follow new
//! output). While at the bottom the view follows new text.

use std::collections::VecDeque;

use font8x8::legacy::BASIC_LEGACY;
use minifb::{Key, KeyRepeat, ScaleMode, Window, WindowOptions};

/// Lines kept; older ones are dropped.
const MAX_LINES: usize = 20_000;
/// A line without a newline is broken after this many characters.
const MAX_LINE: usize = 1024;
const TAB: usize = 4;

const CELL_W: usize = 8;
const CELL_H: usize = 16;
const WIDTH: usize = 960;
const HEIGHT: usize = 640;
/// Columns taken by the source tag (`EE  `, `IOP `).
const TAG_COLS: usize = 4;
/// Rows moved per mouse-wheel notch.
const WHEEL_ROWS: usize = 3;

const BACKGROUND: u32 = 0x1e1e1e;
const TAG: u32 = 0x6e6e6e;
const EE_TEXT: u32 = 0xd4d4d4;
const IOP_TEXT: u32 = 0x9cdcfe;

/// Which processor printed a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Ee,
    Iop,
}

impl Source {
    fn tag(self) -> &'static str {
        match self {
            Source::Ee => "EE",
            Source::Iop => "IOP",
        }
    }

    fn color(self) -> u32 {
        match self {
            Source::Ee => EE_TEXT,
            Source::Iop => IOP_TEXT,
        }
    }
}

/// Console text split into lines per source.
#[derive(Debug, Default)]
struct ConsoleLog {
    lines: VecDeque<(Source, String)>,
    /// Text after the last newline, per source (EE, IOP).
    partial: [String; 2],
}

impl ConsoleLog {
    /// Appends bytes printed by `source`. Printable ASCII is kept, tabs
    /// expand, carriage returns are dropped and anything else shows as `?`.
    fn push(&mut self, source: Source, bytes: &[u8]) {
        let slot = source as usize;
        for &byte in bytes {
            match byte {
                b'\n' => self.finish(source),
                b'\r' => {}
                b'\t' => {
                    let spaces = TAB - self.partial[slot].len() % TAB;
                    self.partial[slot].extend(std::iter::repeat_n(' ', spaces));
                }
                0x20..=0x7e => self.partial[slot].push(char::from(byte)),
                _ => self.partial[slot].push('?'),
            }
            if self.partial[slot].len() >= MAX_LINE {
                self.finish(source);
            }
        }
    }

    fn finish(&mut self, source: Source) {
        let line = std::mem::take(&mut self.partial[source as usize]);
        if self.lines.len() == MAX_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back((source, line));
    }

    /// Complete lines, then unfinished ones (EE before IOP).
    fn all(&self) -> impl DoubleEndedIterator<Item = (Source, &str)> {
        let partial = [Source::Ee, Source::Iop]
            .into_iter()
            .map(|s| (s, self.partial[s as usize].as_str()))
            .filter(|(_, text)| !text.is_empty());
        self.lines.iter().map(|(s, text)| (*s, text.as_str())).chain(partial)
    }
}

/// Screen rows a line of `len` characters takes at `cols` text columns.
fn rows_for(len: usize, cols: usize) -> usize {
    len.div_ceil(cols).max(1)
}

/// The console window.
pub(crate) struct ConsoleWindow {
    window: Window,
    pixels: Vec<u32>,
    size: (usize, usize),
    log: ConsoleLog,
    /// Rows scrolled up from the bottom (0 = following new output).
    scroll: usize,
    dirty: bool,
}

impl ConsoleWindow {
    /// Opens the window.
    pub(crate) fn open() -> Result<Self, String> {
        let options =
            WindowOptions { resize: true, scale_mode: ScaleMode::UpperLeft, ..Default::default() };
        let window = Window::new(&title(0), WIDTH, HEIGHT, options)
            .map_err(|e| format!("cannot open the console window: {e}"))?;
        Ok(Self {
            window,
            pixels: vec![BACKGROUND; WIDTH * HEIGHT],
            size: (WIDTH, HEIGHT),
            log: ConsoleLog::default(),
            scroll: 0,
            dirty: true,
        })
    }

    /// Whether the window is still open.
    pub(crate) fn is_open(&self) -> bool {
        self.window.is_open()
    }

    /// Adds text printed by `source`.
    pub(crate) fn push(&mut self, source: Source, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.log.push(source, bytes);
            self.dirty = true;
        }
    }

    /// Handles scrolling and resizing, redraws if needed and pumps events.
    pub(crate) fn update(&mut self) -> Result<(), String> {
        let size = self.window.get_size();
        if size != self.size && size.0 > 0 && size.1 > 0 {
            self.size = size;
            self.pixels = vec![BACKGROUND; size.0 * size.1];
            self.dirty = true;
        }
        let (cols, rows) = self.text_size();
        let page = rows.saturating_sub(1).max(1);
        let before = self.scroll;
        if let Some((_, dy)) = self.window.get_scroll_wheel() {
            if dy > 0.0 {
                self.scroll += WHEEL_ROWS;
            } else if dy < 0.0 {
                self.scroll = self.scroll.saturating_sub(WHEEL_ROWS);
            }
        }
        if self.window.is_key_pressed(Key::PageUp, KeyRepeat::Yes) {
            self.scroll += page;
        }
        if self.window.is_key_pressed(Key::PageDown, KeyRepeat::Yes) {
            self.scroll = self.scroll.saturating_sub(page);
        }
        if self.window.is_key_pressed(Key::Home, KeyRepeat::No) {
            self.scroll = usize::MAX;
        }
        if self.window.is_key_pressed(Key::End, KeyRepeat::No) {
            self.scroll = 0;
        }
        if self.scroll != before {
            self.dirty = true;
        }

        if !self.dirty {
            self.window.update();
            return Ok(());
        }
        let total: usize = self.log.all().map(|(_, text)| rows_for(text.len(), cols)).sum();
        self.scroll = self.scroll.min(total.saturating_sub(rows));
        self.window.set_title(&title(self.scroll));
        self.render(cols, rows);
        self.dirty = false;
        self.window
            .update_with_buffer(&self.pixels, self.size.0, self.size.1)
            .map_err(|e| format!("cannot draw the console window: {e}"))
    }

    /// Text columns (after the tag) and rows that fit the window.
    fn text_size(&self) -> (usize, usize) {
        let cols = (self.size.0 / CELL_W).saturating_sub(TAG_COLS).max(1);
        (cols, (self.size.1 / CELL_H).max(1))
    }

    /// Draws the rows ending `scroll` rows above the newest one.
    fn render(&mut self, cols: usize, rows: usize) {
        self.pixels.fill(BACKGROUND);
        let mut screen: Vec<(Source, &str, bool)> = Vec::with_capacity(rows);
        let mut skip = self.scroll;
        'lines: for (source, text) in self.log.all().rev() {
            let chunks: Vec<&str> = if text.is_empty() {
                vec![""]
            } else {
                // Text is ASCII, so byte offsets are character boundaries.
                (0..text.len())
                    .step_by(cols)
                    .map(|i| &text[i..(i + cols).min(text.len())])
                    .collect()
            };
            for (k, chunk) in chunks.iter().enumerate().rev() {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                screen.push((source, chunk, k == 0));
                if screen.len() == rows {
                    break 'lines;
                }
            }
        }
        let (width, height) = self.size;
        for (row, (source, chunk, first)) in screen.into_iter().rev().enumerate() {
            let y = row * CELL_H;
            if first {
                draw_text(&mut self.pixels, (width, height), 0, y, source.tag(), TAG);
            }
            draw_text(
                &mut self.pixels,
                (width, height),
                TAG_COLS * CELL_W,
                y,
                chunk,
                source.color(),
            );
        }
    }
}

fn title(scroll: usize) -> String {
    let position = if scroll == 0 {
        "following".to_string()
    } else {
        format!("{scroll} rows up, End to follow")
    };
    format!("ps2 - console (EE + IOP) | {position} | wheel, PgUp/PgDn, Home/End")
}

/// Draws ASCII `text` at pixel (`x`, `y`), clipped to the buffer.
fn draw_text(
    pixels: &mut [u32],
    (width, height): (usize, usize),
    x: usize,
    y: usize,
    text: &str,
    color: u32,
) {
    for (n, byte) in text.bytes().enumerate() {
        let glyph = BASIC_LEGACY[usize::from(byte & 0x7f)];
        let left = x + n * CELL_W;
        if left + CELL_W > width {
            return;
        }
        for (gy, bits) in glyph.iter().enumerate() {
            for dy in 0..CELL_H / 8 {
                let py = y + gy * (CELL_H / 8) + dy;
                if py >= height {
                    return;
                }
                for gx in 0..CELL_W {
                    if bits >> gx & 1 != 0 {
                        pixels[py * width + left + gx] = color;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_lines_per_source_and_keeps_partial_text() {
        let mut log = ConsoleLog::default();
        log.push(Source::Ee, b"# Init\r\nGS ");
        log.push(Source::Iop, b"loadcore\n");
        log.push(Source::Ee, b"...\x01\tx");
        let lines: Vec<_> = log.all().collect();
        assert_eq!(
            lines,
            [(Source::Ee, "# Init"), (Source::Iop, "loadcore"), (Source::Ee, "GS ...? x")]
        );
    }

    #[test]
    fn keeps_a_bounded_number_of_lines() {
        let mut log = ConsoleLog::default();
        for n in 0..MAX_LINES + 5 {
            log.push(Source::Iop, format!("{n}\n").as_bytes());
        }
        assert_eq!(log.lines.len(), MAX_LINES);
        assert_eq!(log.lines.front().unwrap().1, "5");
        log.push(Source::Ee, &vec![b'a'; MAX_LINE + 3]);
        assert_eq!(log.lines.back().unwrap().1.len(), MAX_LINE);
        assert_eq!(log.partial[0].len(), 3);
    }

    #[test]
    fn wraps_long_lines_into_rows() {
        assert_eq!(rows_for(0, 80), 1);
        assert_eq!(rows_for(80, 80), 1);
        assert_eq!(rows_for(81, 80), 2);
    }

    #[test]
    fn glyphs_are_drawn_double_height_and_clipped() {
        let (width, height) = (16, 16);
        let mut pixels = vec![0; width * height];
        // 'A' row 0 is 0x0C: pixels 2 and 3, on screen rows 0 and 1.
        draw_text(&mut pixels, (width, height), 0, 0, "AA", 7);
        assert_eq!(&pixels[0..5], &[0, 0, 7, 7, 0]);
        assert_eq!(pixels[width + 2], 7);
        draw_text(&mut pixels, (width, height), 12, 12, "A", 9);
        assert!(!pixels.contains(&9), "a glyph that does not fit is skipped");
    }
}

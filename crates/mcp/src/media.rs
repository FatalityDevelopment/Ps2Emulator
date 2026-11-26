//! Tools for what the game shows and prints: screenshots, console text,
//! and running a few fields at a time.

use std::time::Duration;

use base64::Engine;
use ps2_debug_server::proto::{
    self, Empty, console_text::Source, execution_client::ExecutionClient, media_client::MediaClient,
};
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    tool, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_stream::StreamExt;

use crate::{Ps2Tools, ToolResult, fail, ok};

/// Console text a call returns by default, and at most (the end is kept).
const DEFAULT_CONSOLE_CHARS: usize = 4000;
const MAX_CONSOLE_CHARS: usize = 64 << 10;

/// `ps2_screenshot`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ScreenshotArgs {
    /// Halve the width and height (a quarter of the pixels), default false.
    pub(crate) half: Option<bool>,
}

/// `ps2_console`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ConsoleArgs {
    /// Seconds to keep listening for new text (default 0: only what was
    /// printed already, the last 64 KiB; at most 30).
    pub(crate) seconds: Option<f64>,
    /// ee, iop or both (default).
    pub(crate) source: Option<String>,
    /// Characters to return, from the end (default 4000).
    pub(crate) max_chars: Option<usize>,
}

/// `ps2_frame_advance`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct FrameAdvanceArgs {
    /// Fields to run before pausing again (default 1; 60 a second).
    pub(crate) fields: Option<u32>,
    /// How long to wait for the pause, in ms (default 5000).
    pub(crate) wait_ms: Option<u64>,
}

/// `rgba` (`width` × `height`) as a PNG, halved first if asked.
fn png(width: u32, height: u32, rgba: &[u8], half: bool) -> Result<Vec<u8>, String> {
    let (width, height, pixels) = if half && width >= 2 && height >= 2 {
        (width / 2, height / 2, halve(width as usize, height as usize, rgba))
    } else {
        (width, height, rgba.to_vec())
    };
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(&pixels).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

/// Each 2×2 block of `rgba` averaged into one pixel.
fn halve(width: usize, height: usize, rgba: &[u8]) -> Vec<u8> {
    let (w, h) = (width / 2, height / 2);
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            for c in 0..4 {
                let at = |dx: usize, dy: usize| {
                    u32::from(rgba[((2 * y + dy) * width + 2 * x + dx) * 4 + c])
                };
                let sum = at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1);
                out.push(((sum + 2) / 4) as u8);
            }
        }
    }
    out
}

/// Console texts as one string, `[EE]`/`[IOP]` where the source changes;
/// the last `max_chars` characters.
fn console_text(texts: &[proto::ConsoleText], max_chars: usize) -> String {
    let mut out = String::new();
    let mut last = None;
    for text in texts {
        if last != Some(text.source) {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(if text.source == Source::Iop as i32 { "[IOP] " } else { "[EE] " });
            last = Some(text.source);
        }
        out.push_str(&String::from_utf8_lossy(&text.text));
    }
    let count = out.chars().count();
    if count > max_chars {
        let start = out.char_indices().nth(count - max_chars).map_or(0, |(i, _)| i);
        out = format!("…{}", &out[start..]);
    }
    out
}

#[tool_router(router = media_router, vis = "pub(crate)")]
impl Ps2Tools {
    #[tool(description = "A screenshot: the frame the game displays now (also while paused), \
        as a PNG.")]
    async fn ps2_screenshot(&self, Parameters(args): Parameters<ScreenshotArgs>) -> ToolResult {
        let mut media = MediaClient::new(self.channel.clone());
        let frame = tri!(self, media.screenshot(Empty {}).await).into_inner();
        let expected = frame.width as usize * frame.height as usize * 4;
        if frame.rgba.len() != expected {
            return fail(format!("the frame has {} bytes, not {expected}", frame.rgba.len()));
        }
        let half = args.half.unwrap_or(false);
        let image = match png(frame.width, frame.height, &frame.rgba, half) {
            Ok(image) => image,
            Err(error) => return fail(format!("encoding the PNG failed: {error}")),
        };
        let (width, height) =
            if half { (frame.width / 2, frame.height / 2) } else { (frame.width, frame.height) };
        let data = base64::engine::general_purpose::STANDARD.encode(image);
        Ok(CallToolResult::success(vec![
            ContentBlock::text(format!("{width}×{height}, field {}", frame.field)),
            ContentBlock::image(data, "image/png"),
        ]))
    }

    #[tool(description = "Console output: what the EE (sio) and IOP (printf) printed, the \
        latest last; optionally listen a few seconds for more while the game runs.")]
    async fn ps2_console(&self, Parameters(args): Parameters<ConsoleArgs>) -> ToolResult {
        let only = match args.source.as_deref().unwrap_or("both") {
            "both" => None,
            "ee" => Some(Source::Ee as i32),
            "iop" => Some(Source::Iop as i32),
            other => return fail(format!("source is ee, iop or both, not {other:?}")),
        };
        let mut media = MediaClient::new(self.channel.clone());
        let request = proto::ConsoleRequest { backlog: true };
        let mut stream = tri!(self, media.console(request).await).into_inner();
        let seconds = args.seconds.unwrap_or(0.0).clamp(0.0, 30.0);
        // The backlog arrives at once; after it, wait for new text only as
        // long as asked (and briefly when not, to take the backlog).
        let until = tokio::time::Instant::now() + Duration::from_secs_f64(seconds.max(0.2));
        let mut texts = Vec::new();
        while let Ok(Some(text)) = tokio::time::timeout_at(until, stream.next()).await {
            let text = tri!(self, text);
            if only.is_none_or(|source| source == text.source) {
                texts.push(text);
            }
        }
        let max_chars = args.max_chars.unwrap_or(DEFAULT_CONSOLE_CHARS).clamp(1, MAX_CONSOLE_CHARS);
        let text = console_text(&texts, max_chars);
        ok(if text.is_empty() { "no console output".to_owned() } else { text })
    }

    #[tool(description = "Run the game for some fields (60 a second), then pause: to watch \
        something change, or to let an input take effect.")]
    async fn ps2_frame_advance(
        &self,
        Parameters(args): Parameters<FrameAdvanceArgs>,
    ) -> ToolResult {
        let fields = args.fields.unwrap_or(1).clamp(1, 3600);
        let mut execution = ExecutionClient::new(self.channel.clone());
        let request = proto::FrameAdvanceRequest { fields };
        let advance = async move { execution.frame_advance(request).await.map(drop) };
        // Emulation may run slower than real time: allow for it.
        let wait = args.wait_ms.or(Some(5000 + u64::from(fields) * 50));
        ok(tri!(self, self.run_until_paused(wait, advance).await))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halving_averages_blocks() {
        let rgba = [
            [0, 0, 0, 255],
            [4, 8, 12, 255],
            [100, 0, 0, 255],
            [100, 0, 0, 255],
            [8, 0, 4, 255],
            [0, 0, 0, 255],
            [100, 0, 0, 255],
            [100, 0, 0, 255],
        ]
        .concat();
        assert_eq!(halve(4, 2, &rgba), [[3, 2, 4, 255], [100, 0, 0, 255]].concat());
    }

    #[test]
    fn pngs_decode_to_the_pixels() {
        let rgba: Vec<u8> = (0..4 * 3 * 4).map(|i| i as u8).collect();
        let image = png(4, 3, &rgba, false).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(image)).read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((info.width, info.height), (4, 3));
        assert_eq!(pixels, rgba);
    }

    #[test]
    fn console_text_marks_sources_and_keeps_the_end() {
        let text = |source: Source, s: &str| proto::ConsoleText {
            source: source as i32,
            text: s.as_bytes().to_vec(),
        };
        let texts =
            [text(Source::Ee, "boot\n"), text(Source::Iop, "loadcore"), text(Source::Iop, " ok")];
        assert_eq!(console_text(&texts, 100), "[EE] boot\n[IOP] loadcore ok");
        assert_eq!(console_text(&texts, 5), "…re ok");
    }
}

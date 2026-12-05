//! Direct-to-buffer terminal video renderer (`ascii-color`, `halfblock`, `ascii`) with
//! Truecolor / ANSI-256 / ANSI-16 color mapping and a live PCM audio visualizer fallback.

use std::collections::VecDeque;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::widgets::Widget;

use crate::preview::{ColorMode, VideoMode};
use crate::theme::Theme;

/// Luminance-ordered ASCII density ramp from darkest (`' '`) to brightest (`'@'`).
pub const ASCII_RAMP: &[u8] = b" .:-=+*#%@";

/// A single decoded `rgb24` video frame tagged with its presentation timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoFrame {
    pub pts_secs: f64,
    pub width: u16,
    pub height: u16,
    /// Packed `R, G, B` bytes (`width * height * 3` bytes).
    pub rgb: Vec<u8>,
}

/// Compute scaled `(pixel_width, pixel_height)` for `ffmpeg` given a terminal canvas `(cols, rows)`,
/// source `video_aspect` (`width / height`), and rendering [`VideoMode`].
///
/// - In `AsciiColor` / `Ascii` mode, each cell holds 1 pixel whose height is ~2× its width,
///   so effective cell-grid aspect is `video_aspect * 2.0`.
/// - In `Halfblock` mode, each cell holds 1×2 pixels (`▀`), giving natural 1:1 pixel geometry
///   with up to `rows * 2` vertical pixels (rounded down to an even height).
pub fn compute_target_pixel_dims(
    canvas_cols: u16,
    canvas_rows: u16,
    video_aspect: f64,
    mode: VideoMode,
) -> (u16, u16) {
    if canvas_cols < 2 || canvas_rows == 0 {
        return (0, 0);
    }
    let aspect = if video_aspect.is_finite() && video_aspect > 0.0 {
        video_aspect.clamp(0.25, 4.0)
    } else {
        16.0 / 9.0
    };

    match mode {
        VideoMode::AsciiColor | VideoMode::Ascii => {
            let max_w = f64::from(canvas_cols);
            let max_h = f64::from(canvas_rows);
            let eff_aspect = aspect * 2.0;
            let (w, h) = if max_w / max_h > eff_aspect {
                ((max_h * eff_aspect).round(), max_h)
            } else {
                (max_w, (max_w / eff_aspect).round())
            };
            let px_w = (w as u16).clamp(2, canvas_cols);
            let px_h = (h as u16).clamp(1, canvas_rows);
            (px_w, px_h)
        }
        VideoMode::Halfblock => {
            let max_w = f64::from(canvas_cols);
            let max_h_px = f64::from(canvas_rows.saturating_mul(2));
            let (w, h) = if max_w / max_h_px > aspect {
                ((max_h_px * aspect).round(), max_h_px)
            } else {
                (max_w, (max_w / aspect).round())
            };
            let px_w = (w as u16).clamp(2, canvas_cols);
            let mut px_h = (h as u16).clamp(2, canvas_rows.saturating_mul(2));
            if !px_h.is_multiple_of(2) {
                px_h = px_h.saturating_sub(1).max(2);
            }
            (px_w, px_h)
        }
    }
}

/// Fast Rec. 709 integer luminance approximation (`0..=255`).
#[inline]
pub fn rgb_to_luma(r: u8, g: u8, b: u8) -> u8 {
    ((54u32 * u32::from(r) + 183u32 * u32::from(g) + 19u32 * u32::from(b)) >> 8) as u8
}

/// Map `0..=255` luminance to a character in [`ASCII_RAMP`].
#[inline]
pub fn luma_to_ascii(luma: u8) -> char {
    let idx = (usize::from(luma) * (ASCII_RAMP.len() - 1) + 127) / 255;
    ASCII_RAMP[idx.min(ASCII_RAMP.len() - 1)] as char
}

/// Quantize a 24-bit RGB triple into a [`ratatui::style::Color`] for `mode`.
#[inline]
pub fn map_rgb_color(r: u8, g: u8, b: u8, mode: ColorMode) -> Color {
    match mode {
        ColorMode::Truecolor => Color::Rgb(r, g, b),
        ColorMode::Ansi256 => Color::Indexed(rgb_to_ansi256(r, g, b)),
        ColorMode::Ansi16 => rgb_to_ansi16(r, g, b),
    }
}

/// Map RGB to xterm-256 palette index (6×6×6 color cube `16..=231` or 24-step grayscale `232..=255`).
pub fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    if max_c.saturating_sub(min_c) < 12 {
        let luma = rgb_to_luma(r, g, b);
        if luma < 8 {
            return 16;
        }
        if luma > 248 {
            return 231;
        }
        let gray_idx = ((u32::from(luma) - 8) * 24 / 247).min(23) as u8;
        return 232 + gray_idx;
    }

    let r6 = (u32::from(r) * 5 + 127) / 255;
    let g6 = (u32::from(g) * 5 + 127) / 255;
    let b6 = (u32::from(b) * 5 + 127) / 255;
    (16 + 36 * r6 + 6 * g6 + b6) as u8
}

/// Map RGB to the nearest standard 16 ANSI color.
pub fn rgb_to_ansi16(r: u8, g: u8, b: u8) -> Color {
    const PALETTE: [(Color, u8, u8, u8); 16] = [
        (Color::Black, 0, 0, 0),
        (Color::Red, 170, 0, 0),
        (Color::Green, 0, 170, 0),
        (Color::Yellow, 170, 85, 0),
        (Color::Blue, 0, 0, 170),
        (Color::Magenta, 170, 0, 170),
        (Color::Cyan, 0, 170, 170),
        (Color::Gray, 170, 170, 170),
        (Color::DarkGray, 85, 85, 85),
        (Color::LightRed, 255, 85, 85),
        (Color::LightGreen, 85, 255, 85),
        (Color::LightYellow, 255, 255, 85),
        (Color::LightBlue, 85, 85, 255),
        (Color::LightMagenta, 255, 85, 255),
        (Color::LightCyan, 85, 255, 255),
        (Color::White, 255, 255, 255),
    ];

    let mut best_color = Color::Black;
    let mut best_dist = u32::MAX;
    for &(color, pr, pg, pb) in &PALETTE {
        let dr = i32::from(r) - i32::from(pr);
        let dg = i32::from(g) - i32::from(pg);
        let db = i32::from(b) - i32::from(pb);
        // Weighted Euclidean distance emphasizing green channel perception.
        let dist = (2 * dr * dr + 4 * dg * dg + db * db) as u32;
        if dist < best_dist {
            best_dist = dist;
            best_color = color;
        }
    }
    best_color
}

/// Direct-to-buffer `ratatui` widget rendering a decoded [`VideoFrame`] centered in `area`.
pub struct VideoCanvasWidget<'a> {
    pub frame: &'a VideoFrame,
    pub video_mode: VideoMode,
    pub color_mode: ColorMode,
    pub theme: &'a Theme,
}

impl Widget for VideoCanvasWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() || self.frame.width == 0 || self.frame.height == 0 {
            return;
        }
        let expected_bytes = usize::from(self.frame.width)
            .saturating_mul(usize::from(self.frame.height))
            .saturating_mul(3);
        if self.frame.rgb.len() < expected_bytes {
            return;
        }

        let fw = usize::from(self.frame.width);
        let fh = usize::from(self.frame.height);
        let default_bg = self.theme.bg.to_color();
        let mono_fg = self.theme.fg_emphasis.to_color();

        match self.video_mode {
            VideoMode::AsciiColor | VideoMode::Ascii => {
                let draw_w = (area.width as usize).min(fw);
                let draw_h = (area.height as usize).min(fh);
                let x_off = area.x + ((area.width as usize - draw_w) / 2) as u16;
                let y_off = area.y + ((area.height as usize - draw_h) / 2) as u16;

                for row in 0..draw_h {
                    let row_base = row * fw * 3;
                    let term_y = y_off + row as u16;
                    for col in 0..draw_w {
                        let px = row_base + col * 3;
                        let r = self.frame.rgb[px];
                        let g = self.frame.rgb[px + 1];
                        let b = self.frame.rgb[px + 2];
                        let ch = luma_to_ascii(rgb_to_luma(r, g, b));
                        let fg = if self.video_mode == VideoMode::AsciiColor {
                            map_rgb_color(r, g, b, self.color_mode)
                        } else {
                            mono_fg
                        };
                        if let Some(cell) = buf.cell_mut((x_off + col as u16, term_y)) {
                            cell.set_char(ch).set_fg(fg).set_bg(default_bg);
                        }
                    }
                }
            }
            VideoMode::Halfblock => {
                let cell_rows = fh / 2;
                let draw_w = (area.width as usize).min(fw);
                let draw_h = (area.height as usize).min(cell_rows);
                let x_off = area.x + ((area.width as usize - draw_w) / 2) as u16;
                let y_off = area.y + ((area.height as usize - draw_h) / 2) as u16;

                for cell_row in 0..draw_h {
                    let top_base = (cell_row * 2) * fw * 3;
                    let bot_base = (cell_row * 2 + 1) * fw * 3;
                    let term_y = y_off + cell_row as u16;
                    for col in 0..draw_w {
                        let off = col * 3;
                        let fg = map_rgb_color(
                            self.frame.rgb[top_base + off],
                            self.frame.rgb[top_base + off + 1],
                            self.frame.rgb[top_base + off + 2],
                            self.color_mode,
                        );
                        let bg = map_rgb_color(
                            self.frame.rgb[bot_base + off],
                            self.frame.rgb[bot_base + off + 1],
                            self.frame.rgb[bot_base + off + 2],
                            self.color_mode,
                        );
                        if let Some(cell) = buf.cell_mut((x_off + col as u16, term_y)) {
                            cell.set_char('▀').set_fg(fg).set_bg(bg);
                        }
                    }
                }
            }
        }
    }
}

/// Direct-to-buffer widget rendering a live colored ASCII / block audio level visualizer
/// from recent PCM RMS values (used for audio-only tracks or when video is toggled off).
pub struct AudioVisualizerWidget<'a> {
    pub rms_history: &'a VecDeque<f32>,
    pub color_mode: ColorMode,
    pub ascii_only: bool,
    pub theme: &'a Theme,
}

impl Widget for AudioVisualizerWidget<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.width < 4 || area.height < 2 {
            return;
        }
        let max_bars = (area.width as usize).min(64);
        let x_start = area.x + ((area.width as usize - max_bars) / 2) as u16;
        let max_h = area.height as usize;
        let bg = self.theme.bg.to_color();

        let len = self.rms_history.len();
        for bar_idx in 0..max_bars {
            let level = if len == 0 {
                0.0
            } else {
                // Sample across recent history with newest samples on the right.
                let hist_idx = len.saturating_sub(max_bars) + bar_idx;
                self.rms_history
                    .get(hist_idx)
                    .copied()
                    .unwrap_or(0.0)
                    .clamp(0.0, 1.0)
            };
            // Boost quiet audio perceptually with square-root curve.
            let boosted = (level * 2.4).min(1.0).sqrt();
            let filled_rows = ((boosted * max_h as f32).round() as usize).min(max_h);

            for row_from_bottom in 0..filled_rows {
                let term_y = area.y + (max_h - 1 - row_from_bottom) as u16;
                let frac = (row_from_bottom + 1) as f32 / (max_h as f32);
                let (r, g, b) = if frac > 0.80 {
                    (240, 80, 90)
                } else if frac > 0.50 {
                    (240, 200, 75)
                } else {
                    (70, 215, 145)
                };
                let fg = map_rgb_color(r, g, b, self.color_mode);
                let ch = if self.ascii_only {
                    if frac > 0.75 {
                        '#'
                    } else if frac > 0.4 {
                        '='
                    } else {
                        '-'
                    }
                } else {
                    '█'
                };
                if let Some(cell) = buf.cell_mut((x_start + bar_idx as u16, term_y)) {
                    cell.set_char(ch).set_fg(fg).set_bg(bg);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn compute_target_pixel_dims_preserves_aspect_across_modes() {
        // 16:9 video in 80x24 canvas
        let (aw, ah) = compute_target_pixel_dims(80, 24, 16.0 / 9.0, VideoMode::AsciiColor);
        assert!(aw <= 80 && ah <= 24 && aw >= 2 && ah >= 1);
        // Effective cell aspect is 32/9 (~3.55), so width-constrained: 80x23
        assert_eq!(aw, 80);
        assert_eq!(ah, 23);

        // Halfblock has 2x vertical pixel budget (80x48), so 16:9 fits as 80x44 (even height)
        let (hw, hh) = compute_target_pixel_dims(80, 24, 16.0 / 9.0, VideoMode::Halfblock);
        assert_eq!(hw, 80);
        assert_eq!(hh % 2, 0);
        assert!(hh >= 40 && hh <= 48);

        // Portrait 9:16 video is height-constrained
        let (pw, ph) = compute_target_pixel_dims(100, 30, 9.0 / 16.0, VideoMode::Halfblock);
        assert_eq!(ph, 60);
        assert!(pw < 40);
    }

    #[test]
    fn luminance_and_color_quantization_cover_all_modes() {
        assert_eq!(luma_to_ascii(0), ' ');
        assert_eq!(luma_to_ascii(255), '@');

        assert_eq!(
            map_rgb_color(12, 34, 56, ColorMode::Truecolor),
            Color::Rgb(12, 34, 56)
        );
        // Pure red in ANSI-256 cube: 16 + 36*5 = 196
        assert_eq!(
            map_rgb_color(255, 0, 0, ColorMode::Ansi256),
            Color::Indexed(196)
        );
        // Mid-gray maps into 232..=255 grayscale ramp
        match map_rgb_color(128, 128, 128, ColorMode::Ansi256) {
            Color::Indexed(idx) => assert!((232..=255).contains(&idx)),
            other => panic!("expected Indexed grayscale, got {other:?}"),
        }
        // Bright green maps to LightGreen in ANSI-16
        assert_eq!(
            map_rgb_color(80, 255, 80, ColorMode::Ansi16),
            Color::LightGreen
        );
    }

    #[test]
    fn video_canvas_widget_renders_ascii_color_halfblock_and_mono() {
        let frame = VideoFrame {
            pts_secs: 0.0,
            width: 2,
            height: 2,
            rgb: vec![
                255, 0, 0, // top-left: bright red
                0, 255, 0, // top-right: bright green
                0, 0, 255, // bottom-left: bright blue
                255, 255, 255, // bottom-right: white
            ],
        };
        let theme = Theme::default();

        // Colored ASCII mode
        let mut term = Terminal::new(TestBackend::new(4, 4)).unwrap();
        term.draw(|f| {
            f.render_widget(
                VideoCanvasWidget {
                    frame: &frame,
                    video_mode: VideoMode::AsciiColor,
                    color_mode: ColorMode::Truecolor,
                    theme: &theme,
                },
                Rect::new(0, 0, 2, 2),
            );
        })
        .unwrap();
        let buf = term.backend().buffer();
        assert_eq!(buf[(0, 0)].fg, Color::Rgb(255, 0, 0));
        assert_eq!(buf[(1, 1)].symbol(), "@");
        assert_eq!(buf[(1, 1)].fg, Color::Rgb(255, 255, 255));

        // Halfblock mode packs (0,0) into fg and (0,1) into bg on row 0
        term.draw(|f| {
            f.render_widget(
                VideoCanvasWidget {
                    frame: &frame,
                    video_mode: VideoMode::Halfblock,
                    color_mode: ColorMode::Truecolor,
                    theme: &theme,
                },
                Rect::new(0, 0, 2, 1),
            );
        })
        .unwrap();
        let buf = term.backend().buffer();
        assert_eq!(buf[(0, 0)].symbol(), "▀");
        assert_eq!(buf[(0, 0)].fg, Color::Rgb(255, 0, 0));
        assert_eq!(buf[(0, 0)].bg, Color::Rgb(0, 0, 255));
        assert_eq!(buf[(1, 0)].fg, Color::Rgb(0, 255, 0));
        assert_eq!(buf[(1, 0)].bg, Color::Rgb(255, 255, 255));
    }
}

//! Streaming TUI audio/video preview (`tunr preview <URL|PATH>` and `p` inside `tunr search`)
//! with Left/Right controllable progress bar and colored ASCII / Unicode half-block video rendering.

pub mod engine;
pub mod render;
pub mod resolve;
pub mod tui;

use std::fmt;

/// Minimum and maximum supported target video framerates for `tunr preview --fps`.
pub const MIN_PREVIEW_FPS: u8 = 1;
pub const MAX_PREVIEW_FPS: u8 = 60;
pub const DEFAULT_PREVIEW_FPS: u8 = 30;

/// Selectable video stream resolution tier for `tunr preview -r` and the TUI resolution slider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum PreviewResolution {
    #[default]
    #[value(name = "360", alias = "360p")]
    P360,
    #[value(name = "480", alias = "480p")]
    P480,
    #[value(name = "720", alias = "720p")]
    P720,
}

impl PreviewResolution {
    pub const ALL: [Self; 3] = [Self::P360, Self::P480, Self::P720];

    /// Target maximum vertical resolution in pixels (`360`, `480`, or `720`).
    pub const fn height(self) -> u16 {
        match self {
            Self::P360 => 360,
            Self::P480 => 480,
            Self::P720 => 720,
        }
    }

    /// Short display label (`"360p"`, `"480p"`, `"720p"`).
    pub const fn label(self) -> &'static str {
        match self {
            Self::P360 => "360p",
            Self::P480 => "480p",
            Self::P720 => "720p",
        }
    }

    /// Slider notch index (`0` = 360p, `1` = 480p, `2` = 720p).
    pub const fn index(self) -> usize {
        match self {
            Self::P360 => 0,
            Self::P480 => 1,
            Self::P720 => 2,
        }
    }

    /// Step down one notch on the resolution slider (clamped at `360p`).
    pub const fn step_down(self) -> Self {
        match self {
            Self::P360 => Self::P360,
            Self::P480 => Self::P360,
            Self::P720 => Self::P480,
        }
    }

    /// Step up one notch on the resolution slider (clamped at `720p`).
    pub const fn step_up(self) -> Self {
        match self {
            Self::P360 => Self::P480,
            Self::P480 => Self::P720,
            Self::P720 => Self::P720,
        }
    }

    /// Cycle through `360p -> 480p -> 720p -> 360p`.
    pub const fn cycle(self) -> Self {
        match self {
            Self::P360 => Self::P480,
            Self::P480 => Self::P720,
            Self::P720 => Self::P360,
        }
    }
}

impl fmt::Display for PreviewResolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Video character rendering style for `tunr preview`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum VideoMode {
    /// Luminance-mapped ASCII characters with per-cell color codes.
    #[default]
    #[value(name = "ascii-color")]
    AsciiColor,
    /// Unicode upper half-block (`▀`) with top/bottom foreground/background colors (2x vertical detail).
    #[value(name = "halfblock")]
    Halfblock,
    /// Classic monochrome ASCII density ramp (no RGB/ANSI color codes).
    #[value(name = "ascii")]
    Ascii,
}

impl VideoMode {
    /// Cycle to the next video rendering style (`AsciiColor` -> `Halfblock` -> `Ascii`).
    pub fn next(self) -> Self {
        match self {
            Self::AsciiColor => Self::Halfblock,
            Self::Halfblock => Self::Ascii,
            Self::Ascii => Self::AsciiColor,
        }
    }

    /// Short human-readable label for the TUI header and status toasts.
    pub fn label(self) -> &'static str {
        match self {
            Self::AsciiColor => "ASCII+Color",
            Self::Halfblock => "Half-Block",
            Self::Ascii => "ASCII Mono",
        }
    }
}

impl fmt::Display for VideoMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Terminal color depth quantization mode for colored video rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum ColorMode {
    /// 24-bit RGB truecolor (`Color::Rgb`).
    #[default]
    #[value(name = "truecolor")]
    Truecolor,
    /// 256-color xterm palette (`Color::Indexed`).
    #[value(name = "ansi256")]
    Ansi256,
    /// Standard 16 ANSI color codes.
    #[value(name = "ansi16")]
    Ansi16,
}

impl ColorMode {
    /// Cycle to the next color depth (`Truecolor` -> `Ansi256` -> `Ansi16`).
    pub fn next(self) -> Self {
        match self {
            Self::Truecolor => Self::Ansi256,
            Self::Ansi256 => Self::Ansi16,
            Self::Ansi16 => Self::Truecolor,
        }
    }

    /// Short human-readable label for the TUI header and status toasts.
    pub fn label(self) -> &'static str {
        match self {
            Self::Truecolor => "RGB",
            Self::Ansi256 => "256",
            Self::Ansi16 => "ANSI16",
        }
    }
}

impl fmt::Display for ColorMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Validated options for `tunr preview`.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewOptions {
    pub target: String,
    pub video_enabled: bool,
    pub video_mode: VideoMode,
    pub color_mode: ColorMode,
    pub resolution: PreviewResolution,
    pub fps: u8,
    pub start_secs: f64,
}

impl PreviewOptions {
    /// Construct default preview options for a target URL or path (used by `tunr search` `p` shortcut).
    pub fn for_target(target: String) -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
        Self {
            target,
            video_enabled: true,
            video_mode: if no_color {
                VideoMode::Ascii
            } else {
                VideoMode::AsciiColor
            },
            color_mode: ColorMode::Truecolor,
            resolution: PreviewResolution::default(),
            fps: DEFAULT_PREVIEW_FPS,
            start_secs: 0.0,
        }
    }
}

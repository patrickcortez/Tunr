//! Interactive ratatui streaming preview UI with Left/Right controllable progress bar,
//! colored ASCII / half-block video rendering, audio visualizer fallback, and daemon etiquette.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::error::Result;
use crate::ipc::{self, IpcRequest, PlaybackState};
use crate::paths::{self, AppPaths, DEFAULT_VOLUME, MAX_VOLUME};
use crate::platform::ShutdownSignals;
use crate::preview::engine::{AudioEngineHandle, VideoStreamHandle};
use crate::preview::render::{
    AudioVisualizerWidget, VideoCanvasWidget, VideoFrame, compute_target_pixel_dims,
};
use crate::preview::resolve::{self, PreviewMedia};
use crate::preview::{ColorMode, PreviewOptions, PreviewResolution, VideoMode};
use crate::theme::Theme;
use crate::tui_common::{
    SPINNER_FRAMES, TerminalSession, active_spinner, border_type, format_duration,
    paint_background, truncate_to_width, use_ascii_glyphs,
};

const TUI_TICK_INTERVAL: Duration = Duration::from_millis(16); // ~60 Hz for smooth 30 fps playback
const SEEK_DEBOUNCE: Duration = Duration::from_millis(150);
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(250);
const SEEK_STEP_SECS: f64 = 5.0;
const SEEK_LARGE_STEP_SECS: f64 = 15.0;
const VOLUME_STEP: i16 = 5;
const MAX_RMS_HISTORY: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreviewPhase {
    Resolving { tick: usize },
    Buffering { tick: usize },
    Playing,
    Paused,
    Ended,
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
enum PreviewAction {
    ScrubRelative(f64),
    SeekImmediate(f64),
    TogglePause,
    AdjustVolume(i16),
    ToggleVideo,
    CycleVideoMode,
    CycleColorMode,
    ResolutionDown,
    ResolutionUp,
    ResolutionCycle,
    Quit,
}

/// Pure renderable state machine for `tunr preview`.
#[derive(Debug, Clone)]
pub struct PreviewAppState {
    target_label: String,
    phase: PreviewPhase,
    media: Option<PreviewMedia>,
    position_secs: f64,
    scrub_target_secs: Option<f64>,
    volume: u8,
    video_enabled: bool,
    video_mode: VideoMode,
    color_mode: ColorMode,
    resolution: PreviewResolution,
    fps: u8,
    current_frame: Option<VideoFrame>,
    rms_history: VecDeque<f32>,
    last_canvas_area: Rect,
    status_toast: Option<(String, bool)>,
    theme: Theme,
    ascii: bool,
}

impl PreviewAppState {
    pub fn new(opts: &PreviewOptions, initial_volume: u8, theme: Theme) -> Self {
        Self::with_ascii(opts, initial_volume, theme, use_ascii_glyphs())
    }

    fn with_ascii(opts: &PreviewOptions, initial_volume: u8, theme: Theme, ascii: bool) -> Self {
        Self {
            target_label: opts.target.clone(),
            phase: PreviewPhase::Resolving { tick: 0 },
            media: None,
            position_secs: opts.start_secs.max(0.0),
            scrub_target_secs: None,
            volume: initial_volume.min(MAX_VOLUME),
            video_enabled: opts.video_enabled,
            video_mode: opts.video_mode,
            color_mode: opts.color_mode,
            resolution: opts.resolution,
            fps: opts.fps,
            current_frame: None,
            rms_history: VecDeque::with_capacity(MAX_RMS_HISTORY),
            last_canvas_area: Rect::default(),
            status_toast: None,
            theme,
            ascii,
        }
    }

    pub fn tick(&mut self) {
        match &mut self.phase {
            PreviewPhase::Resolving { tick } | PreviewPhase::Buffering { tick } => {
                *tick = (*tick + 1) % SPINNER_FRAMES.len();
            }
            _ => {}
        }
    }

    fn push_rms(&mut self, rms: f32) {
        if self.rms_history.len() >= MAX_RMS_HISTORY {
            self.rms_history.pop_front();
        }
        self.rms_history.push_back(rms.clamp(0.0, 1.0));
    }

    fn effective_position_secs(&self) -> f64 {
        self.scrub_target_secs.unwrap_or(self.position_secs).max(0.0)
    }

    fn duration_secs(&self) -> Option<f64> {
        self.media.as_ref().and_then(|m| m.duration_secs)
    }

    fn is_seekable(&self) -> bool {
        self.media.as_ref().is_some_and(|m| m.seekable)
    }

    fn clamp_seek_target(&self, raw: f64) -> f64 {
        let clamped = raw.max(0.0);
        match self.duration_secs() {
            Some(dur) if dur > 0.0 => clamped.min((dur - 0.25).max(0.0)),
            _ => clamped,
        }
    }

    fn apply_scrub_delta(&mut self, delta: f64) -> Option<f64> {
        if !self.is_seekable() {
            self.status_toast = Some(("Seeking is not supported for this stream".to_string(), true));
            return None;
        }
        let base = self.effective_position_secs();
        let next = self.clamp_seek_target(base + delta);
        self.scrub_target_secs = Some(next);
        self.status_toast = Some((
            format!("Seek -> {}", format_duration(next.round() as u64)),
            false,
        ));
        Some(next)
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<PreviewAction> {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return None;
        }
        let is_press = key.kind == KeyEventKind::Press;

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            return is_press.then_some(PreviewAction::Quit);
        }

        if key.modifiers.contains(KeyModifiers::ALT) {
            return None;
        }

        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Left | KeyCode::Char('h') => {
                let step = if shift {
                    SEEK_LARGE_STEP_SECS
                } else {
                    SEEK_STEP_SECS
                };
                Some(PreviewAction::ScrubRelative(-step))
            }
            KeyCode::Right | KeyCode::Char('l') => {
                let step = if shift {
                    SEEK_LARGE_STEP_SECS
                } else {
                    SEEK_STEP_SECS
                };
                Some(PreviewAction::ScrubRelative(step))
            }
            KeyCode::Home | KeyCode::Char('0') if is_press => {
                Some(PreviewAction::SeekImmediate(0.0))
            }
            KeyCode::Char(' ') if is_press => Some(PreviewAction::TogglePause),
            KeyCode::Char('-') | KeyCode::Char('_') => Some(PreviewAction::AdjustVolume(-VOLUME_STEP)),
            KeyCode::Char('+') | KeyCode::Char('=') => Some(PreviewAction::AdjustVolume(VOLUME_STEP)),
            KeyCode::Char('v') | KeyCode::Char('V') if is_press => Some(PreviewAction::ToggleVideo),
            KeyCode::Char('m') | KeyCode::Char('M') if is_press => {
                Some(PreviewAction::CycleVideoMode)
            }
            KeyCode::Char('c') | KeyCode::Char('C') if is_press => {
                Some(PreviewAction::CycleColorMode)
            }
            KeyCode::Char('[') | KeyCode::Down if is_press => Some(PreviewAction::ResolutionDown),
            KeyCode::Char(']') | KeyCode::Up if is_press => Some(PreviewAction::ResolutionUp),
            KeyCode::Char('r') | KeyCode::Char('R') if is_press => {
                Some(PreviewAction::ResolutionCycle)
            }
            KeyCode::Char('q') | KeyCode::Esc if is_press => Some(PreviewAction::Quit),
            _ => None,
        }
    }

    pub fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        paint_background(frame, area, &self.theme);
        let [header_area, canvas_area, footer_area] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(6),
        ])
        .areas(area);

        self.render_header(frame, header_area);
        self.render_canvas(frame, canvas_area);
        self.render_footer(frame, footer_area);
    }

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        if area.is_empty() {
            return;
        }
        let block = Block::bordered()
            .border_type(border_type(self.ascii))
            .style(self.theme.base_style())
            .border_style(self.theme.border_style(true));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.is_empty() {
            return;
        }

        let sep = if self.ascii { " | " } else { " · " };
        let (state_label, state_style) = match &self.phase {
            PreviewPhase::Resolving { tick } => (
                format!("{} Resolving", active_spinner(*tick, self.ascii)),
                self.theme.accent_bold_style(),
            ),
            PreviewPhase::Buffering { tick } => (
                format!("{} Buffering", active_spinner(*tick, self.ascii)),
                self.theme.warning_bold_style(),
            ),
            PreviewPhase::Playing => ("[Playing]".to_string(), self.theme.playing_bold_style()),
            PreviewPhase::Paused => ("[Paused]".to_string(), self.theme.warning_bold_style()),
            PreviewPhase::Ended => ("[Ended]".to_string(), self.theme.secondary_style()),
            PreviewPhase::Error(_) => ("[Error]".to_string(), self.theme.error_bold_style()),
        };

        let title = self
            .media
            .as_ref()
            .map(|m| match &m.channel {
                Some(ch) => format!("{} — {ch}", m.title),
                None => m.title.clone(),
            })
            .unwrap_or_else(|| self.target_label.clone());

        let has_video = self
            .media
            .as_ref()
            .is_some_and(|m| m.video_source.is_some());
        let mode_str = if has_video && self.video_enabled {
            if self.video_mode == VideoMode::Ascii {
                format!(
                    "{}{sep}{}{sep}{}fps",
                    self.video_mode.label(),
                    self.resolution.label(),
                    self.fps
                )
            } else {
                format!(
                    "{}/{} {} {}fps",
                    self.video_mode.label(),
                    self.color_mode.label(),
                    self.resolution.label(),
                    self.fps
                )
            }
        } else {
            "Audio".to_string()
        };
        let right_meta = format!("{sep}{mode_str}{sep}Vol:{}%", self.volume);

        let budget = (inner.width as usize)
            .saturating_sub(Span::raw(&state_label).width() + Span::raw(&right_meta).width() + 2);
        let fitted_title = truncate_to_width(&title, budget);

        let line = Line::from(vec![
            Span::raw(" "),
            Span::styled(state_label, state_style),
            Span::raw(" "),
            Span::styled(fitted_title, self.theme.emphasis_bold_style()),
            Span::styled(right_meta, self.theme.secondary_style()),
        ]);
        frame.render_widget(Paragraph::new(line).style(self.theme.base_style()), inner);
    }

    fn render_canvas(&mut self, frame: &mut Frame, area: Rect) {
        if area.is_empty() {
            self.last_canvas_area = Rect::default();
            return;
        }
        let block = Block::bordered()
            .border_type(border_type(self.ascii))
            .style(self.theme.base_style())
            .border_style(self.theme.border_style(false))
            .title(Span::styled(" Preview ", self.theme.panel_title_style()));
        let inner = block.inner(area);
        self.last_canvas_area = inner;
        frame.render_widget(block, area);
        if inner.is_empty() {
            return;
        }

        match &self.phase {
            PreviewPhase::Resolving { tick } => {
                let spinner = active_spinner(*tick, self.ascii);
                let msg = format!("{spinner} Resolving stream for {}...", self.target_label);
                let p = Paragraph::new(msg)
                    .style(self.theme.base_style().patch(self.theme.accent_bold_style()))
                    .alignment(Alignment::Center)
                    .wrap(Wrap { trim: true });
                frame.render_widget(p, centered_band(inner, 3));
                return;
            }
            PreviewPhase::Error(err) => {
                let msg = format!("Preview failed:\n{err}\n\nPress q or Esc to exit.");
                let p = Paragraph::new(msg)
                    .style(self.theme.base_style().patch(self.theme.error_style()))
                    .alignment(Alignment::Center)
                    .wrap(Wrap { trim: true });
                frame.render_widget(p, centered_band(inner, 5));
                return;
            }
            _ => {}
        }

        let show_video = self.video_enabled
            && self
                .media
                .as_ref()
                .is_some_and(|m| m.video_source.is_some());

        if show_video {
            if let Some(vframe) = &self.current_frame {
                frame.render_widget(
                    VideoCanvasWidget {
                        frame: vframe,
                        video_mode: self.video_mode,
                        color_mode: self.color_mode,
                        theme: &self.theme,
                    },
                    inner,
                );
            } else {
                let tick = match self.phase {
                    PreviewPhase::Buffering { tick } => tick,
                    _ => 0,
                };
                let spinner = active_spinner(tick, self.ascii);
                let msg = format!("{spinner} Buffering video stream...");
                let p = Paragraph::new(msg)
                    .style(self.theme.base_style().patch(self.theme.secondary_style()))
                    .alignment(Alignment::Center);
                frame.render_widget(p, centered_band(inner, 1));
            }
        } else {
            // Audio-only or video-hidden mode: render metadata header + live colored PCM visualizer.
            let [meta_band, vis_band] =
                Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(inner);
            if let Some(media) = &self.media {
                let subtitle = media
                    .channel
                    .as_deref()
                    .unwrap_or("Audio Preview");
                let text = format!("{}\n{subtitle}", media.title);
                frame.render_widget(
                    Paragraph::new(text)
                        .style(self.theme.base_style().patch(self.theme.emphasis_bold_style()))
                        .alignment(Alignment::Center)
                        .wrap(Wrap { trim: true }),
                    meta_band,
                );
            }
            frame.render_widget(
                AudioVisualizerWidget {
                    rms_history: &self.rms_history,
                    color_mode: self.color_mode,
                    ascii_only: self.ascii || self.video_mode == VideoMode::Ascii,
                    theme: &self.theme,
                },
                vis_band,
            );
        }
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect) {
        if area.is_empty() {
            return;
        }
        let block = Block::bordered()
            .border_type(border_type(self.ascii))
            .style(self.theme.base_style())
            .border_style(self.theme.border_style(false));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width < 10 {
            return;
        }

        let [bar_row, slider_row, _, hint_row] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(inner);

        // --- Row 1: Controllable Progress Bar ---
        let pos = self.effective_position_secs();
        let pos_str = format_duration(pos.round() as u64);
        let is_live = self.media.as_ref().is_some_and(|m| m.is_live);
        let dur = self.duration_secs();
        let right_label = if is_live {
            "LIVE".to_string()
        } else if let Some(d) = dur {
            format_duration(d.round() as u64)
        } else {
            "--:--".to_string()
        };

        let left_prefix = format!(" {pos_str} ");
        let right_suffix = format!(" {right_label} ");
        let bar_budget = (bar_row.width as usize)
            .saturating_sub(left_prefix.len() + right_suffix.len() + 2);

        let (fill_ch, empty_ch, knob_ch) = if self.ascii {
            ('=', '-', 'O')
        } else {
            ('━', '─', '●')
        };

        let mut bar_spans = vec![Span::styled(
            left_prefix,
            if self.scrub_target_secs.is_some() {
                self.theme.warning_bold_style()
            } else {
                self.theme.emphasis_bold_style()
            },
        )];

        if bar_budget >= 4 {
            let ratio = match dur {
                Some(d) if d > 0.0 => (pos / d).clamp(0.0, 1.0),
                _ if is_live => 1.0,
                _ => 0.0,
            };
            let knob_idx = ((ratio * (bar_budget - 1) as f64).round() as usize).min(bar_budget - 1);
            let filled: String = std::iter::repeat_n(fill_ch, knob_idx).collect();
            let unfilled: String =
                std::iter::repeat_n(empty_ch, bar_budget.saturating_sub(knob_idx + 1)).collect();

            bar_spans.push(Span::styled("[", self.theme.secondary_style()));
            if !filled.is_empty() {
                bar_spans.push(Span::styled(
                    filled,
                    if is_live {
                        self.theme.live_style()
                    } else {
                        self.theme.playing_bold_style()
                    },
                ));
            }
            bar_spans.push(Span::styled(
                knob_ch.to_string(),
                if self.scrub_target_secs.is_some() {
                    self.theme.warning_bold_style()
                } else {
                    self.theme.accent_bold_style()
                },
            ));
            if !unfilled.is_empty() {
                bar_spans.push(Span::styled(unfilled, self.theme.muted_style()));
            }
            bar_spans.push(Span::styled("]", self.theme.secondary_style()));
        }

        bar_spans.push(Span::styled(
            right_suffix,
            if is_live {
                self.theme.live_style()
            } else {
                self.theme.secondary_style()
            },
        ));
        frame.render_widget(
            Paragraph::new(Line::from(bar_spans)).style(self.theme.base_style()),
            bar_row,
        );

        // --- Row 2: Interactive Resolution Slider (360p — 480p — 720p) ---
        self.render_resolution_slider(frame, slider_row);

        // --- Row 4: Keybind Hints + Toast ---
        let hints = if hint_row.width < 88 {
            if self.ascii {
                "Left/Right:Seek  [/]:Res  Space:Pause  -/+:Vol  v/m/c:Video  q:Quit"
            } else {
                "←/→:Seek  [/]:Res  Space:Pause  -/+:Vol  v/m/c:Video  q:Quit"
            }
        } else if self.ascii {
            "Left/Right:Seek +-5s  Up/Down or [/]:Res 360/480/720  Space:Pause  -/+:Vol  v/m/c:Video  q:Quit"
        } else {
            "←/→:Seek ±5s  ↑/↓ or [/]:Res 360/480/720  Space:Pause  -/+:Vol  v/m/c:Video  q:Quit"
        };

        if let Some((toast_msg, is_err)) = &self.status_toast {
            let toast_style = if *is_err {
                self.theme.error_bold_style()
            } else {
                self.theme.playing_bold_style()
            };
            let total_w = hint_row.width as usize;
            let toast_w = Span::raw(toast_msg).width();
            if total_w > 30 {
                let toast_alloc = toast_w.min(total_w - 24) as u16;
                let [left_area, right_area] = Layout::horizontal([
                    Constraint::Min(22),
                    Constraint::Length(toast_alloc),
                ])
                .areas(hint_row);
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        truncate_to_width(hints, left_area.width.saturating_sub(1) as usize),
                        self.theme.secondary_style(),
                    ))
                    .style(self.theme.base_style()),
                    left_area,
                );
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        truncate_to_width(toast_msg, right_area.width as usize),
                        toast_style,
                    ))
                    .style(self.theme.base_style())
                    .alignment(Alignment::Right),
                    right_area,
                );
                return;
            }
        }

        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_to_width(hints, hint_row.width as usize),
                self.theme.secondary_style(),
            ))
            .style(self.theme.base_style()),
            hint_row,
        );
    }

    fn render_resolution_slider(&self, frame: &mut Frame, area: Rect) {
        if area.is_empty() {
            return;
        }
        let active_idx = self.resolution.index();
        let (filled_rail, empty_rail, active_dot, idle_dot) = if self.ascii {
            ("===", "---", "*", "o")
        } else {
            ("━━━", "───", "●", "○")
        };

        let mut spans = vec![Span::styled(" Res: ", self.theme.secondary_style())];
        for (idx, res) in PreviewResolution::ALL.iter().enumerate() {
            if idx > 0 {
                let is_filled = idx <= active_idx;
                spans.push(Span::styled(
                    if is_filled { filled_rail } else { empty_rail },
                    if is_filled {
                        self.theme.playing_bold_style()
                    } else {
                        self.theme.muted_style()
                    },
                ));
            }
            if idx == active_idx {
                spans.push(Span::styled(
                    format!("[{active_dot}{}]", res.label()),
                    self.theme.accent_bold_style(),
                ));
            } else {
                spans.push(Span::styled(
                    format!("{idle_dot}{}", res.label()),
                    self.theme.muted_style(),
                ));
            }
        }

        let fps_tag = format!("   FPS: {}   Vol: {}%", self.fps, self.volume);
        spans.push(Span::styled(fps_tag, self.theme.secondary_style()));

        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(self.theme.base_style()),
            area,
        );
    }
}

fn centered_band(area: Rect, height: u16) -> Rect {
    let h = height.min(area.height);
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect::new(area.x, y, area.width, h)
}

async fn pause_daemon_if_playing(paths: Option<&AppPaths>) -> bool {
    let Some(p) = paths else {
        return false;
    };
    match ipc::send_request(p, &IpcRequest::GetStatus).await {
        Ok(status) if status.state == PlaybackState::Playing => {
            ipc::send_request(p, &IpcRequest::SetPaused(true))
                .await
                .is_ok()
        }
        _ => false,
    }
}

async fn resume_daemon_if_paused(paths: Option<&AppPaths>, should_resume: bool) {
    if should_resume && let Some(p) = paths {
        let _ = ipc::send_request(p, &IpcRequest::SetPaused(false)).await;
    }
}

/// Launch standalone `tunr preview <TARGET>` on a fresh interactive [`TerminalSession`].
pub async fn run_preview_tui(
    opts: PreviewOptions,
    paths: Option<AppPaths>,
    theme: Theme,
    theme_warning: Option<String>,
) -> Result<()> {
    let mut session = TerminalSession::enter()?;
    let mut signals = ShutdownSignals::new()?;
    let mut events = EventStream::new();

    let res = run_preview_tui_on_session(
        &mut session,
        &mut events,
        &mut signals,
        opts,
        paths,
        &theme,
        theme_warning,
    )
    .await;

    drop(events);
    drop(session);
    res
}

/// Run the interactive preview TUI on an already-initialized [`TerminalSession`] (used by both
/// standalone `tunr preview` and the `p` shortcut inside `tunr search`).
pub async fn run_preview_tui_on_session(
    session: &mut TerminalSession,
    events: &mut EventStream,
    signals: &mut ShutdownSignals,
    opts: PreviewOptions,
    paths: Option<AppPaths>,
    theme: &Theme,
    theme_warning: Option<String>,
) -> Result<()> {
    let initial_volume = match paths.clone() {
        Some(p) => tokio::task::spawn_blocking(move || {
            paths::load_workspace_config(&p)
                .map(|c| paths::effective_volume(&c))
                .unwrap_or(DEFAULT_VOLUME)
        })
        .await
        .unwrap_or(DEFAULT_VOLUME),
        None => DEFAULT_VOLUME,
    };

    let daemon_was_playing = pause_daemon_if_playing(paths.as_ref()).await;

    let mut state = PreviewAppState::new(&opts, initial_volume, theme.clone());
    if let Some(warn) = theme_warning {
        state.status_toast = Some((warn, true));
    }

    let mut tick = tokio::time::interval(TUI_TICK_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let target_for_resolve = opts.target.clone();
    let want_video = opts.video_enabled;
    let initial_resolution = opts.resolution;
    let mut resolve_task: Option<JoinHandle<Result<PreviewMedia>>> = Some(tokio::spawn(async move {
        resolve::resolve_preview_target(&target_for_resolve, want_video, initial_resolution).await
    }));

    let mut audio_engine: Option<AudioEngineHandle> = None;
    let mut video_stream: Option<VideoStreamHandle> = None;
    let mut pending_frame: Option<VideoFrame> = None;
    let mut seek_deadline: Option<Instant> = None;
    let mut resize_deadline: Option<Instant> = None;

    // Initial draw before event loop so `last_canvas_area` is populated.
    session.terminal_mut().draw(|frame| state.render(frame))?;

    let run_res: Result<()> = loop {
        session.terminal_mut().draw(|frame| state.render(frame))?;

        tokio::select! {
            resolved = async {
                match resolve_task.as_mut() {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            } => {
                resolve_task = None;
                match resolved {
                    Ok(Ok(media)) => {
                        let start = media
                            .duration_secs
                            .map(|d| opts.start_secs.min((d - 0.25).max(0.0)).max(0.0))
                            .unwrap_or_else(|| opts.start_secs.max(0.0));
                        state.position_secs = start;
                        match AudioEngineHandle::spawn(&media, start, state.volume) {
                            Ok(engine) => {
                                if let Some((vsrc, aspect, _)) =
                                    media.video_for_resolution(state.resolution)
                                    && let Ok(mut vs) = VideoStreamHandle::new(vsrc.clone())
                                {
                                    if state.video_enabled {
                                        let (pw, ph) = compute_target_pixel_dims(
                                            state.last_canvas_area.width,
                                            state.last_canvas_area.height,
                                            aspect,
                                            state.video_mode,
                                        );
                                        vs.restart(start, pw, ph, state.fps);
                                    }
                                    video_stream = Some(vs);
                                }
                                audio_engine = Some(engine);
                                state.media = Some(media);
                                state.phase = PreviewPhase::Buffering { tick: 0 };
                            }
                            Err(err) => {
                                state.phase = PreviewPhase::Error(err.to_string());
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        state.phase = PreviewPhase::Error(err.to_string());
                    }
                    Err(err) if !err.is_cancelled() => {
                        state.phase = PreviewPhase::Error(format!("resolver task failed: {err}"));
                    }
                    Err(_) => {}
                }
            }
            _ = tick.tick() => {
                state.tick();

                // Fire debounced Left/Right seek if deadline reached.
                if let Some(dl) = seek_deadline
                    && Instant::now() >= dl
                {
                    seek_deadline = None;
                    if let Some(target) = state.scrub_target_secs.take() {
                        perform_seek(
                            &mut state,
                            &audio_engine,
                            &mut video_stream,
                            &mut pending_frame,
                            target,
                        );
                    }
                }

                // Fire debounced resize restart for video only (audio uninterrupted).
                if let Some(dl) = resize_deadline
                    && Instant::now() >= dl
                {
                    resize_deadline = None;
                    maybe_restart_video_for_canvas(
                        &state,
                        &mut video_stream,
                        &mut pending_frame,
                    );
                }

                // Sync state and video frames against the hardware-paced audio clock.
                if let Some(engine) = &audio_engine {
                    let clock = engine.clock();
                    if let Some(err) = clock.take_error() {
                        state.phase = PreviewPhase::Error(err);
                        if let Some(vs) = &mut video_stream {
                            vs.stop();
                        }
                        continue;
                    }
                    if let Some(notice) = clock.take_notice() {
                        state.status_toast = Some((notice, false));
                    }
                    if let Some(media) = &mut state.media {
                        media.seekable = clock.is_seekable();
                    }

                    let pos = clock.position_secs();
                    state.position_secs = pos;
                    if state.phase != PreviewPhase::Paused {
                        state.push_rms(clock.rms());
                    }

                    if clock.is_ended() {
                        state.phase = PreviewPhase::Ended;
                    } else if state.phase != PreviewPhase::Paused {
                        if clock.is_buffering() {
                            if !matches!(state.phase, PreviewPhase::Buffering { .. }) {
                                state.phase = PreviewPhase::Buffering { tick: 0 };
                            }
                        } else {
                            state.phase = PreviewPhase::Playing;
                        }
                    }

                    if state.video_enabled
                        && state.phase == PreviewPhase::Playing
                        && let Some(vs) = &mut video_stream
                        && let Some(frame) = vs.poll_frame_for_clock(&mut pending_frame, pos)
                    {
                        state.current_frame = Some(frame);
                    }
                }
            }
            maybe_ev = events.next() => {
                match maybe_ev {
                    Some(Ok(Event::Key(key))) => {
                        if let Some(action) = state.handle_key(key) {
                            match action {
                                PreviewAction::Quit => break Ok(()),
                                PreviewAction::ScrubRelative(delta) => {
                                    if state.apply_scrub_delta(delta).is_some() {
                                        seek_deadline = Some(Instant::now() + SEEK_DEBOUNCE);
                                    }
                                }
                                PreviewAction::SeekImmediate(target) => {
                                    if state.is_seekable() {
                                        seek_deadline = None;
                                        state.scrub_target_secs = None;
                                        let clamped = state.clamp_seek_target(target);
                                        perform_seek(
                                            &mut state,
                                            &audio_engine,
                                            &mut video_stream,
                                            &mut pending_frame,
                                            clamped,
                                        );
                                    }
                                }
                                PreviewAction::TogglePause => {
                                    if let Some(engine) = &audio_engine {
                                        match state.phase {
                                            PreviewPhase::Paused => {
                                                engine.set_paused(false);
                                                state.phase = PreviewPhase::Playing;
                                                state.status_toast = None;
                                            }
                                            PreviewPhase::Playing | PreviewPhase::Buffering { .. } => {
                                                engine.set_paused(true);
                                                state.phase = PreviewPhase::Paused;
                                                state.status_toast = Some(("Paused".to_string(), false));
                                            }
                                            PreviewPhase::Ended if state.is_seekable() => {
                                                perform_seek(
                                                    &mut state,
                                                    &audio_engine,
                                                    &mut video_stream,
                                                    &mut pending_frame,
                                                    0.0,
                                                );
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                PreviewAction::AdjustVolume(delta) => {
                                    let next = (i16::from(state.volume) + delta)
                                        .clamp(0, i16::from(MAX_VOLUME)) as u8;
                                    state.volume = next;
                                    if let Some(engine) = &audio_engine {
                                        engine.set_volume(next);
                                    }
                                    state.status_toast = Some((format!("Volume: {next}%"), false));
                                }
                                PreviewAction::ToggleVideo => {
                                    state.video_enabled = !state.video_enabled;
                                    if state.video_enabled {
                                        if let Some(media) = &state.media
                                            && media.video_source.is_some()
                                        {
                                            maybe_restart_video_for_canvas(
                                                &state,
                                                &mut video_stream,
                                                &mut pending_frame,
                                            );
                                            state.status_toast = Some(("Video: on".to_string(), false));
                                        } else {
                                            state.status_toast = Some((
                                                "No video stream available for this track".to_string(),
                                                true,
                                            ));
                                        }
                                    } else {
                                        if let Some(vs) = &mut video_stream {
                                            vs.stop();
                                        }
                                        pending_frame = None;
                                        state.current_frame = None;
                                        state.status_toast = Some(("Video: off (visualizer)".to_string(), false));
                                    }
                                }
                                PreviewAction::CycleVideoMode => {
                                    state.video_mode = state.video_mode.next();
                                    maybe_restart_video_for_canvas(
                                        &state,
                                        &mut video_stream,
                                        &mut pending_frame,
                                    );
                                    state.status_toast =
                                        Some((format!("Mode: {}", state.video_mode.label()), false));
                                }
                                PreviewAction::CycleColorMode => {
                                    state.color_mode = state.color_mode.next();
                                    state.status_toast =
                                        Some((format!("Color: {}", state.color_mode.label()), false));
                                }
                                PreviewAction::ResolutionDown => {
                                    let next = state.resolution.step_down();
                                    apply_resolution_change(
                                        &mut state,
                                        next,
                                        &mut video_stream,
                                        &mut pending_frame,
                                    );
                                }
                                PreviewAction::ResolutionUp => {
                                    let next = state.resolution.step_up();
                                    apply_resolution_change(
                                        &mut state,
                                        next,
                                        &mut video_stream,
                                        &mut pending_frame,
                                    );
                                }
                                PreviewAction::ResolutionCycle => {
                                    let next = state.resolution.cycle();
                                    apply_resolution_change(
                                        &mut state,
                                        next,
                                        &mut video_stream,
                                        &mut pending_frame,
                                    );
                                }
                            }
                        }
                    }
                    Some(Ok(Event::Resize(_, _))) => {
                        resize_deadline = Some(Instant::now() + RESIZE_DEBOUNCE);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => break Err(err.into()),
                    None => break Ok(()),
                }
            }
            _ = signals.recv() => {
                break Ok(());
            }
        }
    };

    if let Some(handle) = resolve_task.take() {
        handle.abort();
        let _ = handle.await;
    }
    if let Some(mut vs) = video_stream.take() {
        vs.stop();
    }
    if let Some(mut engine) = audio_engine.take() {
        engine.shutdown();
    }
    resume_daemon_if_paused(paths.as_ref(), daemon_was_playing).await;

    run_res
}

fn perform_seek(
    state: &mut PreviewAppState,
    audio_engine: &Option<AudioEngineHandle>,
    video_stream: &mut Option<VideoStreamHandle>,
    pending_frame: &mut Option<VideoFrame>,
    target_secs: f64,
) {
    state.position_secs = target_secs;
    state.current_frame = None;
    *pending_frame = None;
    let was_paused = state.phase == PreviewPhase::Paused;
    if !was_paused {
        state.phase = PreviewPhase::Buffering { tick: 0 };
    }
    if let Some(engine) = audio_engine {
        engine.seek(target_secs);
    }
    if state.video_enabled
        && let (Some(media), Some(vs)) = (&state.media, video_stream.as_mut())
    {
        let aspect = media
            .video_for_resolution(state.resolution)
            .map(|(_, a, _)| a)
            .unwrap_or(media.video_aspect);
        let (pw, ph) = compute_target_pixel_dims(
            state.last_canvas_area.width,
            state.last_canvas_area.height,
            aspect,
            state.video_mode,
        );
        vs.restart(target_secs, pw, ph, state.fps);
    }
}

fn apply_resolution_change(
    state: &mut PreviewAppState,
    next: PreviewResolution,
    video_stream: &mut Option<VideoStreamHandle>,
    pending_frame: &mut Option<VideoFrame>,
) {
    if next == state.resolution {
        state.status_toast = Some((format!("Resolution: {}", next.label()), false));
        return;
    }
    state.resolution = next;
    let Some(media) = &state.media else {
        state.status_toast = Some((format!("Resolution: {}", next.label()), false));
        return;
    };
    let Some((vsrc, aspect, actual_height)) = media.video_for_resolution(next) else {
        state.status_toast = Some((format!("Resolution: {} (audio-only)", next.label()), false));
        return;
    };
    let vsrc = vsrc.clone();
    if let Some(vs) = video_stream.as_mut() {
        vs.set_source(vsrc);
        if state.video_enabled {
            let (pw, ph) = compute_target_pixel_dims(
                state.last_canvas_area.width,
                state.last_canvas_area.height,
                aspect,
                state.video_mode,
            );
            *pending_frame = None;
            vs.restart(state.position_secs, pw, ph, state.fps);
        }
    }
    let toast = match actual_height {
        Some(h) if h < u32::from(next.height()) => {
            format!("Resolution: {} (best available: {h}p)", next.label())
        }
        _ => format!("Resolution: {}", next.label()),
    };
    state.status_toast = Some((toast, false));
}

fn maybe_restart_video_for_canvas(
    state: &PreviewAppState,
    video_stream: &mut Option<VideoStreamHandle>,
    pending_frame: &mut Option<VideoFrame>,
) {
    if !state.video_enabled {
        return;
    }
    let (Some(media), Some(vs)) = (&state.media, video_stream.as_mut()) else {
        return;
    };
    let aspect = media
        .video_for_resolution(state.resolution)
        .map(|(_, a, _)| a)
        .unwrap_or(media.video_aspect);
    let (pw, ph) = compute_target_pixel_dims(
        state.last_canvas_area.width,
        state.last_canvas_area.height,
        aspect,
        state.video_mode,
    );
    if vs.active_dims() != (pw, ph) {
        *pending_frame = None;
        vs.restart(state.position_secs, pw, ph, state.fps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::resolve::StreamSource;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn sample_media(seekable: bool, is_live: bool) -> PreviewMedia {
        let src = StreamSource {
            location: "https://cdn.example/media.mp4".to_string(),
            headers: Vec::new(),
            is_local_file: false,
        };
        PreviewMedia {
            title: "Cyberpunk Skyline".to_string(),
            channel: Some("SynthFM".to_string()),
            duration_secs: (!is_live).then_some(200.0),
            is_live,
            seekable,
            audio_source: src.clone(),
            video_source: Some(src),
            video_variants: Default::default(),
            video_aspect: 16.0 / 9.0,
            fallback_url: None,
        }
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new_with_kind(code, modifiers, KeyEventKind::Press)
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn preview_state_scrubbing_clamps_and_renders_progress_bar() {
        let opts = PreviewOptions::for_target("https://youtu.be/demo".to_string());
        let mut state = PreviewAppState::with_ascii(&opts, 60, Theme::default(), true);
        state.media = Some(sample_media(true, false));
        state.phase = PreviewPhase::Playing;
        state.position_secs = 30.0;

        // Right arrow seeks +5s, Shift+Right seeks +15s
        assert_eq!(
            state.handle_key(key(KeyCode::Right, KeyModifiers::NONE)),
            Some(PreviewAction::ScrubRelative(5.0))
        );
        assert_eq!(state.apply_scrub_delta(5.0), Some(35.0));

        assert_eq!(
            state.handle_key(key(KeyCode::Right, KeyModifiers::SHIFT)),
            Some(PreviewAction::ScrubRelative(15.0))
        );
        assert_eq!(state.apply_scrub_delta(15.0), Some(50.0));

        // Left arrow clamps cleanly at 0.0
        assert_eq!(state.apply_scrub_delta(-999.0), Some(0.0));
        // Right arrow clamps cleanly below duration
        assert_eq!(state.apply_scrub_delta(999.0), Some(199.75));

        state.scrub_target_secs = Some(100.0);
        let mut terminal = Terminal::new(TestBackend::new(100, 18)).unwrap();
        terminal.draw(|f| state.render(f)).unwrap();
        let rendered = buffer_text(&terminal);
        assert!(rendered.contains("Cyberpunk Skyline"));
        assert!(rendered.contains("01:40"));
        assert!(rendered.contains("03:20"));
        assert!(rendered.contains("ASCII+Color/RGB"));
        assert!(rendered.contains("[*360p]---o480p---o720p"));

        // Slider keys step up/down across 360 -> 480 -> 720
        assert_eq!(
            state.handle_key(key(KeyCode::Char(']'), KeyModifiers::NONE)),
            Some(PreviewAction::ResolutionUp)
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Up, KeyModifiers::NONE)),
            Some(PreviewAction::ResolutionUp)
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Char('['), KeyModifiers::NONE)),
            Some(PreviewAction::ResolutionDown)
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Down, KeyModifiers::NONE)),
            Some(PreviewAction::ResolutionDown)
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE)),
            Some(PreviewAction::ResolutionCycle)
        );

        state.resolution = PreviewResolution::P480;
        terminal.draw(|f| state.render(f)).unwrap();
        let mid = buffer_text(&terminal);
        assert!(mid.contains("o360p===[*480p]---o720p"));

        state.resolution = PreviewResolution::P720;
        terminal.draw(|f| state.render(f)).unwrap();
        let high = buffer_text(&terminal);
        assert!(high.contains("o360p===o480p===[*720p]"));
    }

    #[test]
    fn preview_state_disables_seeking_on_live_stream_and_cycles_modes() {
        let opts = PreviewOptions::for_target("https://youtu.be/live".to_string());
        let mut state = PreviewAppState::with_ascii(&opts, 50, Theme::default(), true);
        state.media = Some(sample_media(false, true));
        state.phase = PreviewPhase::Playing;

        assert_eq!(state.apply_scrub_delta(5.0), None);
        assert!(state.status_toast.as_ref().unwrap().1);

        assert_eq!(
            state.handle_key(key(KeyCode::Char('m'), KeyModifiers::NONE)),
            Some(PreviewAction::CycleVideoMode)
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE)),
            Some(PreviewAction::CycleColorMode)
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Char('v'), KeyModifiers::NONE)),
            Some(PreviewAction::ToggleVideo)
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE)),
            Some(PreviewAction::TogglePause)
        );

        let mut terminal = Terminal::new(TestBackend::new(90, 14)).unwrap();
        terminal.draw(|f| state.render(f)).unwrap();
        let rendered = buffer_text(&terminal);
        assert!(rendered.contains("LIVE"));
    }
}

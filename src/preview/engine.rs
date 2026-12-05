//! Synchronized audio and video `ffmpeg` streaming workers for `tunr preview`.
//!
//! - [`AudioEngineHandle`] owns a dedicated OS thread driving `tunr::audio::AudioSink` at
//!   48 kHz stereo `f32le`, updating a lock-free [`PlaybackClock`] as hardware PCM frames play.
//! - [`VideoStreamHandle`] runs an async `ffmpeg` scaler emitting raw `rgb24` [`VideoFrame`]s
//!   into a small bounded channel so resizing or changing render modes never interrupts audio.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc as std_mpsc};
use std::thread::{self, JoinHandle};

use tokio::io::AsyncReadExt;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::task::JoinHandle as TokioJoinHandle;

use crate::audio::{self, AudioSink, scale_pcm_f32_ramped, volume_to_gain};
use crate::error::{Result, TunrError};
use crate::preview::render::VideoFrame;
use crate::preview::resolve::{PreviewMedia, StreamSource};
use crate::ytdlp::{self, ToolEnv};

pub const PREVIEW_SAMPLE_RATE: u32 = 48_000;
pub const PREVIEW_CHANNELS: u8 = 2;
const CHUNK_FRAMES: usize = 960; // 20 ms at 48 kHz
const CHUNK_SAMPLES: usize = CHUNK_FRAMES * PREVIEW_CHANNELS as usize;
const CHUNK_BYTES: usize = CHUNK_SAMPLES * std::mem::size_of::<f32>();
const VOLUME_RAMP_FRAMES: usize = 240; // 5 ms ramp
const VIDEO_CHANNEL_CAPACITY: usize = 4;

/// Lock-free shared playback state published by the audio worker thread for the TUI & video sync.
#[derive(Debug)]
pub struct PlaybackClock {
    position_bits: AtomicU64,
    rms_bits: AtomicU32,
    buffering: AtomicBool,
    ended: AtomicBool,
    seekable: AtomicBool,
    last_error: Mutex<Option<String>>,
    notice: Mutex<Option<String>>,
}

impl PlaybackClock {
    pub fn new(start_secs: f64, seekable: bool) -> Self {
        Self {
            position_bits: AtomicU64::new(start_secs.max(0.0).to_bits()),
            rms_bits: AtomicU32::new(0.0f32.to_bits()),
            buffering: AtomicBool::new(true),
            ended: AtomicBool::new(false),
            seekable: AtomicBool::new(seekable),
            last_error: Mutex::new(None),
            notice: Mutex::new(None),
        }
    }

    pub fn position_secs(&self) -> f64 {
        f64::from_bits(self.position_bits.load(Ordering::Relaxed))
    }

    pub fn set_position_secs(&self, secs: f64) {
        self.position_bits
            .store(secs.max(0.0).to_bits(), Ordering::Relaxed);
    }

    pub fn rms(&self) -> f32 {
        f32::from_bits(self.rms_bits.load(Ordering::Relaxed))
    }

    pub fn set_rms(&self, rms: f32) {
        self.rms_bits.store(rms.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn is_buffering(&self) -> bool {
        self.buffering.load(Ordering::Relaxed)
    }

    pub fn is_ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    pub fn is_seekable(&self) -> bool {
        self.seekable.load(Ordering::Relaxed)
    }

    pub fn take_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|mut g| g.take())
    }

    pub fn take_notice(&self) -> Option<String> {
        self.notice.lock().ok().and_then(|mut g| g.take())
    }

    fn set_error(&self, msg: String) {
        if let Ok(mut g) = self.last_error.lock() {
            *g = Some(msg);
        }
    }

    fn set_notice(&self, msg: String) {
        if let Ok(mut g) = self.notice.lock() {
            *g = Some(msg);
        }
    }
}

/// Control messages sent from the TUI loop to the dedicated audio playback thread.
#[derive(Debug, Clone, Copy)]
enum AudioCommand {
    Seek(f64),
    SetPaused(bool),
    SetVolume(u8),
    Shutdown,
}

/// Handle to the running preview audio thread (`ffmpeg` -> `AudioSink`).
pub struct AudioEngineHandle {
    cmd_tx: std_mpsc::Sender<AudioCommand>,
    clock: Arc<PlaybackClock>,
    thread: Option<JoinHandle<()>>,
}

impl AudioEngineHandle {
    /// Start streaming `media.audio_source` from `start_secs` using the platform default [`AudioSink`].
    pub fn spawn(
        media: &PreviewMedia,
        start_secs: f64,
        initial_volume: u8,
    ) -> Result<Self> {
        let env = ToolEnv::from_system();
        let ffmpeg_bin = ytdlp::find_ffmpeg(&env).ok_or_else(|| {
            TunrError::NotFound(
                "ffmpeg not found in PATH (required for `tunr preview`)".to_string(),
            )
        })?;
        let yt_dlp_bin = ytdlp::find_yt_dlp(&env).ok();
        let js_runtime = ytdlp::detect_js_runtime(&env);
        let sink = audio::default_sink()?;

        let clock = Arc::new(PlaybackClock::new(start_secs, media.seekable));
        let (cmd_tx, cmd_rx) = std_mpsc::channel();

        let thread_clock = Arc::clone(&clock);
        let audio_source = media.audio_source.clone();
        let fallback_url = media.fallback_url.clone();

        let thread = thread::Builder::new()
            .name("tunr-preview-audio".to_string())
            .spawn(move || {
                audio_worker_loop(
                    sink,
                    ffmpeg_bin,
                    yt_dlp_bin,
                    js_runtime,
                    audio_source,
                    fallback_url,
                    start_secs,
                    initial_volume.min(crate::paths::MAX_VOLUME),
                    cmd_rx,
                    thread_clock,
                );
            })
            .map_err(|err| TunrError::Audio(format!("failed to spawn preview audio thread: {err}")))?;

        Ok(Self {
            cmd_tx,
            clock,
            thread: Some(thread),
        })
    }

    pub fn clock(&self) -> Arc<PlaybackClock> {
        Arc::clone(&self.clock)
    }

    pub fn seek(&self, target_secs: f64) {
        let _ = self.cmd_tx.send(AudioCommand::Seek(target_secs.max(0.0)));
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.cmd_tx.send(AudioCommand::SetPaused(paused));
    }

    pub fn set_volume(&self, volume: u8) {
        let _ = self
            .cmd_tx
            .send(AudioCommand::SetVolume(volume.min(crate::paths::MAX_VOLUME)));
    }

    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(AudioCommand::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioEngineHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ActiveAudioStream {
    ffmpeg_child: Child,
    fallback_child: Option<Child>,
    stdout: ChildStdout,
    frames_written: u64,
    using_pipe_fallback: bool,
}

impl ActiveAudioStream {
    fn stop(mut self) {
        let _ = self.ffmpeg_child.kill();
        let _ = self.ffmpeg_child.wait();
        if let Some(mut fb) = self.fallback_child.take() {
            let _ = fb.kill();
            let _ = fb.wait();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn audio_worker_loop(
    mut sink: Box<dyn AudioSink>,
    ffmpeg_bin: PathBuf,
    yt_dlp_bin: Option<PathBuf>,
    js_runtime: Option<String>,
    source: StreamSource,
    fallback_url: Option<String>,
    initial_start: f64,
    initial_volume: u8,
    cmd_rx: std_mpsc::Receiver<AudioCommand>,
    clock: Arc<PlaybackClock>,
) {
    if let Err(err) = sink.open(PREVIEW_SAMPLE_RATE, PREVIEW_CHANNELS) {
        clock.buffering.store(false, Ordering::Relaxed);
        clock.set_error(format!("failed to open audio output: {err}"));
        return;
    }

    let mut base_secs = initial_start.max(0.0);
    let mut paused = false;
    let mut volume = initial_volume;
    let mut applied_gain = volume_to_gain(volume);
    let mut raw_buf = vec![0u8; CHUNK_BYTES];
    let mut pcm_buf = vec![0.0f32; CHUNK_SAMPLES];
    let mut scaled_buf = vec![0.0f32; CHUNK_SAMPLES];

    let mut active = spawn_direct_audio_ffmpeg(&ffmpeg_bin, &source, base_secs).ok();
    if active.is_none() {
        clock.buffering.store(false, Ordering::Relaxed);
        clock.set_error("failed to start ffmpeg audio decoder".to_string());
        sink.close();
        return;
    }

    'outer: loop {
        // Drain pending control commands before reading/writing the next audio chunk.
        loop {
            let maybe_cmd = if paused || active.is_none() {
                cmd_rx.recv().ok()
            } else {
                cmd_rx.try_recv().ok()
            };
            let Some(cmd) = maybe_cmd else {
                if paused || active.is_none() {
                    break 'outer;
                }
                break;
            };
            match cmd {
                AudioCommand::Shutdown => break 'outer,
                AudioCommand::SetVolume(v) => {
                    volume = v.min(crate::paths::MAX_VOLUME);
                }
                AudioCommand::SetPaused(p) => {
                    if p != paused {
                        paused = p;
                        if paused {
                            let _ = sink.flush();
                            clock.set_rms(0.0);
                        }
                    }
                }
                AudioCommand::Seek(target) => {
                    if let Some(prev) = active.take() {
                        prev.stop();
                    }
                    let _ = sink.flush();
                    base_secs = target.max(0.0);
                    clock.set_position_secs(base_secs);
                    clock.set_rms(0.0);
                    clock.ended.store(false, Ordering::Relaxed);
                    clock.buffering.store(true, Ordering::Relaxed);
                    match spawn_direct_audio_ffmpeg(&ffmpeg_bin, &source, base_secs) {
                        Ok(stream) => active = Some(stream),
                        Err(err) => {
                            clock.buffering.store(false, Ordering::Relaxed);
                            clock.set_error(format!("seek failed: {err}"));
                        }
                    }
                }
            }
        }

        if paused {
            continue;
        }
        let Some(stream) = active.as_mut() else {
            continue;
        };

        match read_pcm_chunk(&mut stream.stdout, &mut raw_buf) {
            Ok(0) => {
                // EOF reached. Check if direct HTTP open failed before producing any audio and
                // fall back to `yt-dlp -o - | ffmpeg -i pipe:0` when possible.
                let frames_so_far = stream.frames_written;
                let was_pipe = stream.using_pipe_fallback;
                let finished = active.take().expect("active checked above");
                let exit_ok = finished.ffmpeg_child.wait_with_output().is_ok_and(|o| o.status.success());
                if let Some(mut fb) = finished.fallback_child {
                    let _ = fb.kill();
                    let _ = fb.wait();
                }

                if frames_so_far == 0
                    && !exit_ok
                    && !was_pipe
                    && let (Some(yt_bin), Some(url)) = (yt_dlp_bin.as_deref(), fallback_url.as_deref())
                {
                    match spawn_piped_audio_fallback(yt_bin, js_runtime.as_deref(), &ffmpeg_bin, url) {
                        Ok(piped) => {
                            base_secs = 0.0;
                            clock.set_position_secs(0.0);
                            clock.seekable.store(false, Ordering::Relaxed);
                            clock.set_notice(
                                "Using yt-dlp pipe fallback (seeking disabled for this stream)"
                                    .to_string(),
                            );
                            active = Some(piped);
                            continue;
                        }
                        Err(err) => {
                            clock.buffering.store(false, Ordering::Relaxed);
                            clock.set_error(format!("stream playback failed: {err}"));
                            continue;
                        }
                    }
                }

                let _ = sink.drain();
                clock.buffering.store(false, Ordering::Relaxed);
                clock.set_rms(0.0);
                if frames_so_far == 0 && !exit_ok {
                    clock.set_error("audio stream ended unexpectedly with no audio data".to_string());
                } else {
                    clock.ended.store(true, Ordering::Relaxed);
                }
            }
            Ok(bytes_read) => {
                let sample_count = (bytes_read / 4) / (PREVIEW_CHANNELS as usize) * (PREVIEW_CHANNELS as usize);
                if sample_count == 0 {
                    continue;
                }
                clock.buffering.store(false, Ordering::Relaxed);

                pcm_buf.truncate(sample_count);
                if pcm_buf.len() < sample_count {
                    pcm_buf.resize(sample_count, 0.0);
                }
                let mut sum_sq = 0.0f64;
                for i in 0..sample_count {
                    let off = i * 4;
                    let sample = f32::from_le_bytes([
                        raw_buf[off],
                        raw_buf[off + 1],
                        raw_buf[off + 2],
                        raw_buf[off + 3],
                    ]);
                    pcm_buf[i] = sample;
                    sum_sq += f64::from(sample) * f64::from(sample);
                }
                let rms = (sum_sq / sample_count as f64).sqrt() as f32;
                clock.set_rms(rms);

                let target_gain = volume_to_gain(volume);
                applied_gain = scale_pcm_f32_ramped(
                    &pcm_buf,
                    &mut scaled_buf,
                    PREVIEW_CHANNELS as usize,
                    applied_gain,
                    target_gain,
                    VOLUME_RAMP_FRAMES,
                );

                if let Err(err) = sink.write_f32(&scaled_buf) {
                    clock.set_error(format!("audio output write error: {err}"));
                    if let Some(prev) = active.take() {
                        prev.stop();
                    }
                    continue;
                }

                let frames = (sample_count / PREVIEW_CHANNELS as usize) as u64;
                stream.frames_written += frames;
                let pos = base_secs + (stream.frames_written as f64 / f64::from(PREVIEW_SAMPLE_RATE));
                clock.set_position_secs(pos);
            }
            Err(err) => {
                clock.buffering.store(false, Ordering::Relaxed);
                clock.set_error(format!("audio pipe read error: {err}"));
                if let Some(prev) = active.take() {
                    prev.stop();
                }
            }
        }
    }

    if let Some(prev) = active.take() {
        prev.stop();
    }
    let _ = sink.flush();
    sink.close();
}

fn read_pcm_chunk(reader: &mut ChildStdout, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn configure_std_command_no_window(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn push_ffmpeg_input_args(args: &mut Vec<OsString>, source: &StreamSource, start_secs: f64) {
    args.push(OsString::from("-hide_banner"));
    args.push(OsString::from("-loglevel"));
    args.push(OsString::from("error"));
    if !source.is_local_file {
        args.push(OsString::from("-reconnect"));
        args.push(OsString::from("1"));
        args.push(OsString::from("-reconnect_streamed"));
        args.push(OsString::from("1"));
        args.push(OsString::from("-reconnect_delay_max"));
        args.push(OsString::from("5"));
        if let Some(hdrs) = source.ffmpeg_headers_arg() {
            args.push(OsString::from("-headers"));
            args.push(OsString::from(hdrs));
        }
    }
    if start_secs > 0.05 {
        args.push(OsString::from("-ss"));
        args.push(OsString::from(format!("{start_secs:.3}")));
    }
    args.push(OsString::from("-i"));
    args.push(OsString::from(&source.location));
}

fn spawn_direct_audio_ffmpeg(
    ffmpeg_bin: &Path,
    source: &StreamSource,
    start_secs: f64,
) -> std::io::Result<ActiveAudioStream> {
    let mut args = Vec::new();
    push_ffmpeg_input_args(&mut args, source, start_secs);
    args.extend([
        OsString::from("-vn"),
        OsString::from("-ac"),
        OsString::from(PREVIEW_CHANNELS.to_string()),
        OsString::from("-ar"),
        OsString::from(PREVIEW_SAMPLE_RATE.to_string()),
        OsString::from("-f"),
        OsString::from("f32le"),
        OsString::from("pipe:1"),
    ]);

    let mut cmd = std::process::Command::new(ffmpeg_bin);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_std_command_no_window(&mut cmd);

    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("missing ffmpeg audio stdout"))?;
    Ok(ActiveAudioStream {
        ffmpeg_child: child,
        fallback_child: None,
        stdout,
        frames_written: 0,
        using_pipe_fallback: false,
    })
}

fn spawn_piped_audio_fallback(
    yt_dlp_bin: &Path,
    js_runtime: Option<&str>,
    ffmpeg_bin: &Path,
    url: &str,
) -> std::io::Result<ActiveAudioStream> {
    let mut yt_args = vec![
        OsString::from("--no-playlist"),
        OsString::from("--no-warnings"),
        OsString::from("-f"),
        OsString::from("bestaudio/best"),
        OsString::from("-o"),
        OsString::from("-"),
    ];
    if let Some(rt) = js_runtime.map(str::trim).filter(|s| !s.is_empty()) {
        yt_args.push(OsString::from("--js-runtimes"));
        yt_args.push(OsString::from(rt));
    }
    yt_args.push(OsString::from("--"));
    yt_args.push(OsString::from(url));

    let mut yt_cmd = std::process::Command::new(yt_dlp_bin);
    yt_cmd
        .args(&yt_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_std_command_no_window(&mut yt_cmd);
    let mut yt_child = yt_cmd.spawn()?;
    let yt_stdout = yt_child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("missing yt-dlp stdout"))?;

    let mut ff_cmd = std::process::Command::new(ffmpeg_bin);
    ff_cmd
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            "pipe:0",
            "-vn",
            "-ac",
            &PREVIEW_CHANNELS.to_string(),
            "-ar",
            &PREVIEW_SAMPLE_RATE.to_string(),
            "-f",
            "f32le",
            "pipe:1",
        ])
        .stdin(Stdio::from(yt_stdout))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_std_command_no_window(&mut ff_cmd);

    let mut ff_child = match ff_cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let _ = yt_child.kill();
            let _ = yt_child.wait();
            return Err(err);
        }
    };
    let ff_stdout = ff_child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("missing ffmpeg fallback stdout"))?;

    Ok(ActiveAudioStream {
        ffmpeg_child: ff_child,
        fallback_child: Some(yt_child),
        stdout: ff_stdout,
        frames_written: 0,
        using_pipe_fallback: true,
    })
}

/// Async video decoding handle streaming scaled `rgb24` frames from `ffmpeg`.
pub struct VideoStreamHandle {
    ffmpeg_bin: PathBuf,
    source: StreamSource,
    task: Option<TokioJoinHandle<()>>,
    rx: tokio_mpsc::Receiver<VideoFrame>,
    active_dims: (u16, u16),
}

impl VideoStreamHandle {
    /// Prepare a video stream controller for `source` (call [`Self::restart`] to start decoding).
    pub fn new(source: StreamSource) -> Result<Self> {
        let env = ToolEnv::from_system();
        let ffmpeg_bin = ytdlp::find_ffmpeg(&env).ok_or_else(|| {
            TunrError::NotFound(
                "ffmpeg not found in PATH (required for `tunr preview` video)".to_string(),
            )
        })?;
        let (_tx, rx) = tokio_mpsc::channel(VIDEO_CHANNEL_CAPACITY);
        Ok(Self {
            ffmpeg_bin,
            source,
            task: None,
            rx,
            active_dims: (0, 0),
        })
    }

    pub fn active_dims(&self) -> (u16, u16) {
        self.active_dims
    }

    /// Update the underlying stream source (e.g. when sliding between 360p / 480p / 720p).
    pub fn set_source(&mut self, source: StreamSource) {
        self.source = source;
    }

    /// Stop the active video `ffmpeg` worker cleanly.
    pub fn stop(&mut self) {
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
        self.active_dims = (0, 0);
        while self.rx.try_recv().is_ok() {}
    }

    /// Restart video decoding at `start_secs` scaled to `(width, height)` at `fps`.
    pub fn restart(&mut self, start_secs: f64, width: u16, height: u16, fps: u8) {
        self.stop();
        if width < 2 || height == 0 || fps == 0 {
            return;
        }
        let (tx, rx) = tokio_mpsc::channel(VIDEO_CHANNEL_CAPACITY);
        self.rx = rx;
        self.active_dims = (width, height);

        let ffmpeg_bin = self.ffmpeg_bin.clone();
        let source = self.source.clone();
        self.task = Some(tokio::spawn(async move {
            let mut args = Vec::new();
            push_ffmpeg_input_args(&mut args, &source, start_secs);
            let vf = format!("fps={fps},scale={width}:{height}:flags=fast_bilinear");
            args.extend([
                OsString::from("-an"),
                OsString::from("-vf"),
                OsString::from(vf),
                OsString::from("-pix_fmt"),
                OsString::from("rgb24"),
                OsString::from("-f"),
                OsString::from("rawvideo"),
                OsString::from("pipe:1"),
            ]);

            let mut cmd = ytdlp::command_for_binary(&ffmpeg_bin, &args);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);

            let Ok(mut child) = cmd.spawn() else {
                return;
            };
            let Some(mut stdout) = child.stdout.take() else {
                let _ = child.kill().await;
                return;
            };

            let frame_bytes = usize::from(width) * usize::from(height) * 3;
            let mut frame_idx: u64 = 0;

            loop {
                let mut rgb = vec![0u8; frame_bytes];
                if stdout.read_exact(&mut rgb).await.is_err() {
                    break;
                }
                let pts_secs = start_secs + (frame_idx as f64 / f64::from(fps));
                frame_idx += 1;
                let frame = VideoFrame {
                    pts_secs,
                    width,
                    height,
                    rgb,
                };
                if tx.send(frame).await.is_err() {
                    break;
                }
            }

            let _ = child.kill().await;
            let _ = child.wait().await;
        }));
    }

    /// Pop the next ready frame whose PTS is due at `audio_pos_secs`, skipping stale frames if behind.
    pub fn poll_frame_for_clock(
        &mut self,
        pending: &mut Option<VideoFrame>,
        audio_pos_secs: f64,
    ) -> Option<VideoFrame> {
        let mut latest_due: Option<VideoFrame> = None;

        // First check any previously held future frame.
        if let Some(held) = pending.as_ref() {
            if held.pts_secs <= audio_pos_secs + 0.035 {
                latest_due = pending.take();
            } else {
                return None;
            }
        }

        // Drain channel up to the newest frame that is due right now.
        while let Ok(frame) = self.rx.try_recv() {
            if frame.pts_secs <= audio_pos_secs + 0.035 {
                latest_due = Some(frame);
            } else {
                *pending = Some(frame);
                break;
            }
        }

        latest_due
    }
}

impl Drop for VideoStreamHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

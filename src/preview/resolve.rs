//! Media stream resolution for `tunr preview`: resolves remote URLs via `yt-dlp --dump-single-json`
//! and probes local audio/video files via `ffprobe` (with Symphonia fallback).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::error::{Result, TunrError};
use crate::preview::PreviewResolution;
use crate::ytdlp::{self, ToolEnv};

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(30);
const FFPROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 512 * 1024;

const FORMAT_AUDIO_ONLY: &str = "bestaudio[protocol^=http]/bestaudio/best";

fn format_selector_for_resolution(res: PreviewResolution) -> String {
    let h = res.height();
    format!(
        "bestvideo[height<={h}][protocol^=http]+bestaudio[protocol^=http]/best[height<={h}][protocol^=http]/bestvideo[height<={h}]+bestaudio/best[height<={h}]/bestaudio/best"
    )
}

/// Pre-resolved video stream variant for a specific resolution tier (`360p`, `480p`, `720p`).
#[derive(Debug, Clone, PartialEq)]
pub struct VideoVariant {
    pub source: StreamSource,
    pub actual_height: Option<u32>,
    pub aspect: f64,
}

/// Cached per-tier video streams extracted from a single `yt-dlp --dump-single-json` response,
/// enabling instant TUI resolution switching without re-running `yt-dlp`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoVariants {
    pub p360: Option<VideoVariant>,
    pub p480: Option<VideoVariant>,
    pub p720: Option<VideoVariant>,
}

impl VideoVariants {
    pub fn get(&self, res: PreviewResolution) -> Option<&VideoVariant> {
        match res {
            PreviewResolution::P360 => self
                .p360
                .as_ref()
                .or(self.p480.as_ref())
                .or(self.p720.as_ref()),
            PreviewResolution::P480 => self
                .p480
                .as_ref()
                .or(self.p360.as_ref())
                .or(self.p720.as_ref()),
            PreviewResolution::P720 => self
                .p720
                .as_ref()
                .or(self.p480.as_ref())
                .or(self.p360.as_ref()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.p360.is_none() && self.p480.is_none() && self.p720.is_none()
    }
}

/// Resolved input location and optional HTTP headers for `ffmpeg`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamSource {
    pub location: String,
    pub headers: Vec<(String, String)>,
    pub is_local_file: bool,
}

impl StreamSource {
    /// Format HTTP headers into the CRLF-delimited string expected by `ffmpeg -headers`,
    /// sanitizing control characters and skipping hop-by-hop / encoding headers.
    pub fn ffmpeg_headers_arg(&self) -> Option<String> {
        format_ffmpeg_headers(&self.headers)
    }
}

/// Complete resolved media descriptor ready for [`crate::preview::engine`].
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewMedia {
    pub title: String,
    pub channel: Option<String>,
    pub duration_secs: Option<f64>,
    pub is_live: bool,
    pub seekable: bool,
    pub audio_source: StreamSource,
    pub video_source: Option<StreamSource>,
    pub video_variants: VideoVariants,
    pub video_aspect: f64,
    /// Original remote URL kept for `yt-dlp -o -` pipe fallback if direct HTTP open fails.
    pub fallback_url: Option<String>,
}

impl PreviewMedia {
    /// Return the best resolved video stream source and aspect ratio for `resolution`.
    pub fn video_for_resolution(&self, resolution: PreviewResolution) -> Option<(&StreamSource, f64, Option<u32>)> {
        if let Some(variant) = self.video_variants.get(resolution) {
            Some((&variant.source, variant.aspect, variant.actual_height))
        } else {
            self.video_source
                .as_ref()
                .map(|src| (src, self.video_aspect, None))
        }
    }
}

/// Sanitize and format HTTP headers as `"Key: Value\r\n..."` for `ffmpeg -headers`.
pub fn format_ffmpeg_headers(headers: &[(String, String)]) -> Option<String> {
    let mut out = String::new();
    for (k, v) in headers {
        let key: String = k
            .chars()
            .filter(|&c| c != '\r' && c != '\n' && c != '\0')
            .collect();
        let key = key.trim();
        if key.is_empty()
            || key.eq_ignore_ascii_case("accept-encoding")
            || key.eq_ignore_ascii_case("connection")
            || key.eq_ignore_ascii_case("host")
            || key.eq_ignore_ascii_case("content-length")
        {
            continue;
        }
        let val: String = v
            .chars()
            .filter(|&c| c != '\r' && c != '\n' && c != '\0')
            .collect();
        out.push_str(key);
        out.push_str(": ");
        out.push_str(val.trim());
        out.push_str("\r\n");
    }
    (!out.is_empty()).then_some(out)
}

/// Resolve a remote media URL (via `yt-dlp`) or local file path (via `ffprobe` / Symphonia).
pub async fn resolve_preview_target(
    target: &str,
    want_video: bool,
    resolution: PreviewResolution,
) -> Result<PreviewMedia> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(TunrError::InvalidArg(
            "preview target URL or file path cannot be empty".to_string(),
        ));
    }

    let env = ToolEnv::from_system();
    if !trimmed.contains("://") && Path::new(trimmed).exists() {
        return resolve_local_file(Path::new(trimmed), want_video, &env).await;
    }

    resolve_remote_url(trimmed, want_video, resolution, &env).await
}

async fn resolve_local_file(
    path: &Path,
    want_video: bool,
    env: &ToolEnv,
) -> Result<PreviewMedia> {
    if !path.is_file() {
        return Err(TunrError::InvalidArg(format!(
            "preview path is not a regular file: {}",
            path.display()
        )));
    }
    let abs = crate::platform::canonicalize_clean(path).unwrap_or_else(|_| path.to_path_buf());
    let fallback_title = abs
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| abs.display().to_string());

    let mut title = fallback_title;
    let mut channel: Option<String> = None;
    let mut duration_secs: Option<f64> = None;
    let mut has_video = false;
    let mut video_aspect = 16.0 / 9.0;

    if let Some(ffprobe_bin) = ytdlp::find_ffprobe(env) {
        let args = vec![
            OsString::from("-v"),
            OsString::from("quiet"),
            OsString::from("-print_format"),
            OsString::from("json"),
            OsString::from("-show_format"),
            OsString::from("-show_streams"),
            abs.as_os_str().to_os_string(),
        ];
        if let Ok(bytes) = run_command_stdout(&ffprobe_bin, &args, FFPROBE_TIMEOUT).await
            && let Ok(parsed) = parse_ffprobe_json(&bytes)
        {
            if let Some(t) = parsed.title {
                title = t;
            }
            channel = parsed.artist;
            duration_secs = parsed.duration_secs;
            has_video = parsed.has_video;
            if let Some(aspect) = parsed.video_aspect {
                video_aspect = aspect;
            }
        }
    } else {
        let probe_path = abs.clone();
        if let Ok(Ok(probe)) =
            tokio::task::spawn_blocking(move || crate::audio::probe_track(&probe_path)).await
        {
            if let Some(t) = probe.title {
                title = t;
            }
            channel = probe.artist;
            duration_secs = probe.duration_secs;
        }
        has_video = is_likely_video_extension(&abs);
    }

    let source = StreamSource {
        location: abs.to_string_lossy().into_owned(),
        headers: Vec::new(),
        is_local_file: true,
    };

    let video_source = (want_video && has_video).then_some(source.clone());
    let video_variants = if let Some(vsrc) = &video_source {
        let variant = VideoVariant {
            source: vsrc.clone(),
            actual_height: None,
            aspect: video_aspect,
        };
        VideoVariants {
            p360: Some(variant.clone()),
            p480: Some(variant.clone()),
            p720: Some(variant),
        }
    } else {
        VideoVariants::default()
    };

    Ok(PreviewMedia {
        title,
        channel,
        duration_secs,
        is_live: false,
        seekable: true,
        audio_source: source,
        video_source,
        video_variants,
        video_aspect,
        fallback_url: None,
    })
}

fn is_likely_video_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "flv" | "ts"
            )
        })
}

async fn resolve_remote_url(
    url: &str,
    want_video: bool,
    resolution: PreviewResolution,
    env: &ToolEnv,
) -> Result<PreviewMedia> {
    let yt_dlp_bin = ytdlp::find_yt_dlp(env)?;
    let js_runtime = ytdlp::detect_js_runtime(env);
    let format_spec = if want_video {
        format_selector_for_resolution(resolution)
    } else {
        FORMAT_AUDIO_ONLY.to_string()
    };

    let mut args = vec![
        OsString::from("--no-playlist"),
        OsString::from("--dump-single-json"),
        OsString::from("--no-warnings"),
        OsString::from("-f"),
        OsString::from(format_spec),
    ];
    if let Some(runtime) = js_runtime.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        args.push(OsString::from("--js-runtimes"));
        args.push(OsString::from(runtime));
    }
    args.push(OsString::from("--"));
    args.push(OsString::from(url));

    let stdout = run_command_stdout(&yt_dlp_bin, &args, RESOLVE_TIMEOUT).await?;
    parse_ytdlp_preview_json(&stdout, url, want_video, resolution)
}

async fn run_command_stdout(
    binary: &Path,
    args: &[OsString],
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut cmd = ytdlp::command_for_binary(binary, args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|err| TunrError::Audio(format!("failed to start {}: {err}", binary.display())))?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| TunrError::Audio("missing stdout pipe".to_string()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| TunrError::Audio("missing stderr pipe".to_string()))?;

    let run = async {
        let (out_res, err_res, status_res) = tokio::join!(
            read_bounded(stdout_pipe, MAX_JSON_BYTES, true),
            read_bounded(stderr_pipe, MAX_STDERR_BYTES, false),
            child.wait()
        );
        let stdout = out_res?;
        let stderr = err_res.unwrap_or_default();
        let status = status_res?;
        Ok::<_, std::io::Error>((stdout, stderr, status))
    };

    let (stdout, stderr, status) = match tokio::time::timeout(timeout, run).await {
        Ok(res) => res?,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(TunrError::Audio(format!(
                "{} timed out after {}s",
                binary.display(),
                timeout.as_secs()
            )));
        }
    };

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr);
        let detail = ytdlp::extract_diagnostic_line(&stderr_text)
            .unwrap_or_else(|| format!("exited with {status}"));
        return Err(TunrError::Audio(format!(
            "failed to resolve stream: {detail}"
        )));
    }

    Ok(stdout)
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
    fail_on_overflow: bool,
) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let remaining = max_bytes.saturating_sub(buf.len());
        if n > remaining {
            if fail_on_overflow {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("metadata exceeded {max_bytes} byte limit"),
                ));
            }
            if remaining > 0 {
                buf.extend_from_slice(&chunk[..remaining]);
            }
            continue;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

// ---------------------------------------------------------------------------
// JSON parsers (`yt-dlp` and `ffprobe`)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RawYtdlpInfo {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    uploader: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    is_live: Option<bool>,
    #[serde(default)]
    live_status: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    vcodec: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    http_headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    requested_formats: Option<Vec<RawYtdlpFormat>>,
    #[serde(default)]
    formats: Option<Vec<RawYtdlpFormat>>,
}

#[derive(Debug, Deserialize)]
struct RawYtdlpFormat {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    vcodec: Option<String>,
    #[serde(default)]
    acodec: Option<String>,
    #[serde(default)]
    protocol: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    tbr: Option<f64>,
    #[serde(default)]
    http_headers: Option<BTreeMap<String, String>>,
}

fn codec_present(codec: Option<&str>) -> bool {
    codec
        .map(str::trim)
        .is_some_and(|c| !c.is_empty() && !c.eq_ignore_ascii_case("none"))
}

fn map_headers(
    primary: Option<&BTreeMap<String, String>>,
    fallback: Option<&BTreeMap<String, String>>,
) -> Vec<(String, String)> {
    let source = primary.or(fallback);
    source
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

fn compute_aspect(width: Option<u32>, height: Option<u32>) -> Option<f64> {
    let (w, h) = (width?, height?);
    if w == 0 || h == 0 {
        return None;
    }
    let ratio = f64::from(w) / f64::from(h);
    Some(ratio.clamp(0.25, 4.0))
}

fn select_best_video_variant_for_cap(
    formats: &[RawYtdlpFormat],
    top_headers: Option<&BTreeMap<String, String>>,
    default_aspect: f64,
    max_height: u32,
) -> Option<VideoVariant> {
    let mut best: Option<((u8, u32, u32), VideoVariant)> = None;

    for fmt in formats {
        let Some(url) = fmt.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) else {
            continue;
        };
        if !codec_present(fmt.vcodec.as_deref()) {
            continue;
        }
        let Some(height) = fmt.height.filter(|&h| h > 0 && h <= max_height) else {
            continue;
        };
        // Prefer direct HTTP/HTTPS progressive/DASH URLs over HLS manifests for fast seeking.
        let proto_rank: u8 = match fmt.protocol.as_deref() {
            Some("https" | "http") => 2,
            Some(p) if p.starts_with("http") => 1,
            None if url.starts_with("http://") || url.starts_with("https://") => 2,
            _ => 0,
        };
        let tbr_rank = fmt
            .tbr
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v * 10.0) as u32)
            .unwrap_or(0);
        let score = (proto_rank, height, tbr_rank);

        if best.as_ref().is_none_or(|(prev, _)| score > *prev) {
            let aspect = compute_aspect(fmt.width, Some(height)).unwrap_or(default_aspect);
            best = Some((
                score,
                VideoVariant {
                    source: StreamSource {
                        location: url.to_string(),
                        headers: map_headers(fmt.http_headers.as_ref(), top_headers),
                        is_local_file: false,
                    },
                    actual_height: Some(height),
                    aspect,
                },
            ));
        }
    }

    best.map(|(_, v)| v)
}

/// Parse `yt-dlp --dump-single-json` output into a [`PreviewMedia`] descriptor,
/// populating 360p / 480p / 720p video stream variants whenever `formats` is present.
pub fn parse_ytdlp_preview_json(
    json_bytes: &[u8],
    original_url: &str,
    want_video: bool,
    resolution: PreviewResolution,
) -> Result<PreviewMedia> {
    let raw: RawYtdlpInfo = serde_json::from_slice(json_bytes).map_err(|err| {
        TunrError::Audio(format!("failed to parse yt-dlp stream metadata: {err}"))
    })?;

    let title = raw
        .title
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| original_url.to_string());
    let channel = raw
        .channel
        .or(raw.uploader)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let is_live =
        raw.is_live.unwrap_or(false) || raw.live_status.as_deref() == Some("is_live");
    let duration_secs = if is_live {
        None
    } else {
        raw.duration.filter(|d| d.is_finite() && *d > 0.0)
    };

    let mut audio_source: Option<StreamSource> = None;
    let mut video_source: Option<StreamSource> = None;
    let mut video_aspect = compute_aspect(raw.width, raw.height).unwrap_or(16.0 / 9.0);

    if let Some(formats) = raw.requested_formats.as_deref()
        && !formats.is_empty()
    {
        for fmt in formats {
            let Some(fmt_url) = fmt
                .url
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
            else {
                continue;
            };
            let has_v = codec_present(fmt.vcodec.as_deref());
            let has_a = codec_present(fmt.acodec.as_deref());
            let src = StreamSource {
                location: fmt_url.to_string(),
                headers: map_headers(fmt.http_headers.as_ref(), raw.http_headers.as_ref()),
                is_local_file: false,
            };

            if has_a && audio_source.is_none() {
                audio_source = Some(src.clone());
            }
            if want_video && has_v && video_source.is_none() {
                if let Some(a) = compute_aspect(fmt.width, fmt.height) {
                    video_aspect = a;
                }
                video_source = Some(src);
            }
        }
        // Fallback if codecs were omitted/unknown on a requested format.
        if audio_source.is_none()
            && let Some(last) = formats.last()
            && let Some(u) = last.url.as_deref().map(str::trim).filter(|u| !u.is_empty())
        {
            audio_source = Some(StreamSource {
                location: u.to_string(),
                headers: map_headers(last.http_headers.as_ref(), raw.http_headers.as_ref()),
                is_local_file: false,
            });
        }
    } else if let Some(top_url) = raw.url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        let src = StreamSource {
            location: top_url.to_string(),
            headers: map_headers(raw.http_headers.as_ref(), None),
            is_local_file: false,
        };
        let has_v = codec_present(raw.vcodec.as_deref())
            || (raw.width.unwrap_or(0) > 0 && raw.height.unwrap_or(0) > 0);
        audio_source = Some(src.clone());
        if want_video && has_v {
            video_source = Some(src);
        }
    }

    let mut video_variants = VideoVariants::default();
    if want_video && let Some(all_formats) = raw.formats.as_deref() {
        video_variants.p360 = select_best_video_variant_for_cap(
            all_formats,
            raw.http_headers.as_ref(),
            video_aspect,
            360,
        );
        video_variants.p480 = select_best_video_variant_for_cap(
            all_formats,
            raw.http_headers.as_ref(),
            video_aspect,
            480,
        );
        video_variants.p720 = select_best_video_variant_for_cap(
            all_formats,
            raw.http_headers.as_ref(),
            video_aspect,
            720,
        );
    }

    // Prefer the variant matching the requested resolution if `formats` populated it.
    if let Some(chosen) = video_variants.get(resolution) {
        video_source = Some(chosen.source.clone());
        video_aspect = chosen.aspect;
    }

    let audio_source = audio_source.ok_or_else(|| {
        TunrError::Audio(format!(
            "yt-dlp returned no playable stream URL for '{original_url}'"
        ))
    })?;

    Ok(PreviewMedia {
        title,
        channel,
        duration_secs,
        is_live,
        seekable: !is_live,
        audio_source,
        video_source,
        video_variants,
        video_aspect,
        fallback_url: Some(original_url.to_string()),
    })
}

#[derive(Debug, Default)]
struct FfprobeSummary {
    title: Option<String>,
    artist: Option<String>,
    duration_secs: Option<f64>,
    has_video: bool,
    video_aspect: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RawFfprobe {
    #[serde(default)]
    streams: Vec<RawFfprobeStream>,
    #[serde(default)]
    format: Option<RawFfprobeFormat>,
}

#[derive(Debug, Deserialize)]
struct RawFfprobeStream {
    #[serde(default)]
    codec_type: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    disposition: Option<RawFfprobeDisposition>,
}

#[derive(Debug, Deserialize)]
struct RawFfprobeDisposition {
    #[serde(default)]
    attached_pic: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct RawFfprobeFormat {
    #[serde(default)]
    duration: Option<String>,
    #[serde(default)]
    tags: Option<BTreeMap<String, String>>,
}

fn parse_ffprobe_json(bytes: &[u8]) -> Result<FfprobeSummary> {
    let raw: RawFfprobe = serde_json::from_slice(bytes)?;
    let mut summary = FfprobeSummary::default();

    for stream in &raw.streams {
        let is_video = stream.codec_type.as_deref() == Some("video");
        let is_attached_pic = stream
            .disposition
            .as_ref()
            .and_then(|d| d.attached_pic)
            .unwrap_or(0)
            != 0;
        if is_video && !is_attached_pic {
            summary.has_video = true;
            if summary.video_aspect.is_none() {
                summary.video_aspect = compute_aspect(stream.width, stream.height);
            }
        }
    }

    if let Some(fmt) = raw.format {
        summary.duration_secs = fmt
            .duration
            .as_deref()
            .and_then(|d| d.parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d > 0.0);
        if let Some(tags) = fmt.tags {
            for (k, v) in tags {
                let val = v.trim();
                if val.is_empty() {
                    continue;
                }
                if k.eq_ignore_ascii_case("title") && summary.title.is_none() {
                    summary.title = Some(val.to_string());
                } else if (k.eq_ignore_ascii_case("artist") || k.eq_ignore_ascii_case("album_artist"))
                    && summary.artist.is_none()
                {
                    summary.artist = Some(val.to_string());
                }
            }
        }
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_split_video_and_audio_requested_formats() {
        let json = br#"{
            "title": "Synthwave Live",
            "channel": "Retro Station",
            "duration": 215.5,
            "is_live": false,
            "requested_formats": [
                {
                    "url": "https://cdn.example/video.mp4",
                    "vcodec": "avc1.42001E",
                    "acodec": "none",
                    "width": 640,
                    "height": 360,
                    "http_headers": {
                        "User-Agent": "Mozilla/5.0",
                        "Accept-Encoding": "gzip"
                    }
                },
                {
                    "url": "https://cdn.example/audio.webm",
                    "vcodec": "none",
                    "acodec": "opus",
                    "http_headers": {
                        "User-Agent": "Mozilla/5.0"
                    }
                }
            ]
        }"#;

        let media = parse_ytdlp_preview_json(
            json,
            "https://youtu.be/abc",
            true,
            PreviewResolution::P360,
        )
        .unwrap();
        assert_eq!(media.title, "Synthwave Live");
        assert_eq!(media.channel.as_deref(), Some("Retro Station"));
        assert_eq!(media.duration_secs, Some(215.5));
        assert!(media.seekable);
        assert_eq!(media.audio_source.location, "https://cdn.example/audio.webm");
        let vid = media.video_source.as_ref().unwrap();
        assert_eq!(vid.location, "https://cdn.example/video.mp4");
        assert!((media.video_aspect - (640.0 / 360.0)).abs() < 1e-6);

        // Hop-by-hop Accept-Encoding header is stripped while User-Agent stays.
        let hdrs = vid.ffmpeg_headers_arg().unwrap();
        assert!(hdrs.contains("User-Agent: Mozilla/5.0\r\n"));
        assert!(!hdrs.to_ascii_lowercase().contains("accept-encoding"));
    }

    #[test]
    fn parses_audio_only_and_live_streams_accurately() {
        let sc = br#"{
            "title": "Chill Track",
            "uploader": "Beatmaker",
            "duration": 180.0,
            "url": "https://sc.example/stream.mp3",
            "vcodec": "none",
            "acodec": "mp3"
        }"#;
        let media = parse_ytdlp_preview_json(
            sc,
            "https://soundcloud.com/x",
            true,
            PreviewResolution::P360,
        )
        .unwrap();
        assert!(media.video_source.is_none());
        assert_eq!(media.audio_source.location, "https://sc.example/stream.mp3");
        assert!(media.seekable);

        let live = br#"{
            "title": "24/7 Lofi Radio",
            "live_status": "is_live",
            "url": "https://cdn.example/live.m3u8",
            "vcodec": "avc1",
            "acodec": "mp4a",
            "width": 1280,
            "height": 720
        }"#;
        let live_media = parse_ytdlp_preview_json(
            live,
            "https://youtu.be/live",
            true,
            PreviewResolution::P720,
        )
        .unwrap();
        assert!(live_media.is_live);
        assert!(!live_media.seekable);
        assert_eq!(live_media.duration_secs, None);
        assert!(live_media.video_source.is_some());
    }

    #[test]
    fn extracts_360_480_720_video_variants_from_formats_list() {
        let json = br#"{
            "title": "Multi-Res Video",
            "duration": 100.0,
            "requested_formats": [
                {"url": "https://cdn.example/v360.mp4", "vcodec": "avc1", "acodec": "none", "width": 640, "height": 360},
                {"url": "https://cdn.example/audio.webm", "vcodec": "none", "acodec": "opus"}
            ],
            "formats": [
                {"url": "https://cdn.example/v360.mp4", "vcodec": "avc1", "acodec": "none", "protocol": "https", "width": 640, "height": 360, "tbr": 400.0},
                {"url": "https://cdn.example/v480.mp4", "vcodec": "avc1", "acodec": "none", "protocol": "https", "width": 854, "height": 480, "tbr": 800.0},
                {"url": "https://cdn.example/v720.mp4", "vcodec": "avc1", "acodec": "none", "protocol": "https", "width": 1280, "height": 720, "tbr": 1800.0},
                {"url": "https://cdn.example/v1080.mp4", "vcodec": "avc1", "acodec": "none", "protocol": "https", "width": 1920, "height": 1080, "tbr": 3500.0}
            ]
        }"#;

        let media = parse_ytdlp_preview_json(
            json,
            "https://youtu.be/multi",
            true,
            PreviewResolution::P720,
        )
        .unwrap();
        assert_eq!(
            media.video_for_resolution(PreviewResolution::P360).unwrap().0.location,
            "https://cdn.example/v360.mp4"
        );
        assert_eq!(
            media.video_for_resolution(PreviewResolution::P480).unwrap().0.location,
            "https://cdn.example/v480.mp4"
        );
        assert_eq!(
            media.video_for_resolution(PreviewResolution::P720).unwrap().0.location,
            "https://cdn.example/v720.mp4"
        );
        assert_eq!(
            media.video_source.as_ref().unwrap().location,
            "https://cdn.example/v720.mp4"
        );
    }

    #[test]
    fn ffprobe_ignores_attached_cover_art_pictures() {
        let json = br#"{
            "streams": [
                {"codec_type": "audio"},
                {"codec_type": "video", "width": 500, "height": 500, "disposition": {"attached_pic": 1}}
            ],
            "format": {
                "duration": "123.45",
                "tags": {"title": "Audio Only Song", "artist": "Artist Name"}
            }
        }"#;
        let summary = parse_ffprobe_json(json).unwrap();
        assert!(!summary.has_video);
        assert_eq!(summary.title.as_deref(), Some("Audio Only Song"));
        assert_eq!(summary.artist.as_deref(), Some("Artist Name"));
        assert_eq!(summary.duration_secs, Some(123.45));
    }

    #[test]
    fn format_ffmpeg_headers_strips_crlf_injection() {
        let headers = vec![(
            "User-Agent".to_string(),
            "Safe\r\nX-Injected: evil".to_string(),
        )];
        let formatted = format_ffmpeg_headers(&headers).unwrap();
        assert_eq!(formatted, "User-Agent: SafeX-Injected: evil\r\n");
    }
}

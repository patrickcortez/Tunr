//! Safe Rust host API wrappers for Tunr plugins.

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::fmt;
use std::path::PathBuf;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::abi::*;
use crate::protocol::*;

/// Log severity passed to [`Host::log`] / [`Context::log`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

impl LogLevel {
    pub const fn to_abi(self) -> u32 {
        match self {
            Self::Error => TUNR_LOG_ERROR,
            Self::Warn => TUNR_LOG_WARN,
            Self::Info => TUNR_LOG_INFO,
            Self::Debug => TUNR_LOG_DEBUG,
        }
    }
}

/// Error type returned by plugin handlers and host API calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginError {
    pub code: i32,
    pub message: String,
}

impl PluginError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            code: TUNR_ERR_GENERIC,
            message: message.into(),
        }
    }

    pub fn with_code(code: i32, message: impl Into<String>) -> Self {
        Self {
            code: if code == TUNR_OK { TUNR_ERR_GENERIC } else { code },
            message: message.into(),
        }
    }

    pub fn invalid_arg(message: impl Into<String>) -> Self {
        Self::with_code(TUNR_ERR_INVALID_ARG, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::with_code(TUNR_ERR_NOT_FOUND, message)
    }
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PluginError {}

impl From<String> for PluginError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for PluginError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

impl From<std::io::Error> for PluginError {
    fn from(err: std::io::Error) -> Self {
        Self::with_code(TUNR_ERR_IO, err.to_string())
    }
}

impl From<serde_json::Error> for PluginError {
    fn from(err: serde_json::Error) -> Self {
        Self::with_code(TUNR_ERR_GENERIC, format!("JSON error: {err}"))
    }
}

pub type PluginResult<T> = std::result::Result<T, PluginError>;

/// RAII wrapper ensuring host-allocated [`TunrHostBuffer`]s are freed by the host allocator.
struct OwnedHostBuffer {
    buf: TunrHostBuffer,
    free_fn: unsafe extern "C" fn(TunrHostBuffer),
}

impl OwnedHostBuffer {
    fn as_slice(&self) -> &[u8] {
        if self.buf.ptr.is_null() || self.buf.len == 0 {
            return &[];
        }
        // SAFETY: Host guaranteed `buf.ptr` points to `buf.len` valid initialized bytes
        // until `free_buffer` is called in `Drop`.
        unsafe { std::slice::from_raw_parts(self.buf.ptr, self.buf.len) }
    }

    fn to_string_lossy(&self) -> String {
        String::from_utf8_lossy(self.as_slice()).into_owned()
    }
}

impl Drop for OwnedHostBuffer {
    fn drop(&mut self) {
        if !self.buf.ptr.is_null() {
            let buf = std::mem::replace(&mut self.buf, TunrHostBuffer::empty());
            // SAFETY: `buf` was allocated by the host and has not yet been freed.
            unsafe {
                (self.free_fn)(buf);
            }
        }
    }
}

/// Safe handle to the Tunr host callback vtable.
#[derive(Copy, Clone)]
pub struct Host<'a> {
    api: &'a TunrHostApi,
}

impl<'a> Host<'a> {
    /// Construct a [`Host`] handle from a raw pointer provided by Tunr.
    ///
    /// # Safety
    /// `ptr` must point to a valid [`TunrHostApi`] with `abi_version == TUNR_PLUGIN_ABI_VERSION`
    /// that outlives `'a`.
    pub unsafe fn from_raw(ptr: *const TunrHostApi) -> PluginResult<Self> {
        if ptr.is_null() {
            return Err(PluginError::new("null TunrHostApi pointer"));
        }
        // SAFETY: Caller guarantees `ptr` points to a valid `TunrHostApi` for `'a`.
        let api = unsafe { &*ptr };
        if api.abi_version != TUNR_PLUGIN_ABI_VERSION
            || api.struct_size < std::mem::size_of::<TunrHostApi>()
        {
            return Err(PluginError::new(format!(
                "incompatible host ABI v{} (expected v{})",
                api.abi_version, TUNR_PLUGIN_ABI_VERSION
            )));
        }
        Ok(Self { api })
    }

    /// Record a formatted error message on the host (used automatically by `export_plugin!`).
    pub fn set_error(&self, msg: &str) {
        // SAFETY: `self.api.host_ctx` is valid for the lifetime of `self.api`; `msg` bytes are borrowed only for this call.
        unsafe {
            (self.api.set_error)(self.api.host_ctx, msg.as_ptr(), msg.len());
        }
    }

    /// Emit a log line via the host.
    pub fn log(&self, level: LogLevel, msg: &str) {
        // SAFETY: `self.api.host_ctx` is valid and `msg` is borrowed only during the call.
        unsafe {
            (self.api.log)(self.api.host_ctx, level.to_abi(), msg.as_ptr(), msg.len());
        }
    }

    /// Invoke a raw host RPC operation using JSON request/response payloads.
    pub fn call_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        op: &str,
        req: &Req,
    ) -> PluginResult<Resp> {
        let req_bytes = serde_json::to_vec(req)?;
        let mut out_resp = TunrHostBuffer::empty();
        let mut out_err = TunrHostBuffer::empty();

        // SAFETY: All pointers are valid for the duration of the FFI call; any returned buffers
        // are immediately wrapped in `OwnedHostBuffer` so they are always freed via `free_buffer`.
        let status = unsafe {
            (self.api.call)(
                self.api.host_ctx,
                op.as_ptr(),
                op.len(),
                req_bytes.as_ptr(),
                req_bytes.len(),
                &mut out_resp,
                &mut out_err,
            )
        };

        let resp_guard = OwnedHostBuffer {
            buf: out_resp,
            free_fn: self.api.free_buffer,
        };
        let err_guard = OwnedHostBuffer {
            buf: out_err,
            free_fn: self.api.free_buffer,
        };

        if status != TUNR_OK {
            let msg = if err_guard.buf.is_empty() {
                format!("host API call '{op}' failed with status {status}")
            } else {
                err_guard.to_string_lossy()
            };
            return Err(PluginError::with_code(status, msg));
        }

        let parsed = serde_json::from_slice::<Resp>(resp_guard.as_slice())?;
        Ok(parsed)
    }

    pub fn version(&self) -> PluginResult<HostVersion> {
        self.call_json(OP_HOST_VERSION, &serde_json::json!({}))
    }

    pub fn paths(&self) -> PluginResult<HostPaths> {
        self.call_json(OP_PATHS_GET, &serde_json::json!({}))
    }

    pub fn library(&self) -> LibraryClient<'a> {
        LibraryClient { host: *self }
    }

    pub fn playback(&self) -> PlaybackClient<'a> {
        PlaybackClient { host: *self }
    }

    pub fn config(&self) -> ConfigClient<'a> {
        ConfigClient { host: *self }
    }
}

/// Safe parsed invocation context passed to Rust plugin command handlers.
pub struct Context<'a> {
    command_name: String,
    raw_args: Vec<String>,
    parsed_args: BTreeMap<String, (bool, Vec<String>)>,
    host: Host<'a>,
}

impl<'a> Context<'a> {
    /// Build a safe [`Context`] from a raw [`TunrCommandContext`] pointer.
    ///
    /// # Safety
    /// `raw` must point to a valid [`TunrCommandContext`] whose pointers remain valid for this call.
    pub unsafe fn from_raw(raw: *const TunrCommandContext) -> PluginResult<Self> {
        if raw.is_null() {
            return Err(PluginError::new("null TunrCommandContext pointer"));
        }
        // SAFETY: Caller guarantees `raw` is non-null and valid.
        let ctx = unsafe { &*raw };
        if ctx.abi_version != TUNR_PLUGIN_ABI_VERSION
            || ctx.struct_size < std::mem::size_of::<TunrCommandContext>()
        {
            return Err(PluginError::new(format!(
                "incompatible command context ABI v{} (expected v{})",
                ctx.abi_version, TUNR_PLUGIN_ABI_VERSION
            )));
        }

        // SAFETY: `ctx.host` is provided by the host and valid for `'a`.
        let host = unsafe { Host::from_raw(ctx.host)? };
        // SAFETY: `ctx.command_name` is a NUL-terminated UTF-8 C string from the host.
        let command_name = unsafe { c_str_to_string(ctx.command_name) }.unwrap_or_default();

        let mut raw_args = Vec::with_capacity(ctx.raw_args_len);
        if !ctx.raw_args.is_null() && ctx.raw_args_len > 0 {
            // SAFETY: Host provides `raw_args_len` C string pointers.
            let slice = unsafe { std::slice::from_raw_parts(ctx.raw_args, ctx.raw_args_len) };
            for &ptr in slice {
                if let Some(s) = unsafe { c_str_to_string(ptr) } {
                    raw_args.push(s);
                }
            }
        }

        let mut parsed_args = BTreeMap::new();
        if !ctx.parsed_args.is_null() && ctx.parsed_args_len > 0 {
            // SAFETY: Host provides `parsed_args_len` `TunrParsedArg` entries.
            let entries =
                unsafe { std::slice::from_raw_parts(ctx.parsed_args, ctx.parsed_args_len) };
            for entry in entries {
                let Some(name) = (unsafe { c_str_to_string(entry.name) }) else {
                    continue;
                };
                let mut values = Vec::with_capacity(entry.values_len);
                if !entry.values.is_null() && entry.values_len > 0 {
                    // SAFETY: Host provides `values_len` C string pointers.
                    let val_slice =
                        unsafe { std::slice::from_raw_parts(entry.values, entry.values_len) };
                    for &vptr in val_slice {
                        if let Some(v) = unsafe { c_str_to_string(vptr) } {
                            values.push(v);
                        }
                    }
                }
                parsed_args.insert(name, (entry.present, values));
            }
        }

        Ok(Self {
            command_name,
            raw_args,
            parsed_args,
            host,
        })
    }

    pub fn command_name(&self) -> &str {
        &self.command_name
    }

    /// Raw arguments passed after the subcommand name.
    pub fn raw_args(&self) -> &[String] {
        &self.raw_args
    }

    /// Return `true` if a declared flag or option/positional argument was provided.
    pub fn flag(&self, name: &str) -> bool {
        self.parsed_args.get(name).is_some_and(|(present, _)| *present)
    }

    /// Return the first parsed value for a declared option or positional argument.
    pub fn arg(&self, name: &str) -> Option<&str> {
        self.parsed_args
            .get(name)
            .and_then(|(_, vals)| vals.first().map(String::as_str))
    }

    /// Return all parsed values for a repeatable/multi-value argument.
    pub fn args(&self, name: &str) -> &[String] {
        self.parsed_args
            .get(name)
            .map(|(_, vals)| vals.as_slice())
            .unwrap_or(&[])
    }

    pub fn host(&self) -> Host<'a> {
        self.host
    }

    pub fn host_version(&self) -> PluginResult<HostVersion> {
        self.host.version()
    }

    pub fn paths(&self) -> PluginResult<HostPaths> {
        self.host.paths()
    }

    pub fn library(&self) -> LibraryClient<'a> {
        self.host.library()
    }

    pub fn playback(&self) -> PlaybackClient<'a> {
        self.host.playback()
    }

    pub fn config(&self) -> ConfigClient<'a> {
        self.host.config()
    }

    pub fn log(&self, level: LogLevel, msg: &str) {
        self.host.log(level, msg);
    }
}

/// Typed client for reading and mutating the Tunr music library.
#[derive(Copy, Clone)]
pub struct LibraryClient<'a> {
    host: Host<'a>,
}

impl<'a> LibraryClient<'a> {
    pub fn load(&self) -> PluginResult<LibraryDto> {
        self.host.call_json(OP_LIBRARY_LOAD, &serde_json::json!({}))
    }

    pub fn list_songs(&self) -> PluginResult<Vec<SongDto>> {
        self.host
            .call_json(OP_LIBRARY_LIST_SONGS, &serde_json::json!({}))
    }

    pub fn list_playlists(&self) -> PluginResult<Vec<PlaylistDto>> {
        self.host
            .call_json(OP_LIBRARY_LIST_PLAYLISTS, &serde_json::json!({}))
    }

    pub fn add_files(
        &self,
        path: impl Into<PathBuf>,
        folder: bool,
        playlist_name: Option<String>,
    ) -> PluginResult<AddSummaryDto> {
        self.host.call_json(
            OP_LIBRARY_ADD_FILES,
            &AddFilesRequest {
                path: path.into(),
                folder,
                playlist_name,
            },
        )
    }

    pub fn add_existing_song(
        &self,
        query: impl Into<String>,
        playlist_name: impl Into<String>,
    ) -> PluginResult<AddSummaryDto> {
        self.host.call_json(
            OP_LIBRARY_ADD_EXISTING_SONG,
            &AddExistingSongRequest {
                query: query.into(),
                playlist_name: playlist_name.into(),
            },
        )
    }

    pub fn create_playlist(
        &self,
        name: impl Into<String>,
        songs: Vec<String>,
    ) -> PluginResult<PlaylistDto> {
        self.host.call_json(
            OP_LIBRARY_CREATE_PLAYLIST,
            &CreatePlaylistRequest {
                name: name.into(),
                songs,
            },
        )
    }

    pub fn delete(
        &self,
        target: impl Into<String>,
        kind: TargetKindDto,
    ) -> PluginResult<DeleteOutcomeDto> {
        self.host.call_json(
            OP_LIBRARY_DELETE,
            &DeleteRequest {
                target: target.into(),
                kind,
            },
        )
    }

    pub fn update_workspace(&self) -> PluginResult<UpdateSummaryDto> {
        self.host
            .call_json(OP_LIBRARY_UPDATE_WORKSPACE, &serde_json::json!({}))
    }
}

/// Typed client for controlling the Tunr background playback daemon over IPC.
#[derive(Copy, Clone)]
pub struct PlaybackClient<'a> {
    host: Host<'a>,
}

impl<'a> PlaybackClient<'a> {
    pub fn status(&self) -> PluginResult<PlaybackStatusDto> {
        self.host
            .call_json(OP_PLAYBACK_STATUS, &serde_json::json!({}))
    }

    pub fn play(&self, req: &PlayRequestDto) -> PluginResult<PlaybackStatusDto> {
        self.host.call_json(OP_PLAYBACK_PLAY, req)
    }

    pub fn play_target(&self, req: &PlayTargetRequestDto) -> PluginResult<PlaybackStatusDto> {
        self.host.call_json(OP_PLAYBACK_PLAY_TARGET, req)
    }

    pub fn pause(&self) -> PluginResult<PlaybackStatusDto> {
        self.host
            .call_json(OP_PLAYBACK_PAUSE, &serde_json::json!({}))
    }

    pub fn resume(&self) -> PluginResult<PlaybackStatusDto> {
        self.host
            .call_json(OP_PLAYBACK_RESUME, &serde_json::json!({}))
    }

    pub fn toggle_pause(&self) -> PluginResult<PlaybackStatusDto> {
        self.host
            .call_json(OP_PLAYBACK_TOGGLE_PAUSE, &serde_json::json!({}))
    }

    pub fn stop(&self) -> PluginResult<PlaybackStatusDto> {
        self.host
            .call_json(OP_PLAYBACK_STOP, &serde_json::json!({}))
    }

    pub fn next(&self) -> PluginResult<PlaybackStatusDto> {
        self.host
            .call_json(OP_PLAYBACK_NEXT, &serde_json::json!({}))
    }

    pub fn prev(&self) -> PluginResult<PlaybackStatusDto> {
        self.host
            .call_json(OP_PLAYBACK_PREV, &serde_json::json!({}))
    }

    pub fn seek_relative(&self, seconds: f64) -> PluginResult<PlaybackStatusDto> {
        self.host
            .call_json(OP_PLAYBACK_SEEK_RELATIVE, &SeekRequestDto { seconds })
    }

    pub fn seek_absolute(&self, seconds: f64) -> PluginResult<PlaybackStatusDto> {
        self.host
            .call_json(OP_PLAYBACK_SEEK_ABSOLUTE, &SeekRequestDto { seconds })
    }

    pub fn set_volume(&self, volume: u8) -> PluginResult<PlaybackStatusDto> {
        self.host
            .call_json(OP_PLAYBACK_SET_VOLUME, &SetVolumeRequestDto { volume })
    }

    pub fn daemon_stop(&self) -> PluginResult<DaemonStopResponseDto> {
        self.host
            .call_json(OP_PLAYBACK_DAEMON_STOP, &serde_json::json!({}))
    }
}

/// Typed client for reading workspace configuration and persisting plugin-scoped JSON config.
#[derive(Copy, Clone)]
pub struct ConfigClient<'a> {
    host: Host<'a>,
}

impl<'a> ConfigClient<'a> {
    pub fn workspace(&self) -> PluginResult<WorkspaceConfigDto> {
        self.host
            .call_json(OP_CONFIG_WORKSPACE_GET, &serde_json::json!({}))
    }

    pub fn get_plugin_raw(&self) -> PluginResult<PluginConfigResponse> {
        self.host
            .call_json(OP_CONFIG_PLUGIN_GET, &serde_json::json!({}))
    }

    pub fn get_plugin<T: DeserializeOwned>(&self) -> PluginResult<Option<T>> {
        let resp = self.get_plugin_raw()?;
        if !resp.exists {
            return Ok(None);
        }
        Ok(Some(serde_json::from_value(resp.value)?))
    }

    pub fn set_plugin<T: Serialize>(&self, value: &T) -> PluginResult<()> {
        let json_val = serde_json::to_value(value)?;
        let _: serde_json::Value = self
            .host
            .call_json(OP_CONFIG_PLUGIN_SET, &SetPluginConfigRequest { value: json_val })?;
        Ok(())
    }
}

/// Panic-safe trampoline helper invoked by [`crate::export_plugin!`] generated `extern "C"` wrappers.
///
/// # Safety
/// `raw_ctx` must be a valid [`TunrCommandContext`] pointer from the host.
pub unsafe fn invoke_command_handler(
    raw_ctx: *const TunrCommandContext,
    handler: fn(&Context<'_>) -> PluginResult<()>,
) -> i32 {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `raw_ctx` is valid for this invocation.
        let ctx = unsafe { Context::from_raw(raw_ctx)? };
        match handler(&ctx) {
            Ok(()) => Ok(()),
            Err(err) => {
                ctx.host().set_error(&err.message);
                Err(err)
            }
        }
    }));

    match result {
        Ok(Ok(())) => TUNR_OK,
        Ok(Err(err)) => {
            if !raw_ctx.is_null() {
                // SAFETY: `raw_ctx` is non-null; best-effort report error if `Context::from_raw` failed before reporting.
                let host_ptr = unsafe { (*raw_ctx).host };
                if let Ok(host) = unsafe { Host::from_raw(host_ptr) } {
                    host.set_error(&err.message);
                }
            }
            err.code
        }
        Err(panic_payload) => {
            let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                format!("plugin panicked: {s}")
            } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                format!("plugin panicked: {s}")
            } else {
                "plugin panicked with non-string payload".to_string()
            };
            if !raw_ctx.is_null() {
                // SAFETY: Best-effort error reporting on panic before returning `TUNR_ERR_PANIC`.
                let host_ptr = unsafe { (*raw_ctx).host };
                if let Ok(host) = unsafe { Host::from_raw(host_ptr) } {
                    host.set_error(&msg);
                }
            }
            TUNR_ERR_PANIC
        }
    }
}

/// Panic-safe trampoline helper for optional plugin `init` callbacks.
///
/// # Safety
/// `raw_host` must be a valid [`TunrHostApi`] pointer from the host.
pub unsafe fn invoke_init_handler(
    raw_host: *const TunrHostApi,
    handler: fn(Host<'_>) -> PluginResult<()>,
) -> i32 {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `raw_host` is valid for this invocation.
        let host = unsafe { Host::from_raw(raw_host)? };
        match handler(host) {
            Ok(()) => Ok(()),
            Err(err) => {
                host.set_error(&err.message);
                Err(err)
            }
        }
    }));

    match result {
        Ok(Ok(())) => TUNR_OK,
        Ok(Err(err)) => err.code,
        Err(panic_payload) => {
            let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                format!("plugin init panicked: {s}")
            } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                format!("plugin init panicked: {s}")
            } else {
                "plugin init panicked with non-string payload".to_string()
            };
            if let Ok(host) = unsafe { Host::from_raw(raw_host) } {
                host.set_error(&msg);
            }
            TUNR_ERR_PANIC
        }
    }
}

/// Panic-safe trampoline helper for optional plugin `shutdown` callbacks.
pub fn invoke_shutdown_handler(handler: fn()) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(handler));
}

unsafe fn c_str_to_string(ptr: *const std::ffi::c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `ptr` is a valid NUL-terminated C string.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    Some(cstr.to_string_lossy().into_owned())
}

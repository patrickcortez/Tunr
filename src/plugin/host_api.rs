//! Host-side implementation of the C ABI [`TunrHostApi`] callback vtable and JSON RPC operations.

use std::ffi::c_void;
use std::fs;
use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::Serialize;
use serde::de::DeserializeOwned;
use tunr_plugin_sdk::abi::{
    TUNR_ERR_ALREADY_EXISTS, TUNR_ERR_AMBIGUOUS, TUNR_ERR_GENERIC, TUNR_ERR_INVALID_ARG,
    TUNR_ERR_IO, TUNR_ERR_IPC, TUNR_ERR_NOT_FOUND, TUNR_ERR_NOT_INITIALIZED, TUNR_ERR_PANIC,
    TUNR_ERR_UNSUPPORTED_OP, TUNR_LOG_DEBUG, TUNR_LOG_ERROR, TUNR_LOG_INFO, TUNR_LOG_WARN,
    TUNR_OK, TUNR_PLUGIN_ABI_VERSION, TunrHostApi, TunrHostBuffer,
};
use tunr_plugin_sdk::protocol::*;

use crate::error::{Result, TunrError};
use crate::ipc::{self, IpcRequest, PlayMode, PlaybackState, PlaybackStatus, TargetKind};
use crate::library::{AddSummary, DeleteOutcome, Library, PlayResolution, Playlist, Song, UpdateSummary};
use crate::paths::{self, AppPaths, WorkspaceConfig, lock_path_for, with_file_lock, write_json_atomic};

/// Host runtime state owned for the duration of a plugin command execution.
pub struct HostState {
    plugin_name: String,
    paths: Option<AppPaths>,
    global_plugins_dir: Option<PathBuf>,
    tokio_handle: tokio::runtime::Handle,
    last_error: Mutex<Option<String>>,
}

impl HostState {
    pub fn new(
        plugin_name: String,
        paths: Option<AppPaths>,
        global_plugins_dir: Option<PathBuf>,
        tokio_handle: tokio::runtime::Handle,
    ) -> Self {
        Self {
            plugin_name,
            paths,
            global_plugins_dir,
            tokio_handle,
            last_error: Mutex::new(None),
        }
    }

    /// Build a [`TunrHostApi`] vtable referencing `self`.
    ///
    /// The returned struct borrows `self` via raw pointer; callers must keep `self` alive and
    /// unmoved for the entire lifetime of any FFI call using the vtable.
    pub fn build_api(&self) -> TunrHostApi {
        TunrHostApi {
            abi_version: TUNR_PLUGIN_ABI_VERSION,
            struct_size: std::mem::size_of::<TunrHostApi>(),
            host_ctx: (self as *const Self) as *mut c_void,
            free_buffer: host_free_buffer,
            set_error: host_set_error,
            log: host_log,
            call: host_call,
        }
    }

    pub fn take_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    fn require_paths(&self) -> Result<&AppPaths> {
        self.paths.as_ref().ok_or_else(|| {
            TunrError::NotInitialized(
                "Tunr is not initialized. Run `tunr init <working-directory-location>` first."
                    .to_string(),
            )
        })
    }

    fn dispatch(&self, op: &str, req_bytes: &[u8]) -> Result<Vec<u8>> {
        match op {
            OP_HOST_VERSION => encode_json(&HostVersion {
                tunr_version: env!("CARGO_PKG_VERSION").to_string(),
                abi_version: TUNR_PLUGIN_ABI_VERSION,
            }),
            OP_PATHS_GET => {
                let resp = match &self.paths {
                    Some(p) => HostPaths {
                        initialized: true,
                        working_dir: Some(p.working_dir.clone()),
                        config_path: Some(p.config_path.clone()),
                        themes_path: Some(p.themes_path.clone()),
                        playlists_dir: Some(p.playlists_dir.clone()),
                        music_dir: Some(p.music_dir.clone()),
                        plugins_dir: Some(p.plugins_dir.clone()),
                        library_path: Some(p.library_path.clone()),
                        ipc_endpoint: Some(p.ipc_endpoint.to_arg_string()),
                        global_plugins_dir: self.global_plugins_dir.clone(),
                    },
                    None => HostPaths {
                        initialized: false,
                        working_dir: None,
                        config_path: None,
                        themes_path: None,
                        playlists_dir: None,
                        music_dir: None,
                        plugins_dir: None,
                        library_path: None,
                        ipc_endpoint: None,
                        global_plugins_dir: self.global_plugins_dir.clone(),
                    },
                };
                encode_json(&resp)
            }
            OP_LIBRARY_LOAD => {
                let p = self.require_paths()?;
                let lib = Library::load(&p.library_path)?;
                encode_json(&library_to_dto(&lib))
            }
            OP_LIBRARY_LIST_SONGS => {
                let p = self.require_paths()?;
                let lib = Library::load(&p.library_path)?;
                let songs: Vec<SongDto> = lib.songs.iter().map(song_to_dto).collect();
                encode_json(&songs)
            }
            OP_LIBRARY_LIST_PLAYLISTS => {
                let p = self.require_paths()?;
                let lib = Library::load(&p.library_path)?;
                let playlists: Vec<PlaylistDto> =
                    lib.playlists.iter().map(playlist_to_dto).collect();
                encode_json(&playlists)
            }
            OP_LIBRARY_ADD_FILES => {
                let p = self.require_paths()?;
                let req: AddFilesRequest = decode_json(req_bytes)?;
                let summary = Library::update(&p.library_path, |lib| {
                    lib.add_files(&req.path, req.folder, req.playlist_name.as_deref())
                })?;
                encode_json(&add_summary_to_dto(summary))
            }
            OP_LIBRARY_ADD_EXISTING_SONG => {
                let p = self.require_paths()?;
                let req: AddExistingSongRequest = decode_json(req_bytes)?;
                let summary = Library::update(&p.library_path, |lib| {
                    lib.add_existing_song(&req.query, &req.playlist_name)
                })?;
                encode_json(&add_summary_to_dto(summary))
            }
            OP_LIBRARY_CREATE_PLAYLIST => {
                let p = self.require_paths()?;
                let req: CreatePlaylistRequest = decode_json(req_bytes)?;
                let created = Library::update(&p.library_path, |lib| {
                    lib.create_playlist(&req.name, &req.songs)
                })?;
                encode_json(&playlist_to_dto(&created))
            }
            OP_LIBRARY_DELETE => {
                let p = self.require_paths()?;
                let req: DeleteRequest = decode_json(req_bytes)?;
                let outcome = Library::update(&p.library_path, |lib| {
                    lib.delete_target(&req.target, target_kind_from_dto(req.kind))
                })?;
                encode_json(&delete_outcome_to_dto(outcome))
            }
            OP_LIBRARY_UPDATE_WORKSPACE => {
                let p = self.require_paths()?;
                let cfg = paths::load_workspace_config(p)?;
                let summary = Library::update_workspace_with_plugins_dir(
                    &p.library_path,
                    &p.working_dir,
                    &cfg.config_dir,
                    &cfg.playlists_dir,
                    Some(&p.plugins_dir),
                    cfg.download_dest.as_deref(),
                )?;
                encode_json(&update_summary_to_dto(summary))
            }
            OP_PLAYBACK_STATUS => {
                let p = self.require_paths()?;
                let resp = match self
                    .tokio_handle
                    .block_on(ipc::send_request(p, &IpcRequest::GetStatus))
                {
                    Ok(status) => playback_status_to_dto(status, true),
                    Err(TunrError::Ipc(_)) => {
                        let vol = paths::load_workspace_config(p)
                            .map(|c| paths::effective_volume(&c))
                            .unwrap_or(paths::DEFAULT_VOLUME);
                        let mut default_status = PlaybackStatus::default();
                        default_status.volume = vol;
                        playback_status_to_dto(default_status, false)
                    }
                    Err(err) => return Err(err),
                };
                encode_json(&resp)
            }
            OP_PLAYBACK_PLAY => {
                let p = self.require_paths()?;
                let req: PlayRequestDto = decode_json(req_bytes)?;
                let ipc_req = IpcRequest::Play {
                    queue: req.queue.into_iter().map(song_from_dto).collect(),
                    start_index: req.start_index,
                    mode: play_mode_from_dto(req.mode),
                    playlist_name: req.playlist_name,
                    loop_playback: req.loop_playback,
                };
                let status = self
                    .tokio_handle
                    .block_on(ipc::ensure_daemon_and_send(p, &ipc_req))?;
                encode_json(&playback_status_to_dto(status, true))
            }
            OP_PLAYBACK_PLAY_TARGET => {
                let p = self.require_paths()?;
                let req: PlayTargetRequestDto = decode_json(req_bytes)?;
                let lib = Library::load(&p.library_path)?;
                let resolution = lib.resolve_play_target_with_artist(
                    &req.target,
                    target_kind_from_dto(req.kind),
                    req.artist.as_deref(),
                )?;
                let target = match resolution {
                    PlayResolution::Ready(t) => t,
                    PlayResolution::AmbiguousSongs { query, candidates } => {
                        let list = candidates
                            .iter()
                            .map(|c| {
                                let a = c.artist.as_deref().unwrap_or("Unknown Artist");
                                format!("{} — {}", c.title, a)
                            })
                            .collect::<Vec<_>>()
                            .join("; ");
                        return Err(TunrError::Ambiguous(format!(
                            "multiple songs match '{query}': {list}; specify `artist`"
                        )));
                    }
                };
                let (queue, start_index, playlist_name) = target.into_play_parts();
                let ipc_req = IpcRequest::Play {
                    queue,
                    start_index,
                    mode: play_mode_from_dto(req.mode),
                    playlist_name,
                    loop_playback: req.loop_playback,
                };
                let status = self
                    .tokio_handle
                    .block_on(ipc::ensure_daemon_and_send(p, &ipc_req))?;
                encode_json(&playback_status_to_dto(status, true))
            }
            OP_PLAYBACK_PAUSE => self.send_ipc_status(IpcRequest::SetPaused(true)),
            OP_PLAYBACK_RESUME => self.send_ipc_status(IpcRequest::SetPaused(false)),
            OP_PLAYBACK_TOGGLE_PAUSE => self.send_ipc_status(IpcRequest::TogglePause),
            OP_PLAYBACK_STOP => self.send_ipc_status(IpcRequest::Stop),
            OP_PLAYBACK_NEXT => self.send_ipc_status(IpcRequest::Next),
            OP_PLAYBACK_PREV => self.send_ipc_status(IpcRequest::Prev),
            OP_PLAYBACK_SEEK_RELATIVE => {
                let req: SeekRequestDto = decode_json(req_bytes)?;
                self.send_ipc_status(IpcRequest::SeekRelative(req.seconds))
            }
            OP_PLAYBACK_SEEK_ABSOLUTE => {
                let req: SeekRequestDto = decode_json(req_bytes)?;
                self.send_ipc_status(IpcRequest::SeekAbsolute(req.seconds))
            }
            OP_PLAYBACK_SET_VOLUME => {
                let p = self.require_paths()?;
                let req: SetVolumeRequestDto = decode_json(req_bytes)?;
                paths::set_workspace_volume(p, req.volume)?;
                match self
                    .tokio_handle
                    .block_on(ipc::send_request(p, &IpcRequest::SetVolume(req.volume)))
                {
                    Ok(status) => encode_json(&playback_status_to_dto(status, true)),
                    Err(TunrError::Ipc(_)) => {
                        let mut fallback = PlaybackStatus::default();
                        fallback.volume = req.volume;
                        encode_json(&playback_status_to_dto(fallback, false))
                    }
                    Err(err) => Err(err),
                }
            }
            OP_PLAYBACK_DAEMON_STOP => {
                let p = self.require_paths()?;
                let stopped = match self
                    .tokio_handle
                    .block_on(ipc::send_request(p, &IpcRequest::Shutdown))
                {
                    Ok(_) => true,
                    Err(TunrError::Ipc(_)) => false,
                    Err(err) => return Err(err),
                };
                encode_json(&DaemonStopResponseDto { stopped })
            }
            OP_CONFIG_WORKSPACE_GET => {
                let p = self.require_paths()?;
                let cfg = paths::load_workspace_config(p)?;
                encode_json(&workspace_config_to_dto(cfg))
            }
            OP_CONFIG_PLUGIN_GET => {
                let cfg_path =
                    paths::resolve_plugin_config_path(self.paths.as_ref(), &self.plugin_name)?;
                let resp = if !cfg_path.exists() {
                    PluginConfigResponse {
                        exists: false,
                        value: serde_json::Value::Null,
                    }
                } else {
                    with_file_lock(&lock_path_for(&cfg_path), false, || {
                        if !cfg_path.exists() {
                            return Ok(PluginConfigResponse {
                                exists: false,
                                value: serde_json::Value::Null,
                            });
                        }
                        let raw = fs::read_to_string(&cfg_path)?;
                        let value: serde_json::Value = serde_json::from_str(&raw)?;
                        Ok(PluginConfigResponse {
                            exists: true,
                            value,
                        })
                    })?
                };
                encode_json(&resp)
            }
            OP_CONFIG_PLUGIN_SET => {
                let req: SetPluginConfigRequest = decode_json(req_bytes)?;
                let cfg_path =
                    paths::resolve_plugin_config_path(self.paths.as_ref(), &self.plugin_name)?;
                with_file_lock(&lock_path_for(&cfg_path), true, || {
                    write_json_atomic(&cfg_path, &req.value)
                })?;
                encode_json(&serde_json::json!({ "ok": true }))
            }
            _ => Err(TunrError::Plugin(format!("unsupported host API op '{op}'"))),
        }
    }

    fn send_ipc_status(&self, req: IpcRequest) -> Result<Vec<u8>> {
        let p = self.require_paths()?;
        let status = self.tokio_handle.block_on(ipc::send_request(p, &req))?;
        encode_json(&playback_status_to_dto(status, true))
    }
}

fn alloc_host_buffer(bytes: Vec<u8>) -> TunrHostBuffer {
    let mut md = ManuallyDrop::new(bytes);
    TunrHostBuffer {
        ptr: md.as_mut_ptr(),
        len: md.len(),
        cap: md.capacity(),
    }
}

unsafe extern "C" fn host_free_buffer(buf: TunrHostBuffer) {
    if !buf.ptr.is_null() && buf.cap > 0 {
        // SAFETY: `buf` was created by `alloc_host_buffer` using the host's global allocator.
        let _ = unsafe { Vec::from_raw_parts(buf.ptr, buf.len, buf.cap) };
    }
}

unsafe extern "C" fn host_set_error(host_ctx: *mut c_void, msg: *const u8, len: usize) {
    if host_ctx.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `host_ctx` points to a valid `HostState` for the duration of plugin execution.
        let state = unsafe { &*(host_ctx as *const HostState) };
        let text = if msg.is_null() || len == 0 {
            String::new()
        } else {
            // SAFETY: Plugin guarantees `msg` is readable for `len` bytes during this call.
            let bytes = unsafe { std::slice::from_raw_parts(msg, len) };
            String::from_utf8_lossy(bytes)
                .trim_end_matches(['\r', '\n'])
                .to_string()
        };
        if let Ok(mut guard) = state.last_error.lock() {
            *guard = Some(text);
        }
    }));
}

unsafe extern "C" fn host_log(host_ctx: *mut c_void, level: u32, msg: *const u8, len: usize) {
    if host_ctx.is_null() || msg.is_null() || len == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `host_ctx` points to a live `HostState`; `msg` is valid for `len` bytes.
        let state = unsafe { &*(host_ctx as *const HostState) };
        let bytes = unsafe { std::slice::from_raw_parts(msg, len) };
        let text = String::from_utf8_lossy(bytes);
        let label = match level {
            TUNR_LOG_ERROR => "error",
            TUNR_LOG_WARN => "warn",
            TUNR_LOG_INFO => "info",
            TUNR_LOG_DEBUG => "debug",
            _ => "log",
        };
        eprintln!("[plugin:{}][{label}] {text}", state.plugin_name);
    }));
}

unsafe extern "C" fn host_call(
    host_ctx: *mut c_void,
    op_ptr: *const u8,
    op_len: usize,
    req_json_ptr: *const u8,
    req_json_len: usize,
    out_resp_json: *mut TunrHostBuffer,
    out_err_msg: *mut TunrHostBuffer,
) -> i32 {
    if !out_resp_json.is_null() {
        // SAFETY: Caller passed a writable `TunrHostBuffer` out-pointer.
        unsafe { *out_resp_json = TunrHostBuffer::empty() };
    }
    if !out_err_msg.is_null() {
        // SAFETY: Caller passed a writable `TunrHostBuffer` out-pointer.
        unsafe { *out_err_msg = TunrHostBuffer::empty() };
    }

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if host_ctx.is_null() || op_ptr.is_null() {
            return Err((
                TUNR_ERR_INVALID_ARG,
                "null host_ctx or op pointer".to_string(),
            ));
        }
        // SAFETY: `host_ctx` points to a live `HostState`.
        let state = unsafe { &*(host_ctx as *const HostState) };
        // SAFETY: `op_ptr` is valid for `op_len` bytes during this call.
        let op_bytes = unsafe { std::slice::from_raw_parts(op_ptr, op_len) };
        let op = std::str::from_utf8(op_bytes)
            .map_err(|err| (TUNR_ERR_INVALID_ARG, format!("invalid UTF-8 op: {err}")))?;

        let req_bytes = if req_json_ptr.is_null() || req_json_len == 0 {
            b"{}".as_slice()
        } else {
            // SAFETY: `req_json_ptr` is valid for `req_json_len` bytes during this call.
            unsafe { std::slice::from_raw_parts(req_json_ptr, req_json_len) }
        };

        state.dispatch(op, req_bytes).map_err(|err| {
            let code = map_error_to_status(op, &err);
            (code, err.to_string())
        })
    }));

    match result {
        Ok(Ok(resp_bytes)) => {
            if !out_resp_json.is_null() {
                // SAFETY: Valid out pointer.
                unsafe { *out_resp_json = alloc_host_buffer(resp_bytes) };
            }
            TUNR_OK
        }
        Ok(Err((code, msg))) => {
            if !out_err_msg.is_null() {
                // SAFETY: Valid out pointer.
                unsafe { *out_err_msg = alloc_host_buffer(msg.into_bytes()) };
            }
            code
        }
        Err(panic_payload) => {
            let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                format!("internal host panic: {s}")
            } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                format!("internal host panic: {s}")
            } else {
                "internal host panic".to_string()
            };
            if !out_err_msg.is_null() {
                // SAFETY: Valid out pointer.
                unsafe {
                    *out_err_msg = alloc_host_buffer(msg.into_bytes());
                }
            }
            TUNR_ERR_PANIC
        }
    }
}

fn map_error_to_status(op: &str, err: &TunrError) -> i32 {
    match err {
        TunrError::InvalidArg(_) => TUNR_ERR_INVALID_ARG,
        TunrError::NotFound(_) => TUNR_ERR_NOT_FOUND,
        TunrError::Ambiguous(_) => TUNR_ERR_AMBIGUOUS,
        TunrError::AlreadyExists(_) => TUNR_ERR_ALREADY_EXISTS,
        TunrError::NotInitialized(_) => TUNR_ERR_NOT_INITIALIZED,
        TunrError::Ipc(_) | TunrError::Daemon(_) => TUNR_ERR_IPC,
        TunrError::Io(_) => TUNR_ERR_IO,
        TunrError::Plugin(msg) if msg.contains(&format!("unsupported host API op '{op}'")) => {
            TUNR_ERR_UNSUPPORTED_OP
        }
        _ => TUNR_ERR_GENERIC,
    }
}

fn encode_json<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(value)?)
}

fn decode_json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes)
        .map_err(|err| TunrError::InvalidArg(format!("invalid JSON request payload: {err}")))
}

fn song_to_dto(s: &Song) -> SongDto {
    SongDto {
        id: s.id.clone(),
        title: s.title.clone(),
        artist: s.artist.clone(),
        album: s.album.clone(),
        path: s.path.clone(),
        duration_secs: s.duration_secs,
    }
}

fn song_from_dto(s: SongDto) -> Song {
    Song {
        id: s.id,
        title: s.title,
        artist: s.artist,
        album: s.album,
        path: s.path,
        duration_secs: s.duration_secs,
    }
}

fn playlist_to_dto(p: &Playlist) -> PlaylistDto {
    PlaylistDto {
        name: p.name.clone(),
        song_ids: p.song_ids.clone(),
    }
}

fn library_to_dto(lib: &Library) -> LibraryDto {
    LibraryDto {
        version: lib.version,
        songs: lib.songs.iter().map(song_to_dto).collect(),
        playlists: lib.playlists.iter().map(playlist_to_dto).collect(),
    }
}

fn add_summary_to_dto(s: AddSummary) -> AddSummaryDto {
    AddSummaryDto {
        added_count: s.added_count,
        existing_count: s.existing_count,
        added_titles: s.added_titles,
        playlist_name: s.playlist_name,
        playlist_added_count: s.playlist_added_count,
        skipped_files: s.skipped_files,
    }
}

fn update_summary_to_dto(s: UpdateSummary) -> UpdateSummaryDto {
    UpdateSummaryDto {
        added_count: s.added_count,
        relinked_count: s.relinked_count,
        removed_count: s.removed_count,
        unchanged_count: s.unchanged_count,
        skipped_files: s.skipped_files,
    }
}

fn target_kind_from_dto(kind: TargetKindDto) -> TargetKind {
    match kind {
        TargetKindDto::Auto => TargetKind::Auto,
        TargetKindDto::Song => TargetKind::Song,
        TargetKindDto::Playlist => TargetKind::Playlist,
    }
}

fn delete_outcome_to_dto(outcome: DeleteOutcome) -> DeleteOutcomeDto {
    match outcome {
        DeleteOutcome::Song(song) => DeleteOutcomeDto::Song {
            song: song_to_dto(&song),
        },
        DeleteOutcome::Playlist(playlist) => DeleteOutcomeDto::Playlist {
            playlist: playlist_to_dto(&playlist),
        },
        DeleteOutcome::PlaylistSong {
            playlist,
            song,
            index,
        } => DeleteOutcomeDto::PlaylistSong {
            playlist: playlist_to_dto(&playlist),
            song: song_to_dto(&song),
            index,
        },
    }
}

fn play_mode_to_dto(mode: PlayMode) -> PlayModeDto {
    match mode {
        PlayMode::Next => PlayModeDto::Next,
        PlayMode::Shuffle => PlayModeDto::Shuffle,
    }
}

fn play_mode_from_dto(mode: PlayModeDto) -> PlayMode {
    match mode {
        PlayModeDto::Next => PlayMode::Next,
        PlayModeDto::Shuffle => PlayMode::Shuffle,
    }
}

fn playback_state_to_dto(state: PlaybackState) -> PlaybackStateDto {
    match state {
        PlaybackState::Stopped => PlaybackStateDto::Stopped,
        PlaybackState::Playing => PlaybackStateDto::Playing,
        PlaybackState::Paused => PlaybackStateDto::Paused,
    }
}

fn playback_status_to_dto(status: PlaybackStatus, daemon_running: bool) -> PlaybackStatusDto {
    PlaybackStatusDto {
        daemon_running,
        state: playback_state_to_dto(status.state),
        mode: play_mode_to_dto(status.mode),
        playlist_name: status.playlist_name,
        current_track: status.current_track.as_ref().map(song_to_dto),
        queue_index: status.queue_index,
        queue_len: status.queue_len,
        position_secs: status.position_secs,
        duration_secs: status.duration_secs,
        queue: status.queue.iter().map(song_to_dto).collect(),
        loop_playback: status.loop_playback,
        volume: status.volume,
    }
}

fn workspace_config_to_dto(cfg: WorkspaceConfig) -> WorkspaceConfigDto {
    WorkspaceConfigDto {
        version: cfg.version,
        working_dir: cfg.working_dir,
        config_dir: cfg.config_dir,
        playlists_dir: cfg.playlists_dir,
        music_dir: cfg.music_dir,
        plugins_dir: cfg.plugins_dir,
        download_dest: cfg.download_dest,
        search_limit: cfg.search_limit,
        search_provider: cfg.search_provider.map(|p| p.id().to_string()),
        search_format: cfg.search_format.map(|f| f.to_string()),
        volume: cfg.volume,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tunr_plugin_sdk::host::Host;

    fn temp_workspace(label: &str) -> (PathBuf, AppPaths) {
        let root = std::env::temp_dir().join(format!(
            "tunr-host-api-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        let data = root.join("data");
        let run = root.join("run");
        fs::create_dir_all(data.join("config")).unwrap();
        fs::create_dir_all(data.join("playlists")).unwrap();
        fs::create_dir_all(data.join("music")).unwrap();
        fs::create_dir_all(data.join("plugins")).unwrap();
        let paths = AppPaths::from_roots(&data, &run);
        let cfg = WorkspaceConfig {
            version: paths::WORKSPACE_CONFIG_VERSION,
            working_dir: paths.working_dir.clone(),
            config_dir: paths.working_dir.join("config"),
            playlists_dir: paths.playlists_dir.clone(),
            music_dir: paths.music_dir.clone(),
            plugins_dir: Some(paths.plugins_dir.clone()),
            download_dest: None,
            search_limit: None,
            search_provider: None,
            search_format: None,
            volume: Some(60),
        };
        write_json_atomic(&paths.config_path, &cfg).unwrap();
        (root, paths)
    }

    #[tokio::test]
    async fn host_api_handles_paths_library_config_and_offline_playback() {
        let (root, paths) = temp_workspace("roundtrip");
        let handle = tokio::runtime::Handle::current();

        let state = HostState::new(
            "demo".to_string(),
            Some(paths.clone()),
            Some(root.join("global-plugins")),
            handle,
        );

        tokio::task::spawn_blocking(move || {
            let api = state.build_api();
            let host = unsafe { Host::from_raw(&api).unwrap() };

            let ver = host.version().unwrap();
            assert_eq!(ver.abi_version, TUNR_PLUGIN_ABI_VERSION);

            let hp = host.paths().unwrap();
            assert!(hp.initialized);
            assert_eq!(hp.working_dir.as_deref(), Some(paths.working_dir.as_path()));

            // Library initially empty
            let lib = host.library().load().unwrap();
            assert!(lib.songs.is_empty());

            // Offline daemon playback status returns stopped + saved volume
            let st = host.playback().status().unwrap();
            assert!(!st.daemon_running);
            assert_eq!(st.state, PlaybackStateDto::Stopped);
            assert_eq!(st.volume, 60);

            // Set volume persists even while daemon is stopped
            let vol_st = host.playback().set_volume(82).unwrap();
            assert_eq!(vol_st.volume, 82);
            let ws_cfg = host.config().workspace().unwrap();
            assert_eq!(ws_cfg.volume, Some(82));

            // Plugin-scoped JSON config round-trip
            assert!(host.config().get_plugin::<serde_json::Value>().unwrap().is_none());
            host.config()
                .set_plugin(&serde_json::json!({ "greeting": "hi" }))
                .unwrap();
            let loaded: serde_json::Value = host.config().get_plugin().unwrap().unwrap();
            assert_eq!(loaded["greeting"], "hi");
        })
        .await
        .unwrap();

        let _ = fs::remove_dir_all(&root);
    }
}

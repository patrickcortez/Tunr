//! Shared JSON RPC operation names and strongly-typed DTOs exchanged across
//! [`crate::abi::TunrHostApi::call`].

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Host API operation names
// ---------------------------------------------------------------------------

pub const OP_HOST_VERSION: &str = "host.version";
pub const OP_PATHS_GET: &str = "paths.get";

pub const OP_LIBRARY_LOAD: &str = "library.load";
pub const OP_LIBRARY_LIST_SONGS: &str = "library.list_songs";
pub const OP_LIBRARY_LIST_PLAYLISTS: &str = "library.list_playlists";
pub const OP_LIBRARY_ADD_FILES: &str = "library.add_files";
pub const OP_LIBRARY_ADD_EXISTING_SONG: &str = "library.add_existing_song";
pub const OP_LIBRARY_CREATE_PLAYLIST: &str = "library.create_playlist";
pub const OP_LIBRARY_DELETE: &str = "library.delete";
pub const OP_LIBRARY_UPDATE_WORKSPACE: &str = "library.update_workspace";

pub const OP_PLAYBACK_STATUS: &str = "playback.status";
pub const OP_PLAYBACK_PLAY: &str = "playback.play";
pub const OP_PLAYBACK_PLAY_TARGET: &str = "playback.play_target";
pub const OP_PLAYBACK_PAUSE: &str = "playback.pause";
pub const OP_PLAYBACK_RESUME: &str = "playback.resume";
pub const OP_PLAYBACK_TOGGLE_PAUSE: &str = "playback.toggle_pause";
pub const OP_PLAYBACK_STOP: &str = "playback.stop";
pub const OP_PLAYBACK_NEXT: &str = "playback.next";
pub const OP_PLAYBACK_PREV: &str = "playback.prev";
pub const OP_PLAYBACK_SEEK_RELATIVE: &str = "playback.seek_relative";
pub const OP_PLAYBACK_SEEK_ABSOLUTE: &str = "playback.seek_absolute";
pub const OP_PLAYBACK_SET_VOLUME: &str = "playback.set_volume";
pub const OP_PLAYBACK_DAEMON_STOP: &str = "playback.daemon_stop";

pub const OP_CONFIG_WORKSPACE_GET: &str = "config.workspace_get";
pub const OP_CONFIG_PLUGIN_GET: &str = "config.plugin_get";
pub const OP_CONFIG_PLUGIN_SET: &str = "config.plugin_set";

// ---------------------------------------------------------------------------
// Host & Paths DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostVersion {
    pub tunr_version: String,
    pub abi_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPaths {
    pub initialized: bool,
    pub working_dir: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub themes_path: Option<PathBuf>,
    pub playlists_dir: Option<PathBuf>,
    pub music_dir: Option<PathBuf>,
    pub plugins_dir: Option<PathBuf>,
    pub library_path: Option<PathBuf>,
    pub ipc_endpoint: Option<String>,
    pub global_plugins_dir: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// Library DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SongDto {
    pub id: String,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub path: PathBuf,
    pub duration_secs: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistDto {
    pub name: String,
    pub song_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryDto {
    pub version: u32,
    pub songs: Vec<SongDto>,
    pub playlists: Vec<PlaylistDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKindDto {
    #[default]
    Auto,
    Song,
    Playlist,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddFilesRequest {
    pub path: PathBuf,
    #[serde(default)]
    pub folder: bool,
    #[serde(default)]
    pub playlist_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddExistingSongRequest {
    pub query: String,
    pub playlist_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AddSummaryDto {
    pub added_count: usize,
    pub existing_count: usize,
    pub added_titles: Vec<String>,
    pub playlist_name: Option<String>,
    pub playlist_added_count: usize,
    pub skipped_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePlaylistRequest {
    pub name: String,
    pub songs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteRequest {
    pub target: String,
    #[serde(default)]
    pub kind: TargetKindDto,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeleteOutcomeDto {
    Song {
        song: SongDto,
    },
    Playlist {
        playlist: PlaylistDto,
    },
    PlaylistSong {
        playlist: PlaylistDto,
        song: SongDto,
        index: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UpdateSummaryDto {
    pub added_count: usize,
    pub relinked_count: usize,
    pub removed_count: usize,
    pub unchanged_count: usize,
    pub skipped_files: Vec<String>,
}

// ---------------------------------------------------------------------------
// Playback DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlayModeDto {
    #[default]
    Next,
    Shuffle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStateDto {
    #[default]
    Stopped,
    Playing,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybackStatusDto {
    pub daemon_running: bool,
    pub state: PlaybackStateDto,
    pub mode: PlayModeDto,
    pub playlist_name: Option<String>,
    pub current_track: Option<SongDto>,
    pub queue_index: usize,
    pub queue_len: usize,
    pub position_secs: f64,
    pub duration_secs: Option<f64>,
    pub queue: Vec<SongDto>,
    pub loop_playback: bool,
    pub volume: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlayRequestDto {
    pub queue: Vec<SongDto>,
    #[serde(default)]
    pub start_index: Option<usize>,
    #[serde(default)]
    pub mode: PlayModeDto,
    #[serde(default)]
    pub playlist_name: Option<String>,
    #[serde(default)]
    pub loop_playback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayTargetRequestDto {
    pub target: String,
    #[serde(default)]
    pub mode: PlayModeDto,
    #[serde(default)]
    pub kind: TargetKindDto,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub loop_playback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SeekRequestDto {
    pub seconds: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetVolumeRequestDto {
    pub volume: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStopResponseDto {
    pub stopped: bool,
}

// ---------------------------------------------------------------------------
// Config DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceConfigDto {
    pub version: u32,
    pub working_dir: PathBuf,
    pub config_dir: PathBuf,
    pub playlists_dir: PathBuf,
    pub music_dir: PathBuf,
    #[serde(default)]
    pub plugins_dir: Option<PathBuf>,
    #[serde(default)]
    pub download_dest: Option<PathBuf>,
    #[serde(default)]
    pub search_limit: Option<usize>,
    #[serde(default)]
    pub search_provider: Option<String>,
    #[serde(default)]
    pub search_format: Option<String>,
    #[serde(default)]
    pub volume: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginConfigResponse {
    pub exists: bool,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetPluginConfigRequest {
    pub value: serde_json::Value,
}

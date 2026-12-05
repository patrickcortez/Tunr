//! Native shared-library plugin runtime, discovery registry, Host API bridge,
//! and `tunr plugin` lifecycle management.

pub mod host_api;
pub mod loader;
pub mod manager;
pub mod registry;

use std::collections::BTreeSet;
use std::ffi::CString;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tunr_plugin_sdk::abi::{
    TUNR_ERR_ALREADY_EXISTS, TUNR_ERR_AMBIGUOUS, TUNR_ERR_GENERIC, TUNR_ERR_INVALID_ARG,
    TUNR_ERR_IO, TUNR_ERR_IPC, TUNR_ERR_NOT_FOUND, TUNR_ERR_NOT_INITIALIZED, TUNR_ERR_PANIC,
    TUNR_ERR_UNSUPPORTED_OP, TUNR_OK, TUNR_PLUGIN_ABI_VERSION, TunrCommandContext, TunrParsedArg,
};

use crate::error::{Result, TunrError};
use crate::paths::{self, AppPaths, lock_path_for, with_file_lock, write_json_atomic};

pub const PLUGINS_STATE_VERSION: u32 = 1;

/// Discovery location of a plugin library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginScope {
    Env,
    Workspace,
    Global,
}

impl fmt::Display for PluginScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env => f.write_str("env"),
            Self::Workspace => f.write_str("workspace"),
            Self::Global => f.write_str("global"),
        }
    }
}

/// Kind of declarative CLI argument declared by a plugin command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginArgKind {
    Flag,
    Option,
    Positional,
    Trailing,
}

/// Owned metadata for a single declarative CLI argument on a plugin command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginArgMeta {
    pub name: String,
    pub short: Option<char>,
    pub long: Option<String>,
    pub help: Option<String>,
    pub value_name: Option<String>,
    pub default_value: Option<String>,
    pub kind: PluginArgKind,
    pub required: bool,
    pub multiple: bool,
}

/// Owned metadata for a single CLI subcommand exported by a plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCommandMeta {
    pub plugin_name: String,
    pub plugin_path: PathBuf,
    pub name: String,
    pub about: String,
    pub long_about: Option<String>,
    pub usage: Option<String>,
    pub aliases: Vec<String>,
    pub args: Vec<PluginArgMeta>,
    pub pass_through_args: bool,
    pub custom_help: bool,
    pub requires_workspace: bool,
}

/// Owned snapshot of metadata exported by a plugin shared library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginMeta {
    pub abi_version: u32,
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: Option<String>,
    pub commands: Vec<PluginCommandMeta>,
}

/// Categorized failure kind for plugin discovery, validation, and execution diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginErrorKind {
    MissingFile,
    InvalidExtension,
    LibraryLoadFailed,
    MissingEntrySymbol,
    AbiMismatch { found: u32, expected: u32 },
    InvalidDescriptor,
    InvalidIdentifier,
    DuplicateDefinition,
    InitFailed,
    ExecutionFailed,
    HostApiError,
}

/// Structured plugin diagnostic carrying a categorized kind, concise message, and optional hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDiagnostic {
    pub kind: PluginErrorKind,
    pub message: String,
    pub hint: Option<String>,
}

impl PluginDiagnostic {
    pub fn new(kind: PluginErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn into_tunr_error(self) -> TunrError {
        TunrError::Plugin(self.to_string())
    }
}

impl fmt::Display for PluginDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(hint) = &self.hint {
            write!(f, " (hint: {hint})")?;
        }
        Ok(())
    }
}

/// Human-readable label for a `TUNR_ERR_*` C ABI status code.
pub fn abi_status_label(code: i32) -> &'static str {
    match code {
        TUNR_OK => "TUNR_OK",
        TUNR_ERR_GENERIC => "TUNR_ERR_GENERIC",
        TUNR_ERR_INVALID_ARG => "TUNR_ERR_INVALID_ARG",
        TUNR_ERR_NOT_FOUND => "TUNR_ERR_NOT_FOUND",
        TUNR_ERR_NOT_INITIALIZED => "TUNR_ERR_NOT_INITIALIZED",
        TUNR_ERR_IPC => "TUNR_ERR_IPC",
        TUNR_ERR_IO => "TUNR_ERR_IO",
        TUNR_ERR_UNSUPPORTED_OP => "TUNR_ERR_UNSUPPORTED_OP",
        TUNR_ERR_PANIC => "TUNR_ERR_PANIC",
        TUNR_ERR_ALREADY_EXISTS => "TUNR_ERR_ALREADY_EXISTS",
        TUNR_ERR_AMBIGUOUS => "TUNR_ERR_AMBIGUOUS",
        _ if code < 0 => "TUNR_ERR_UNKNOWN",
        _ => "EXIT_CODE",
    }
}

/// Clamp/normalize a plugin return code into a safe OS process exit code (`0` or `1..=125`).
pub fn normalize_plugin_exit_code(code: i32) -> i32 {
    if code == 0 {
        0
    } else if (1..=125).contains(&code) {
        code
    } else {
        1
    }
}

/// Effective status of a discovered plugin binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginStatus {
    Enabled,
    Disabled,
    Shadowed { by: PathBuf },
    LoadError(PluginDiagnostic),
}

impl PluginStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Shadowed { .. } => "shadowed",
            Self::LoadError(_) => "error",
        }
    }
}

/// Discovery record for one shared-library file found during plugin scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPlugin {
    pub path: PathBuf,
    pub scope: PluginScope,
    pub meta: Option<PluginMeta>,
    pub status: PluginStatus,
    pub active_commands: Vec<String>,
    pub warnings: Vec<String>,
}

impl DiscoveredPlugin {
    /// Plugin ID from metadata, or filename stem fallback if loading failed.
    pub fn display_name(&self) -> String {
        if let Some(meta) = &self.meta {
            meta.name.clone()
        } else {
            self.path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.path.display().to_string())
        }
    }
}

/// Parsed CLI argument values forwarded to a plugin command invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPluginArg {
    pub name: String,
    pub values: Vec<String>,
    pub present: bool,
}

/// Persistent plugin state stored in `plugins.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginsStateFile {
    pub version: u32,
    #[serde(default)]
    pub disabled: BTreeSet<String>,
}

impl Default for PluginsStateFile {
    fn default() -> Self {
        Self {
            version: PLUGINS_STATE_VERSION,
            disabled: BTreeSet::new(),
        }
    }
}

/// Load `plugins.json` if it exists, or return an empty default state.
pub fn load_plugins_state(path: &Path) -> Result<PluginsStateFile> {
    if !path.exists() {
        return Ok(PluginsStateFile::default());
    }
    with_file_lock(&lock_path_for(path), false, || {
        if !path.exists() {
            return Ok(PluginsStateFile::default());
        }
        let raw = fs::read_to_string(path)?;
        let parsed: PluginsStateFile = serde_json::from_str(&raw)?;
        Ok(parsed)
    })
}

/// Atomically mark `plugin_name` enabled (`disabled = false`) or disabled (`disabled = true`) in `state_path`.
pub fn set_plugin_disabled_state(
    state_path: &Path,
    plugin_name: &str,
    disabled: bool,
) -> Result<bool> {
    with_file_lock(&lock_path_for(state_path), true, || {
        let mut state = if state_path.exists() {
            let raw = fs::read_to_string(state_path)?;
            serde_json::from_str::<PluginsStateFile>(&raw)?
        } else {
            PluginsStateFile::default()
        };
        let changed = if disabled {
            state.disabled.insert(plugin_name.to_string())
        } else {
            state.disabled.remove(plugin_name)
        };
        write_json_atomic(state_path, &state)?;
        Ok(changed)
    })
}

/// Outcome of executing a plugin command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginExecOutcome {
    Ok,
    /// Plugin returned a non-zero status code without setting a host error message.
    ExitCode(i32),
}

/// Load the plugin library at `cmd.plugin_path`, invoke its `init` (if present), run `cmd.name`,
/// and tear down via `shutdown` before unloading the library.
pub fn execute_plugin_command(
    cmd: &PluginCommandMeta,
    raw_args: &[String],
    parsed_args: &[ParsedPluginArg],
    paths: Option<AppPaths>,
    tokio_handle: tokio::runtime::Handle,
) -> Result<PluginExecOutcome> {
    let global_plugins_dir = paths::resolve_global_plugins_dir().ok();
    let host_state = host_api::HostState::new(
        cmd.plugin_name.clone(),
        paths,
        global_plugins_dir,
        tokio_handle,
    );
    let host_api = host_state.build_api();

    let mut loaded = loader::LoadedPluginLibrary::open(&cmd.plugin_path)?;
    loaded.run_init(&host_api, &host_state, &cmd.plugin_name)?;

    let execute_fn = loaded.resolve_command_fn(&cmd.name)?;

    // Prepare owned C strings for the duration of the FFI invocation.
    let c_cmd_name = CString::new(cmd.name.as_str())
        .map_err(|err| TunrError::Plugin(format!("invalid command name NUL byte: {err}")))?;

    let c_raw_args: Vec<CString> = raw_args
        .iter()
        .map(|s| {
            CString::new(s.as_str()).map_err(|err| {
                TunrError::InvalidArg(format!("argument contains interior NUL byte: {err}"))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let c_raw_arg_ptrs: Vec<*const std::ffi::c_char> =
        c_raw_args.iter().map(|s| s.as_ptr()).collect();

    let mut c_parsed_names: Vec<CString> = Vec::with_capacity(parsed_args.len());
    let mut c_parsed_value_vecs: Vec<Vec<CString>> = Vec::with_capacity(parsed_args.len());
    for entry in parsed_args {
        c_parsed_names.push(CString::new(entry.name.as_str()).map_err(|err| {
            TunrError::Plugin(format!("argument name contains NUL byte: {err}"))
        })?);
        let vals = entry
            .values
            .iter()
            .map(|v| {
                CString::new(v.as_str()).map_err(|err| {
                    TunrError::InvalidArg(format!(
                        "argument value contains interior NUL byte: {err}"
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        c_parsed_value_vecs.push(vals);
    }
    let c_parsed_value_ptrs: Vec<Vec<*const std::ffi::c_char>> = c_parsed_value_vecs
        .iter()
        .map(|vals| vals.iter().map(|v| v.as_ptr()).collect())
        .collect();

    let c_parsed_entries: Vec<TunrParsedArg> = parsed_args
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let ptrs = &c_parsed_value_ptrs[idx];
            TunrParsedArg {
                name: c_parsed_names[idx].as_ptr(),
                values: if ptrs.is_empty() {
                    std::ptr::null()
                } else {
                    ptrs.as_ptr()
                },
                values_len: ptrs.len(),
                present: entry.present,
            }
        })
        .collect();

    let ffi_ctx = TunrCommandContext {
        abi_version: TUNR_PLUGIN_ABI_VERSION,
        struct_size: std::mem::size_of::<TunrCommandContext>(),
        command_name: c_cmd_name.as_ptr(),
        raw_args: if c_raw_arg_ptrs.is_empty() {
            std::ptr::null()
        } else {
            c_raw_arg_ptrs.as_ptr()
        },
        raw_args_len: c_raw_arg_ptrs.len(),
        parsed_args: if c_parsed_entries.is_empty() {
            std::ptr::null()
        } else {
            c_parsed_entries.as_ptr()
        },
        parsed_args_len: c_parsed_entries.len(),
        host: &host_api,
    };

    // SAFETY: `ffi_ctx` and all referenced buffers remain alive for the entire duration of `execute_fn`.
    let status = unsafe { execute_fn(&ffi_ctx) };

    // Explicitly unload (calling `shutdown` first) before returning.
    drop(loaded);

    if status == TUNR_OK {
        return Ok(PluginExecOutcome::Ok);
    }

    if let Some(msg) = host_state.take_error()
        && !msg.trim().is_empty()
    {
        return Err(TunrError::Plugin(format!(
            "[plugin:{}] {}",
            cmd.plugin_name,
            msg.trim()
        )));
    }

    if status < 0 {
        return Err(TunrError::Plugin(format!(
            "[plugin:{}] command '{}' failed ({}, code {status})",
            cmd.plugin_name,
            cmd.name,
            abi_status_label(status)
        )));
    }

    Ok(PluginExecOutcome::ExitCode(normalize_plugin_exit_code(
        status,
    )))
}

//! Dynamic shared-library loader and ABI validator for Tunr plugins.

use std::collections::HashSet;
use std::ffi::{CStr, c_char};
use std::path::{Path, PathBuf};

use libloading::Library;
use tunr_plugin_sdk::abi::{
    TUNR_ARG_FLAG, TUNR_ARG_OPTION, TUNR_ARG_POSITIONAL, TUNR_ARG_TRAILING, TUNR_OK,
    TUNR_PLUGIN_ABI_VERSION, TUNR_PLUGIN_ENTRY_SYMBOL, TunrArgSpec, TunrCommandExecuteFn,
    TunrCommandSpec, TunrHostApi, TunrPluginDescriptor, TunrPluginEntryFn, TunrPluginInitFn,
    TunrPluginShutdownFn,
};

use crate::error::{Result, TunrError};
use crate::paths::is_valid_plugin_identifier;
use crate::plugin::host_api::HostState;
use crate::plugin::{
    PluginArgKind, PluginArgMeta, PluginCommandMeta, PluginDiagnostic, PluginErrorKind, PluginMeta,
    abi_status_label,
};

pub const MAX_COMMANDS_PER_PLUGIN: usize = 256;
pub const MAX_ALIASES_PER_COMMAND: usize = 32;
pub const MAX_ARGS_PER_COMMAND: usize = 128;

pub type LoadResult<T> = std::result::Result<T, PluginDiagnostic>;

/// Open a plugin shared library, inspect and validate its exported descriptor, copy metadata into
/// owned Rust values, and immediately drop the OS library handle (releasing file locks on Windows).
pub fn inspect_plugin_library_detailed(path: &Path) -> LoadResult<PluginMeta> {
    if !path.exists() {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::MissingFile,
            format!("plugin file does not exist: {}", path.display()),
        ));
    }

    // SAFETY: Caller has selected a plugin shared library candidate; we validate its entry symbol
    // and ABI contract before trusting any descriptor fields.
    let lib = unsafe { Library::new(path) }.map_err(|err| classify_library_load_error(path, &err))?;

    let desc_ptr = resolve_descriptor_ptr(&lib, path)?;
    // SAFETY: `desc_ptr` comes from `tunr_plugin_entry()` inside `lib`, which stays alive for this call.
    let meta = unsafe { extract_descriptor_meta(desc_ptr, path)? };

    drop(lib);
    Ok(meta)
}

/// Convenience wrapper converting [`PluginDiagnostic`] into [`TunrError::Plugin`].
pub fn inspect_plugin_library(path: &Path) -> Result<PluginMeta> {
    inspect_plugin_library_detailed(path).map_err(PluginDiagnostic::into_tunr_error)
}

fn classify_library_load_error(path: &Path, err: &libloading::Error) -> PluginDiagnostic {
    let raw = err.to_string();
    let lower = raw.to_ascii_lowercase();
    let hint = if lower.contains("wrong elf class")
        || lower.contains("incompatible architecture")
        || lower.contains("not a valid win32 application")
        || lower.contains("bad cpu type")
        || lower.contains("mach-o")
    {
        "verify the plugin was compiled for the same OS and CPU architecture as `tunr`"
    } else if lower.contains("cannot open shared object")
        || lower.contains("module could not be found")
        || lower.contains("image not found")
        || lower.contains("undefined symbol")
    {
        "check that all runtime shared-library dependencies of this plugin are installed and visible to the OS loader"
    } else if lower.contains("permission denied") || lower.contains("operation not permitted") {
        "check file permissions (and macOS quarantine/codesigning attributes if applicable)"
    } else {
        "ensure the file is a valid compiled shared library for this platform"
    };

    PluginDiagnostic::new(
        PluginErrorKind::LibraryLoadFailed,
        format!("failed to load library {}: {raw}", path.display()),
    )
    .with_hint(hint)
}

/// Active handle to a loaded plugin shared library kept open for command execution.
///
/// Runs the optional `shutdown` hook on [`Drop`] BEFORE unloading the underlying [`Library`].
pub struct LoadedPluginLibrary {
    path: PathBuf,
    // Declared before `_lib` so fields drop in declaration order (shutdown runs in `Drop::drop`
    // before any field drops, and `_lib` stays alive throughout `Drop::drop`).
    init_fn: Option<TunrPluginInitFn>,
    shutdown_fn: Option<TunrPluginShutdownFn>,
    initialized: bool,
    commands: Vec<(String, TunrCommandExecuteFn)>,
    _lib: Library,
}

impl LoadedPluginLibrary {
    /// Open and validate `path` for command execution.
    pub fn open(path: &Path) -> Result<Self> {
        // SAFETY: Opening validated plugin binary for execution.
        let lib = unsafe { Library::new(path) }
            .map_err(|err| classify_library_load_error(path, &err).into_tunr_error())?;

        let desc_ptr = resolve_descriptor_ptr(&lib, path).map_err(PluginDiagnostic::into_tunr_error)?;
        // SAFETY: `lib` remains alive inside `Self` for the lifetime of extracted function pointers.
        let desc =
            unsafe { validate_descriptor_ptr(desc_ptr, path) }.map_err(PluginDiagnostic::into_tunr_error)?;

        let mut commands = Vec::with_capacity(desc.commands_len);
        if desc.commands_len > MAX_COMMANDS_PER_PLUGIN {
            return Err(PluginDiagnostic::new(
                PluginErrorKind::InvalidDescriptor,
                format!(
                    "{}: commands_len={} exceeds maximum of {MAX_COMMANDS_PER_PLUGIN}",
                    path.display(),
                    desc.commands_len
                ),
            )
            .into_tunr_error());
        }
        if desc.commands_len > 0 {
            if desc.commands.is_null() {
                return Err(PluginDiagnostic::new(
                    PluginErrorKind::InvalidDescriptor,
                    format!(
                        "{}: descriptor has commands_len={} but null commands pointer",
                        path.display(),
                        desc.commands_len
                    ),
                )
                .into_tunr_error());
            }
            // SAFETY: Validated non-null `commands` slice of `commands_len` entries inside `lib`.
            let specs = unsafe { std::slice::from_raw_parts(desc.commands, desc.commands_len) };
            for spec in specs {
                let name = unsafe { read_required_cstr(spec.name, "command name", path) }
                    .map_err(PluginDiagnostic::into_tunr_error)?;
                commands.push((name, spec.execute));
            }
        }

        Ok(Self {
            path: path.to_path_buf(),
            init_fn: desc.init,
            shutdown_fn: desc.shutdown,
            initialized: false,
            commands,
            _lib: lib,
        })
    }

    /// Run the plugin's optional `init` hook once prior to executing a command, surfacing any
    /// diagnostic written via `host.set_error(...)`.
    pub fn run_init(
        &mut self,
        host_api: &TunrHostApi,
        host_state: &HostState,
        plugin_name: &str,
    ) -> Result<()> {
        if self.initialized {
            return Ok(());
        }
        if let Some(init) = self.init_fn {
            // SAFETY: `host_api` is valid for the duration of `init`, and `self._lib` is alive.
            let status = unsafe { init(host_api as *const TunrHostApi) };
            if status != TUNR_OK {
                if let Some(msg) = host_state.take_error()
                    && !msg.trim().is_empty()
                {
                    return Err(TunrError::Plugin(format!(
                        "[plugin:{plugin_name}] init failed: {}",
                        msg.trim()
                    )));
                }
                return Err(TunrError::Plugin(format!(
                    "[plugin:{plugin_name}] init failed ({}, code {status}) in {}",
                    abi_status_label(status),
                    self.path.display()
                )));
            }
        }
        self.initialized = true;
        Ok(())
    }

    /// Look up the execution callback for command `name`.
    pub fn resolve_command_fn(&self, name: &str) -> Result<TunrCommandExecuteFn> {
        self.commands
            .iter()
            .find(|(cmd_name, _)| cmd_name == name)
            .map(|(_, f)| *f)
            .ok_or_else(|| {
                TunrError::NotFound(format!(
                    "command '{name}' not exported by plugin {}",
                    self.path.display()
                ))
            })
    }
}

impl Drop for LoadedPluginLibrary {
    fn drop(&mut self) {
        if self.initialized
            && let Some(shutdown) = self.shutdown_fn
        {
            // SAFETY: `self._lib` is still alive during `Drop::drop` (fields drop after `drop()`).
            unsafe {
                shutdown();
            }
        }
    }
}

fn resolve_descriptor_ptr(lib: &Library, path: &Path) -> LoadResult<*const TunrPluginDescriptor> {
    // SAFETY: Looking up well-known C entry symbol `tunr_plugin_entry`.
    let entry: libloading::Symbol<'_, TunrPluginEntryFn> =
        unsafe { lib.get(TUNR_PLUGIN_ENTRY_SYMBOL) }.map_err(|err| {
            PluginDiagnostic::new(
                PluginErrorKind::MissingEntrySymbol,
                format!(
                    "{} does not export `tunr_plugin_entry`: {err}",
                    path.display()
                ),
            )
            .with_hint(
                "ensure the plugin exports `tunr_plugin_entry` (e.g. via `tunr_plugin_sdk::export_plugin!` or `TUNR_PLUGIN_EXPORT`)",
            )
        })?;
    // SAFETY: Entry point takes no arguments and returns a static descriptor pointer.
    Ok(unsafe { entry() })
}

unsafe fn validate_descriptor_ptr<'a>(
    desc_ptr: *const TunrPluginDescriptor,
    path: &Path,
) -> LoadResult<&'a TunrPluginDescriptor> {
    if desc_ptr.is_null() {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::InvalidDescriptor,
            format!(
                "{}: `tunr_plugin_entry` returned null descriptor",
                path.display()
            ),
        ));
    }
    // SAFETY: Caller guarantees `desc_ptr` points to a valid `TunrPluginDescriptor` from the loaded plugin.
    let desc = unsafe { &*desc_ptr };
    if desc.abi_version != TUNR_PLUGIN_ABI_VERSION {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::AbiMismatch {
                found: desc.abi_version,
                expected: TUNR_PLUGIN_ABI_VERSION,
            },
            format!(
                "{}: incompatible plugin ABI v{} (host supports v{})",
                path.display(),
                desc.abi_version,
                TUNR_PLUGIN_ABI_VERSION
            ),
        )
        .with_hint(format!(
            "rebuild this plugin against tunr-plugin-sdk / tunr_plugin.h ABI v{TUNR_PLUGIN_ABI_VERSION}"
        )));
    }
    let expected_size = std::mem::size_of::<TunrPluginDescriptor>();
    if desc.struct_size < expected_size {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::InvalidDescriptor,
            format!(
                "{}: invalid descriptor struct_size {} (expected >= {expected_size})",
                path.display(),
                desc.struct_size
            ),
        )
        .with_hint("ensure struct_size is initialized with sizeof(TunrPluginDescriptor)"));
    }
    Ok(desc)
}

/// Extract and validate an owned [`PluginMeta`] snapshot from a raw [`TunrPluginDescriptor`].
///
/// # Safety
/// `desc_ptr` must be null or point to a valid [`TunrPluginDescriptor`] whose nested pointers
/// remain readable for the duration of this call.
pub unsafe fn extract_descriptor_meta(
    desc_ptr: *const TunrPluginDescriptor,
    path: &Path,
) -> LoadResult<PluginMeta> {
    // SAFETY: Validated by `validate_descriptor_ptr`.
    let desc = unsafe { validate_descriptor_ptr(desc_ptr, path)? };

    let name = unsafe { read_required_cstr(desc.name, "plugin name", path)? };
    if !is_valid_plugin_identifier(&name) {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::InvalidIdentifier,
            format!(
                "{}: invalid plugin name '{name}' (must match [a-z0-9][a-z0-9_-]{{0,63}})",
                path.display()
            ),
        ));
    }
    let version = unsafe { read_required_cstr(desc.version, "plugin version", path)? };
    let description = unsafe { read_required_cstr(desc.description, "plugin description", path)? };
    let author = unsafe { read_optional_cstr(desc.author, "plugin author", path)? };

    if desc.commands_len > MAX_COMMANDS_PER_PLUGIN {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::InvalidDescriptor,
            format!(
                "{}: commands_len={} exceeds maximum of {MAX_COMMANDS_PER_PLUGIN}",
                path.display(),
                desc.commands_len
            ),
        ));
    }

    let mut commands = Vec::with_capacity(desc.commands_len);
    let mut seen_cmd_tokens: HashSet<String> = HashSet::new();
    if desc.commands_len > 0 {
        if desc.commands.is_null() {
            return Err(PluginDiagnostic::new(
                PluginErrorKind::InvalidDescriptor,
                format!(
                    "{}: commands_len={} with null commands pointer",
                    path.display(),
                    desc.commands_len
                ),
            ));
        }
        // SAFETY: Checked non-null pointer with bounded `commands_len` entries.
        let specs = unsafe { std::slice::from_raw_parts(desc.commands, desc.commands_len) };
        for spec in specs {
            let cmd = unsafe { extract_command_meta(spec, &name, path)? };
            if !seen_cmd_tokens.insert(cmd.name.clone()) {
                return Err(PluginDiagnostic::new(
                    PluginErrorKind::DuplicateDefinition,
                    format!(
                        "{}: plugin '{name}' declares duplicate command or alias '{}'",
                        path.display(),
                        cmd.name
                    ),
                ));
            }
            for alias in &cmd.aliases {
                if !seen_cmd_tokens.insert(alias.clone()) {
                    return Err(PluginDiagnostic::new(
                        PluginErrorKind::DuplicateDefinition,
                        format!(
                            "{}: plugin '{name}' declares duplicate alias '{}' on command '{}'",
                            path.display(),
                            alias,
                            cmd.name
                        ),
                    ));
                }
            }
            commands.push(cmd);
        }
    }

    Ok(PluginMeta {
        abi_version: desc.abi_version,
        name,
        version,
        description,
        author,
        commands,
    })
}

unsafe fn extract_command_meta(
    spec: &TunrCommandSpec,
    plugin_name: &str,
    path: &Path,
) -> LoadResult<PluginCommandMeta> {
    let name = unsafe { read_required_cstr(spec.name, "command name", path)? };
    if !is_valid_plugin_identifier(&name) {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::InvalidIdentifier,
            format!(
                "{}: invalid command name '{name}' (must match [a-z0-9][a-z0-9_-]{{0,63}})",
                path.display()
            ),
        ));
    }
    let about = unsafe { read_required_cstr(spec.about, "command about", path)? };
    let long_about = unsafe { read_optional_cstr(spec.long_about, "command long_about", path)? };
    let usage = unsafe { read_optional_cstr(spec.usage, "command usage", path)? };

    if spec.aliases_len > MAX_ALIASES_PER_COMMAND {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::InvalidDescriptor,
            format!(
                "{}: command '{name}' has aliases_len={} (max {MAX_ALIASES_PER_COMMAND})",
                path.display(),
                spec.aliases_len
            ),
        ));
    }
    let mut aliases = Vec::with_capacity(spec.aliases_len);
    if spec.aliases_len > 0 {
        if spec.aliases.is_null() {
            return Err(PluginDiagnostic::new(
                PluginErrorKind::InvalidDescriptor,
                format!(
                    "{}: command '{name}' has aliases_len={} with null aliases pointer",
                    path.display(),
                    spec.aliases_len
                ),
            ));
        }
        let raw_aliases = unsafe { std::slice::from_raw_parts(spec.aliases, spec.aliases_len) };
        for &alias_ptr in raw_aliases {
            let alias = unsafe { read_required_cstr(alias_ptr, "command alias", path)? };
            if !is_valid_plugin_identifier(&alias) {
                return Err(PluginDiagnostic::new(
                    PluginErrorKind::InvalidIdentifier,
                    format!(
                        "{}: command '{name}' has invalid alias '{alias}'",
                        path.display()
                    ),
                ));
            }
            if alias != name {
                aliases.push(alias);
            }
        }
    }

    if spec.args_len > MAX_ARGS_PER_COMMAND {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::InvalidDescriptor,
            format!(
                "{}: command '{name}' has args_len={} (max {MAX_ARGS_PER_COMMAND})",
                path.display(),
                spec.args_len
            ),
        ));
    }
    let mut args = Vec::with_capacity(spec.args_len);
    let mut seen_arg_names: HashSet<String> = HashSet::new();
    let mut seen_shorts: HashSet<char> = HashSet::new();
    let mut seen_longs: HashSet<String> = HashSet::new();

    if spec.args_len > 0 {
        if spec.args.is_null() {
            return Err(PluginDiagnostic::new(
                PluginErrorKind::InvalidDescriptor,
                format!(
                    "{}: command '{name}' has args_len={} with null args pointer",
                    path.display(),
                    spec.args_len
                ),
            ));
        }
        let raw_args = unsafe { std::slice::from_raw_parts(spec.args, spec.args_len) };
        for arg in raw_args {
            let parsed = unsafe { extract_arg_meta(arg, &name, path)? };

            if !seen_arg_names.insert(parsed.name.clone()) {
                return Err(PluginDiagnostic::new(
                    PluginErrorKind::DuplicateDefinition,
                    format!(
                        "{}: command '{name}' declares duplicate argument name '{}'",
                        path.display(),
                        parsed.name
                    ),
                ));
            }

            if matches!(parsed.kind, PluginArgKind::Flag | PluginArgKind::Option) {
                if let Some(ch) = parsed.short {
                    if ch == 'h' && !spec.custom_help {
                        return Err(PluginDiagnostic::new(
                            PluginErrorKind::DuplicateDefinition,
                            format!(
                                "{}: command '{name}' arg '{}' uses reserved short flag '-h'",
                                path.display(),
                                parsed.name
                            ),
                        )
                        .with_hint(
                            "choose another short flag or set `custom_help: true` on the command",
                        ));
                    }
                    if !seen_shorts.insert(ch) {
                        return Err(PluginDiagnostic::new(
                            PluginErrorKind::DuplicateDefinition,
                            format!(
                                "{}: command '{name}' declares duplicate short flag '-{ch}'",
                                path.display()
                            ),
                        ));
                    }
                }

                let effective_long = parsed.long.clone().or_else(|| {
                    parsed
                        .short
                        .is_none()
                        .then(|| parsed.name.clone())
                });
                if let Some(long) = effective_long {
                    if long == "help" && !spec.custom_help {
                        return Err(PluginDiagnostic::new(
                            PluginErrorKind::DuplicateDefinition,
                            format!(
                                "{}: command '{name}' arg '{}' uses reserved long flag '--help'",
                                path.display(),
                                parsed.name
                            ),
                        )
                        .with_hint(
                            "choose another long flag or set `custom_help: true` on the command",
                        ));
                    }
                    if !seen_longs.insert(long.clone()) {
                        return Err(PluginDiagnostic::new(
                            PluginErrorKind::DuplicateDefinition,
                            format!(
                                "{}: command '{name}' declares duplicate long flag '--{long}'",
                                path.display()
                            ),
                        ));
                    }
                }
            }

            args.push(parsed);
        }
    }

    Ok(PluginCommandMeta {
        plugin_name: plugin_name.to_string(),
        plugin_path: path.to_path_buf(),
        name,
        about,
        long_about,
        usage,
        aliases,
        args,
        pass_through_args: spec.pass_through_args,
        custom_help: spec.custom_help,
        requires_workspace: spec.requires_workspace,
    })
}

unsafe fn extract_arg_meta(
    arg: &TunrArgSpec,
    cmd_name: &str,
    path: &Path,
) -> LoadResult<PluginArgMeta> {
    let name = unsafe { read_required_cstr(arg.name, "arg name", path)? };
    if name.trim().is_empty() || name.chars().any(char::is_whitespace) {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::InvalidIdentifier,
            format!(
                "{}: command '{cmd_name}' declares an invalid argument name '{name}'",
                path.display()
            ),
        ));
    }
    let short = if arg.short == 0 {
        None
    } else {
        let byte = arg.short as u8;
        if !byte.is_ascii_alphanumeric() {
            return Err(PluginDiagnostic::new(
                PluginErrorKind::InvalidIdentifier,
                format!(
                    "{}: command '{cmd_name}' arg '{name}' has invalid short flag",
                    path.display()
                ),
            ));
        }
        Some(byte as char)
    };
    let long = unsafe { read_optional_cstr(arg.long, "arg long", path)? };
    if let Some(ref l) = long
        && (l.starts_with('-') || l.chars().any(char::is_whitespace))
    {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::InvalidIdentifier,
            format!(
                "{}: command '{cmd_name}' arg '{name}' has invalid long flag '{l}' (omit leading '--' and whitespace)",
                path.display()
            ),
        ));
    }
    let help = unsafe { read_optional_cstr(arg.help, "arg help", path)? };
    let value_name = unsafe { read_optional_cstr(arg.value_name, "arg value_name", path)? };
    let default_value =
        unsafe { read_optional_cstr(arg.default_value, "arg default_value", path)? };

    let kind = match arg.kind {
        TUNR_ARG_FLAG => PluginArgKind::Flag,
        TUNR_ARG_OPTION => PluginArgKind::Option,
        TUNR_ARG_POSITIONAL => PluginArgKind::Positional,
        TUNR_ARG_TRAILING => PluginArgKind::Trailing,
        other => {
            return Err(PluginDiagnostic::new(
                PluginErrorKind::InvalidDescriptor,
                format!(
                    "{}: command '{cmd_name}' arg '{name}' has unsupported arg kind {other}",
                    path.display()
                ),
            ));
        }
    };

    Ok(PluginArgMeta {
        name,
        short,
        long,
        help,
        value_name,
        default_value,
        kind,
        required: arg.required,
        multiple: arg.multiple,
    })
}

unsafe fn read_required_cstr(
    ptr: *const c_char,
    field: &str,
    path: &Path,
) -> LoadResult<String> {
    if ptr.is_null() {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::InvalidDescriptor,
            format!(
                "{}: missing required field `{field}` (null pointer)",
                path.display()
            ),
        ));
    }
    // SAFETY: Caller guarantees `ptr` points to a NUL-terminated C string.
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().map_err(|err| {
        PluginDiagnostic::new(
            PluginErrorKind::InvalidDescriptor,
            format!(
                "{}: field `{field}` is not valid UTF-8: {err}",
                path.display()
            ),
        )
    })?;
    if s.trim().is_empty() {
        return Err(PluginDiagnostic::new(
            PluginErrorKind::InvalidDescriptor,
            format!("{}: field `{field}` cannot be empty", path.display()),
        ));
    }
    Ok(s.to_string())
}

unsafe fn read_optional_cstr(
    ptr: *const c_char,
    field: &str,
    path: &Path,
) -> LoadResult<Option<String>> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: Caller guarantees `ptr` points to a NUL-terminated C string.
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().map_err(|err| {
        PluginDiagnostic::new(
            PluginErrorKind::InvalidDescriptor,
            format!(
                "{}: field `{field}` is not valid UTF-8: {err}",
                path.display()
            ),
        )
    })?;
    if s.is_empty() {
        Ok(None)
    } else {
        Ok(Some(s.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use tunr_plugin_sdk::abi::TunrCommandContext;

    unsafe extern "C" fn dummy_exec(_ctx: *const TunrCommandContext) -> i32 {
        TUNR_OK
    }

    #[test]
    fn extract_descriptor_rejects_null_and_wrong_abi_with_hint() {
        let p = Path::new("libbad.so");
        assert!(unsafe { extract_descriptor_meta(std::ptr::null(), p) }.is_err());

        let name = CString::new("bad").unwrap();
        let ver = CString::new("0.1.0").unwrap();
        let desc_str = CString::new("desc").unwrap();
        let wrong_abi = TunrPluginDescriptor {
            abi_version: 999,
            struct_size: std::mem::size_of::<TunrPluginDescriptor>(),
            name: name.as_ptr(),
            version: ver.as_ptr(),
            description: desc_str.as_ptr(),
            author: std::ptr::null(),
            commands: std::ptr::null(),
            commands_len: 0,
            init: None,
            shutdown: None,
        };
        let diag = unsafe { extract_descriptor_meta(&wrong_abi, p) }.unwrap_err();
        assert_eq!(
            diag.kind,
            PluginErrorKind::AbiMismatch {
                found: 999,
                expected: TUNR_PLUGIN_ABI_VERSION
            }
        );
        assert!(diag.hint.as_deref().unwrap_or("").contains("rebuild"));
    }

    #[test]
    fn extract_descriptor_validates_command_and_args() {
        let p = Path::new("libgood.so");
        let pname = CString::new("good-plugin").unwrap();
        let ver = CString::new("1.2.3").unwrap();
        let pdesc = CString::new("A good plugin").unwrap();
        let cname = CString::new("hello").unwrap();
        let cabout = CString::new("Say hello").unwrap();
        let aname = CString::new("shout").unwrap();
        let along = CString::new("shout").unwrap();
        let ahelp = CString::new("Uppercase greeting").unwrap();
        let arg = TunrArgSpec {
            name: aname.as_ptr(),
            short: b's' as c_char,
            long: along.as_ptr(),
            help: ahelp.as_ptr(),
            value_name: std::ptr::null(),
            default_value: std::ptr::null(),
            kind: TUNR_ARG_FLAG,
            required: false,
            multiple: false,
        };
        let cmd = TunrCommandSpec {
            name: cname.as_ptr(),
            about: cabout.as_ptr(),
            long_about: std::ptr::null(),
            usage: std::ptr::null(),
            aliases: std::ptr::null(),
            aliases_len: 0,
            args: &arg,
            args_len: 1,
            pass_through_args: false,
            custom_help: false,
            requires_workspace: false,
            execute: dummy_exec,
        };
        let desc = TunrPluginDescriptor {
            abi_version: TUNR_PLUGIN_ABI_VERSION,
            struct_size: std::mem::size_of::<TunrPluginDescriptor>(),
            name: pname.as_ptr(),
            version: ver.as_ptr(),
            description: pdesc.as_ptr(),
            author: std::ptr::null(),
            commands: &cmd,
            commands_len: 1,
            init: None,
            shutdown: None,
        };

        let meta = unsafe { extract_descriptor_meta(&desc, p) }.unwrap();
        assert_eq!(meta.name, "good-plugin");
        assert_eq!(meta.commands.len(), 1);
        assert_eq!(meta.commands[0].name, "hello");
        assert_eq!(meta.commands[0].args[0].short, Some('s'));
        assert_eq!(meta.commands[0].args[0].kind, PluginArgKind::Flag);
    }

    #[test]
    fn extract_descriptor_rejects_duplicate_args_flags_and_reserved_help() {
        let p = Path::new("libdup.so");
        let pname = CString::new("dup-plugin").unwrap();
        let ver = CString::new("0.1.0").unwrap();
        let pdesc = CString::new("Dup").unwrap();
        let cname = CString::new("demo").unwrap();
        let cabout = CString::new("Demo").unwrap();
        let a1 = CString::new("one").unwrap();
        let a2 = CString::new("two").unwrap();
        let help_long = CString::new("help").unwrap();

        // Duplicate short flag `-n`
        let dup_short_args = [
            TunrArgSpec {
                name: a1.as_ptr(),
                short: b'n' as c_char,
                long: std::ptr::null(),
                help: std::ptr::null(),
                value_name: std::ptr::null(),
                default_value: std::ptr::null(),
                kind: TUNR_ARG_FLAG,
                required: false,
                multiple: false,
            },
            TunrArgSpec {
                name: a2.as_ptr(),
                short: b'n' as c_char,
                long: std::ptr::null(),
                help: std::ptr::null(),
                value_name: std::ptr::null(),
                default_value: std::ptr::null(),
                kind: TUNR_ARG_FLAG,
                required: false,
                multiple: false,
            },
        ];
        let cmd_dup = TunrCommandSpec {
            name: cname.as_ptr(),
            about: cabout.as_ptr(),
            long_about: std::ptr::null(),
            usage: std::ptr::null(),
            aliases: std::ptr::null(),
            aliases_len: 0,
            args: dup_short_args.as_ptr(),
            args_len: dup_short_args.len(),
            pass_through_args: false,
            custom_help: false,
            requires_workspace: false,
            execute: dummy_exec,
        };
        let desc_dup = TunrPluginDescriptor {
            abi_version: TUNR_PLUGIN_ABI_VERSION,
            struct_size: std::mem::size_of::<TunrPluginDescriptor>(),
            name: pname.as_ptr(),
            version: ver.as_ptr(),
            description: pdesc.as_ptr(),
            author: std::ptr::null(),
            commands: &cmd_dup,
            commands_len: 1,
            init: None,
            shutdown: None,
        };
        let err = unsafe { extract_descriptor_meta(&desc_dup, p) }.unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::DuplicateDefinition);
        assert!(err.message.contains("duplicate short flag '-n'"));

        // Reserved `--help` when custom_help == false
        let help_arg = TunrArgSpec {
            name: a1.as_ptr(),
            short: 0,
            long: help_long.as_ptr(),
            help: std::ptr::null(),
            value_name: std::ptr::null(),
            default_value: std::ptr::null(),
            kind: TUNR_ARG_FLAG,
            required: false,
            multiple: false,
        };
        let cmd_help = TunrCommandSpec {
            name: cname.as_ptr(),
            about: cabout.as_ptr(),
            long_about: std::ptr::null(),
            usage: std::ptr::null(),
            aliases: std::ptr::null(),
            aliases_len: 0,
            args: &help_arg,
            args_len: 1,
            pass_through_args: false,
            custom_help: false,
            requires_workspace: false,
            execute: dummy_exec,
        };
        let desc_help = TunrPluginDescriptor {
            abi_version: TUNR_PLUGIN_ABI_VERSION,
            struct_size: std::mem::size_of::<TunrPluginDescriptor>(),
            name: pname.as_ptr(),
            version: ver.as_ptr(),
            description: pdesc.as_ptr(),
            author: std::ptr::null(),
            commands: &cmd_help,
            commands_len: 1,
            init: None,
            shutdown: None,
        };
        let err = unsafe { extract_descriptor_meta(&desc_help, p) }.unwrap_err();
        assert_eq!(err.kind, PluginErrorKind::DuplicateDefinition);
        assert!(err.message.contains("--help"));
        assert!(err.hint.is_some());
    }

    #[test]
    fn extract_descriptor_rejects_invalid_identifiers_and_oversized_counts() {
        let p = Path::new("libbadname.so");
        let pname = CString::new("../escape").unwrap();
        let ver = CString::new("0.1.0").unwrap();
        let pdesc = CString::new("Bad name").unwrap();
        let desc = TunrPluginDescriptor {
            abi_version: TUNR_PLUGIN_ABI_VERSION,
            struct_size: std::mem::size_of::<TunrPluginDescriptor>(),
            name: pname.as_ptr(),
            version: ver.as_ptr(),
            description: pdesc.as_ptr(),
            author: std::ptr::null(),
            commands: std::ptr::null(),
            commands_len: 0,
            init: None,
            shutdown: None,
        };
        assert_eq!(
            unsafe { extract_descriptor_meta(&desc, p) }.unwrap_err().kind,
            PluginErrorKind::InvalidIdentifier
        );

        let good_name = CString::new("ok").unwrap();
        let oversized = TunrPluginDescriptor {
            abi_version: TUNR_PLUGIN_ABI_VERSION,
            struct_size: std::mem::size_of::<TunrPluginDescriptor>(),
            name: good_name.as_ptr(),
            version: ver.as_ptr(),
            description: pdesc.as_ptr(),
            author: std::ptr::null(),
            commands: std::ptr::null(),
            commands_len: MAX_COMMANDS_PER_PLUGIN + 1,
            init: None,
            shutdown: None,
        };
        assert_eq!(
            unsafe { extract_descriptor_meta(&oversized, p) }
                .unwrap_err()
                .kind,
            PluginErrorKind::InvalidDescriptor
        );
    }
}

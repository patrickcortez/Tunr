//! Stable `#[repr(C)]` ABI contract shared between the Tunr host binary and native plugins
//! (`.dll` on Windows, `.so` on Linux/Android, `.dylib` on macOS).
//!
//! Keep all struct layouts, field orders, and constant values strictly synchronized with
//! `include/tunr_plugin.h`.

use std::ffi::{c_char, c_void};

/// Current plugin ABI version. Host rejects plugins built for a different version.
pub const TUNR_PLUGIN_ABI_VERSION: u32 = 1;

/// Exported C symbol name every Tunr plugin shared library must provide.
pub const TUNR_PLUGIN_ENTRY_SYMBOL: &[u8] = b"tunr_plugin_entry\0";

// ---------------------------------------------------------------------------
// Status codes returned across FFI
// ---------------------------------------------------------------------------

pub const TUNR_OK: i32 = 0;
pub const TUNR_ERR_GENERIC: i32 = -1;
pub const TUNR_ERR_INVALID_ARG: i32 = -2;
pub const TUNR_ERR_NOT_FOUND: i32 = -3;
pub const TUNR_ERR_NOT_INITIALIZED: i32 = -4;
pub const TUNR_ERR_IPC: i32 = -5;
pub const TUNR_ERR_IO: i32 = -6;
pub const TUNR_ERR_UNSUPPORTED_OP: i32 = -7;
pub const TUNR_ERR_PANIC: i32 = -8;
pub const TUNR_ERR_ALREADY_EXISTS: i32 = -9;
pub const TUNR_ERR_AMBIGUOUS: i32 = -10;

// ---------------------------------------------------------------------------
// Log levels
// ---------------------------------------------------------------------------

pub const TUNR_LOG_ERROR: u32 = 1;
pub const TUNR_LOG_WARN: u32 = 2;
pub const TUNR_LOG_INFO: u32 = 3;
pub const TUNR_LOG_DEBUG: u32 = 4;

// ---------------------------------------------------------------------------
// Declarative CLI argument kinds
// ---------------------------------------------------------------------------

pub const TUNR_ARG_FLAG: u32 = 0;
pub const TUNR_ARG_OPTION: u32 = 1;
pub const TUNR_ARG_POSITIONAL: u32 = 2;
pub const TUNR_ARG_TRAILING: u32 = 3;

// ---------------------------------------------------------------------------
// Core FFI structs
// ---------------------------------------------------------------------------

/// Owned byte buffer allocated by the Tunr host and returned to a plugin.
///
/// Plugins MUST release non-null buffers via `(host.free_buffer)(buf)` so deallocation
/// always happens in the host's allocator.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct TunrHostBuffer {
    pub ptr: *mut u8,
    pub len: usize,
    pub cap: usize,
}

impl TunrHostBuffer {
    pub const fn empty() -> Self {
        Self {
            ptr: std::ptr::null_mut(),
            len: 0,
            cap: 0,
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.ptr.is_null() || self.len == 0
    }
}

/// Host callback vtable provided to plugins during `init` and command execution.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct TunrHostApi {
    pub abi_version: u32,
    pub struct_size: usize,
    pub host_ctx: *mut c_void,
    pub free_buffer: unsafe extern "C" fn(buf: TunrHostBuffer),
    pub set_error: unsafe extern "C" fn(host_ctx: *mut c_void, msg: *const u8, len: usize),
    pub log: unsafe extern "C" fn(host_ctx: *mut c_void, level: u32, msg: *const u8, len: usize),
    pub call: unsafe extern "C" fn(
        host_ctx: *mut c_void,
        op_ptr: *const u8,
        op_len: usize,
        req_json_ptr: *const u8,
        req_json_len: usize,
        out_resp_json: *mut TunrHostBuffer,
        out_err_msg: *mut TunrHostBuffer,
    ) -> i32,
}

/// A single parsed argument entry extracted from clap matches.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct TunrParsedArg {
    pub name: *const c_char,
    pub values: *const *const c_char,
    pub values_len: usize,
    pub present: bool,
}

/// Runtime invocation context passed to a plugin command's `execute` callback.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct TunrCommandContext {
    pub abi_version: u32,
    pub struct_size: usize,
    pub command_name: *const c_char,
    pub raw_args: *const *const c_char,
    pub raw_args_len: usize,
    pub parsed_args: *const TunrParsedArg,
    pub parsed_args_len: usize,
    pub host: *const TunrHostApi,
}

/// Declarative CLI argument specification merged into `tunr`'s `clap` command tree.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct TunrArgSpec {
    pub name: *const c_char,
    /// Single ASCII short flag character, or `0` if none.
    pub short: c_char,
    /// Optional long flag name without leading `--` (nullable).
    pub long: *const c_char,
    /// Optional help string (nullable).
    pub help: *const c_char,
    /// Optional value placeholder name such as `"DIR"` (nullable).
    pub value_name: *const c_char,
    /// Optional default value string (nullable).
    pub default_value: *const c_char,
    /// One of `TUNR_ARG_*`.
    pub kind: u32,
    pub required: bool,
    pub multiple: bool,
}

/// Function pointer signature for a plugin command handler.
pub type TunrCommandExecuteFn = unsafe extern "C" fn(ctx: *const TunrCommandContext) -> i32;

/// Function pointer signature for optional plugin initialization before command execution.
pub type TunrPluginInitFn = unsafe extern "C" fn(host: *const TunrHostApi) -> i32;

/// Function pointer signature for optional plugin teardown before library unload.
pub type TunrPluginShutdownFn = unsafe extern "C" fn();

/// Function pointer signature for the required `tunr_plugin_entry` symbol.
pub type TunrPluginEntryFn = unsafe extern "C" fn() -> *const TunrPluginDescriptor;

/// Metadata and execution entrypoint for a single CLI subcommand provided by a plugin.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct TunrCommandSpec {
    pub name: *const c_char,
    pub about: *const c_char,
    pub long_about: *const c_char,
    pub usage: *const c_char,
    pub aliases: *const *const c_char,
    pub aliases_len: usize,
    pub args: *const TunrArgSpec,
    pub args_len: usize,
    pub pass_through_args: bool,
    pub custom_help: bool,
    pub requires_workspace: bool,
    pub execute: TunrCommandExecuteFn,
}

/// Top-level descriptor returned by `tunr_plugin_entry()`.
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct TunrPluginDescriptor {
    pub abi_version: u32,
    pub struct_size: usize,
    pub name: *const c_char,
    pub version: *const c_char,
    pub description: *const c_char,
    pub author: *const c_char,
    pub commands: *const TunrCommandSpec,
    pub commands_len: usize,
    pub init: Option<TunrPluginInitFn>,
    pub shutdown: Option<TunrPluginShutdownFn>,
}

// ---------------------------------------------------------------------------
// Sync wrappers enabling `static` descriptors in `export_plugin!`
// ---------------------------------------------------------------------------

/// Transparent `Sync` wrapper around an immutable static C string pointer.
#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct SyncCStrPtr(pub *const c_char);
// SAFETY: Used exclusively for immutable `'static` NUL-terminated byte literals.
unsafe impl Sync for SyncCStrPtr {}

/// Transparent `Sync` wrapper around an immutable static [`TunrArgSpec`].
#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct SyncArgSpec(pub TunrArgSpec);
// SAFETY: Contains only immutable `'static` pointers and scalar values.
unsafe impl Sync for SyncArgSpec {}

/// Transparent `Sync` wrapper around an immutable static [`TunrCommandSpec`].
#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct SyncCommandSpec(pub TunrCommandSpec);
// SAFETY: Contains only immutable `'static` pointers, function pointers, and scalars.
unsafe impl Sync for SyncCommandSpec {}

/// Transparent `Sync` wrapper around an immutable static [`TunrPluginDescriptor`].
#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct SyncPluginDescriptor(pub TunrPluginDescriptor);
// SAFETY: Contains only immutable `'static` pointers, function pointers, and scalars.
unsafe impl Sync for SyncPluginDescriptor {}

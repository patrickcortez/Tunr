//! Compile-time helpers and the [`export_plugin!`] macro for zero-boilerplate Rust plugins.

use std::ffi::{CStr, c_char};

use crate::abi::{
    SyncArgSpec, SyncCStrPtr, TUNR_ARG_FLAG, TUNR_ARG_OPTION, TUNR_ARG_POSITIONAL,
    TUNR_ARG_TRAILING, TunrArgSpec,
};

/// Convert a `&'static CStr` literal (`c"..."`) into a `SyncCStrPtr`.
pub const fn cstr_ptr(s: &'static CStr) -> SyncCStrPtr {
    SyncCStrPtr(s.as_ptr())
}

/// Const constructor for a boolean flag argument (`--flag` / `-f`).
pub const fn flag_arg(
    name: &'static CStr,
    short: Option<u8>,
    long: Option<&'static CStr>,
    help: Option<&'static CStr>,
) -> SyncArgSpec {
    SyncArgSpec(TunrArgSpec {
        name: name.as_ptr(),
        short: match short {
            Some(b) => b as c_char,
            None => 0,
        },
        long: match long {
            Some(s) => s.as_ptr(),
            None => std::ptr::null(),
        },
        help: match help {
            Some(s) => s.as_ptr(),
            None => std::ptr::null(),
        },
        value_name: std::ptr::null(),
        default_value: std::ptr::null(),
        kind: TUNR_ARG_FLAG,
        required: false,
        multiple: false,
    })
}

/// Const constructor for a value-taking option (`--key <VALUE>` / `-k <VALUE>`).
pub const fn option_arg(
    name: &'static CStr,
    short: Option<u8>,
    long: Option<&'static CStr>,
    value_name: Option<&'static CStr>,
    default_value: Option<&'static CStr>,
    help: Option<&'static CStr>,
    required: bool,
    multiple: bool,
) -> SyncArgSpec {
    SyncArgSpec(TunrArgSpec {
        name: name.as_ptr(),
        short: match short {
            Some(b) => b as c_char,
            None => 0,
        },
        long: match long {
            Some(s) => s.as_ptr(),
            None => std::ptr::null(),
        },
        help: match help {
            Some(s) => s.as_ptr(),
            None => std::ptr::null(),
        },
        value_name: match value_name {
            Some(s) => s.as_ptr(),
            None => std::ptr::null(),
        },
        default_value: match default_value {
            Some(s) => s.as_ptr(),
            None => std::ptr::null(),
        },
        kind: TUNR_ARG_OPTION,
        required,
        multiple,
    })
}

/// Const constructor for a positional argument.
pub const fn positional_arg(
    name: &'static CStr,
    value_name: Option<&'static CStr>,
    help: Option<&'static CStr>,
    required: bool,
    multiple: bool,
) -> SyncArgSpec {
    SyncArgSpec(TunrArgSpec {
        name: name.as_ptr(),
        short: 0,
        long: std::ptr::null(),
        help: match help {
            Some(s) => s.as_ptr(),
            None => std::ptr::null(),
        },
        value_name: match value_name {
            Some(s) => s.as_ptr(),
            None => std::ptr::null(),
        },
        default_value: std::ptr::null(),
        kind: TUNR_ARG_POSITIONAL,
        required,
        multiple,
    })
}

/// Const constructor for a trailing catch-all argument (`[ARGS...]`).
pub const fn trailing_arg(
    name: &'static CStr,
    value_name: Option<&'static CStr>,
    help: Option<&'static CStr>,
) -> SyncArgSpec {
    SyncArgSpec(TunrArgSpec {
        name: name.as_ptr(),
        short: 0,
        long: std::ptr::null(),
        help: match help {
            Some(s) => s.as_ptr(),
            None => std::ptr::null(),
        },
        value_name: match value_name {
            Some(s) => s.as_ptr(),
            None => std::ptr::null(),
        },
        default_value: std::ptr::null(),
        kind: TUNR_ARG_TRAILING,
        required: false,
        multiple: true,
    })
}

/// Helper macro turning a Rust string literal into a NUL-terminated `*const c_char`.
#[macro_export]
macro_rules! c_lit {
    ($lit:literal) => {
        concat!($lit, "\0").as_ptr() as *const ::std::ffi::c_char
    };
}

/// Export a Tunr native plugin with panic-safe `extern "C"` trampolines and `tunr_plugin_entry`.
///
/// # Example
/// ```ignore
/// use tunr_plugin_sdk::prelude::*;
///
/// fn handle_hi(ctx: &Context<'_>) -> PluginResult<()> {
///     println!("Hi {}!", ctx.arg("name").unwrap_or("world"));
///     Ok(())
/// }
///
/// tunr_plugin_sdk::export_plugin! {
///     name: "example",
///     version: "0.1.0",
///     description: "Example plugin",
///     author: "Tunr",
///     commands: [
///         {
///             name: "hi",
///             about: "Greet the user",
///             args: [
///                 option_arg(c"name", Some(b'n'), Some(c"name"), Some(c"NAME"), None, Some(c"Name to greet"), false, false),
///             ],
///             handler: handle_hi,
///         }
///     ]
/// }
/// ```
#[macro_export]
macro_rules! export_plugin {
    (
        name: $name:literal,
        version: $version:literal,
        description: $description:literal,
        $(author: $author:literal,)?
        $(init: $init_fn:path,)?
        $(shutdown: $shutdown_fn:path,)?
        commands: [
            $(
                {
                    name: $cmd_name:literal,
                    about: $cmd_about:literal,
                    $(long_about: $cmd_long_about:literal,)?
                    $(usage: $cmd_usage:literal,)?
                    $(aliases: [ $($cmd_alias:literal),* $(,)? ],)?
                    $(args: [ $($cmd_arg:expr),* $(,)? ],)?
                    $(pass_through_args: $cmd_pass_through:expr,)?
                    $(custom_help: $cmd_custom_help:expr,)?
                    $(requires_workspace: $cmd_req_ws:expr,)?
                    handler: $cmd_handler:path $(,)?
                }
            ),* $(,)?
        ] $(,)?
    ) => {
        const _: () = {
            // Optional init trampoline
            $(
                unsafe extern "C" fn __tunr_plugin_init(
                    host: *const $crate::abi::TunrHostApi,
                ) -> i32 {
                    // SAFETY: Host passes a valid `TunrHostApi` pointer for the duration of `init`.
                    unsafe { $crate::host::invoke_init_handler(host, $init_fn) }
                }
            )?

            // Optional shutdown trampoline
            $(
                unsafe extern "C" fn __tunr_plugin_shutdown() {
                    $crate::host::invoke_shutdown_handler($shutdown_fn);
                }
            )?

            static __TUNR_PLUGIN_COMMANDS: &[$crate::abi::SyncCommandSpec] = &[
                $(
                    {
                        unsafe extern "C" fn __cmd_trampoline(
                            ctx: *const $crate::abi::TunrCommandContext,
                        ) -> i32 {
                            // SAFETY: Host passes a valid `TunrCommandContext` pointer.
                            unsafe { $crate::host::invoke_command_handler(ctx, $cmd_handler) }
                        }

                        static __ALIASES: &[$crate::abi::SyncCStrPtr] = &[
                            $(
                                $(
                                    $crate::abi::SyncCStrPtr($crate::c_lit!($cmd_alias)),
                                )*
                            )?
                        ];

                        static __ARGS: &[$crate::abi::SyncArgSpec] = &[
                            $(
                                $(
                                    $cmd_arg,
                                )*
                            )?
                        ];

                        $crate::abi::SyncCommandSpec($crate::abi::TunrCommandSpec {
                            name: $crate::c_lit!($cmd_name),
                            about: $crate::c_lit!($cmd_about),
                            long_about: $crate::__opt_c_lit!($($cmd_long_about)?),
                            usage: $crate::__opt_c_lit!($($cmd_usage)?),
                            aliases: if __ALIASES.is_empty() {
                                ::std::ptr::null()
                            } else {
                                __ALIASES.as_ptr() as *const *const ::std::ffi::c_char
                            },
                            aliases_len: __ALIASES.len(),
                            args: if __ARGS.is_empty() {
                                ::std::ptr::null()
                            } else {
                                __ARGS.as_ptr() as *const $crate::abi::TunrArgSpec
                            },
                            args_len: __ARGS.len(),
                            pass_through_args: $crate::__opt_bool!($($cmd_pass_through)? ; false),
                            custom_help: $crate::__opt_bool!($($cmd_custom_help)? ; false),
                            requires_workspace: $crate::__opt_bool!($($cmd_req_ws)? ; false),
                            execute: __cmd_trampoline,
                        })
                    }
                ),*
            ];

            static __TUNR_PLUGIN_DESCRIPTOR: $crate::abi::SyncPluginDescriptor =
                $crate::abi::SyncPluginDescriptor($crate::abi::TunrPluginDescriptor {
                    abi_version: $crate::abi::TUNR_PLUGIN_ABI_VERSION,
                    struct_size: ::std::mem::size_of::<$crate::abi::TunrPluginDescriptor>(),
                    name: $crate::c_lit!($name),
                    version: $crate::c_lit!($version),
                    description: $crate::c_lit!($description),
                    author: $crate::__opt_c_lit!($($author)?),
                    commands: if __TUNR_PLUGIN_COMMANDS.is_empty() {
                        ::std::ptr::null()
                    } else {
                        __TUNR_PLUGIN_COMMANDS.as_ptr() as *const $crate::abi::TunrCommandSpec
                    },
                    commands_len: __TUNR_PLUGIN_COMMANDS.len(),
                    init: $crate::__opt_fn!($($init_fn => __tunr_plugin_init)?),
                    shutdown: $crate::__opt_fn!($($shutdown_fn => __tunr_plugin_shutdown)?),
                });

            #[unsafe(no_mangle)]
            pub extern "C" fn tunr_plugin_entry() -> *const $crate::abi::TunrPluginDescriptor {
                &__TUNR_PLUGIN_DESCRIPTOR.0 as *const $crate::abi::TunrPluginDescriptor
            }
        };
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __opt_c_lit {
    () => {
        ::std::ptr::null()
    };
    ($lit:literal) => {
        $crate::c_lit!($lit)
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __opt_bool {
    (; $default:expr) => {
        $default
    };
    ($val:expr ; $default:expr) => {
        $val
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __opt_fn {
    () => {
        ::std::option::Option::None
    };
    ($_orig:path => $trampoline:ident) => {
        ::std::option::Option::Some($trampoline)
    };
}

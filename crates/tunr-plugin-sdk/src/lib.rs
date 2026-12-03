//! Tunr Plugin SDK — C ABI definitions, JSON host RPC protocol, and safe Rust wrappers
//! for authoring native shared-library plugins (`.dll` / `.so` / `.dylib`) for Tunr.

pub mod abi;
pub mod host;
pub mod macros;
pub mod protocol;

pub mod prelude {
    pub use crate::abi::{
        TUNR_OK, TUNR_PLUGIN_ABI_VERSION, TunrArgSpec, TunrCommandContext, TunrCommandSpec,
        TunrHostApi, TunrHostBuffer, TunrPluginDescriptor,
    };
    pub use crate::host::{
        ConfigClient, Context, Host, LibraryClient, LogLevel, PlaybackClient, PluginError,
        PluginResult,
    };
    pub use crate::macros::{flag_arg, option_arg, positional_arg, trailing_arg};
    pub use crate::protocol::{
        AddSummaryDto, DaemonStopResponseDto, DeleteOutcomeDto, HostPaths, HostVersion, LibraryDto,
        PlayModeDto, PlayRequestDto, PlayTargetRequestDto, PlaybackStateDto, PlaybackStatusDto,
        PlaylistDto, SongDto, TargetKindDto, UpdateSummaryDto, WorkspaceConfigDto,
    };
}

#[cfg(test)]
mod tests {
    use std::ffi::{CString, c_void};
    use std::mem::ManuallyDrop;
    use std::sync::Mutex;

    use crate::abi::*;
    use crate::host::{Context, LogLevel, PluginError, PluginResult, invoke_command_handler};
    use crate::protocol::*;

    struct MockHostState {
        last_error: Mutex<Option<String>>,
        logs: Mutex<Vec<(u32, String)>>,
    }

    unsafe extern "C" fn mock_free(buf: TunrHostBuffer) {
        if !buf.ptr.is_null() && buf.cap > 0 {
            // SAFETY: Matches `alloc_host_buffer` below.
            let _ = unsafe { Vec::from_raw_parts(buf.ptr, buf.len, buf.cap) };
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

    unsafe extern "C" fn mock_set_error(host_ctx: *mut c_void, msg: *const u8, len: usize) {
        let state = unsafe { &*(host_ctx as *const MockHostState) };
        let text = if msg.is_null() || len == 0 {
            String::new()
        } else {
            let bytes = unsafe { std::slice::from_raw_parts(msg, len) };
            String::from_utf8_lossy(bytes).into_owned()
        };
        *state.last_error.lock().unwrap() = Some(text);
    }

    unsafe extern "C" fn mock_log(host_ctx: *mut c_void, level: u32, msg: *const u8, len: usize) {
        let state = unsafe { &*(host_ctx as *const MockHostState) };
        let bytes = unsafe { std::slice::from_raw_parts(msg, len) };
        state
            .logs
            .lock()
            .unwrap()
            .push((level, String::from_utf8_lossy(bytes).into_owned()));
    }

    unsafe extern "C" fn mock_call(
        _host_ctx: *mut c_void,
        op_ptr: *const u8,
        op_len: usize,
        _req_ptr: *const u8,
        _req_len: usize,
        out_resp: *mut TunrHostBuffer,
        out_err: *mut TunrHostBuffer,
    ) -> i32 {
        let op = unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(op_ptr, op_len)) };
        match op {
            OP_HOST_VERSION => {
                let json = serde_json::to_vec(&HostVersion {
                    tunr_version: "1.0.0".to_string(),
                    abi_version: TUNR_PLUGIN_ABI_VERSION,
                })
                .unwrap();
                unsafe { *out_resp = alloc_host_buffer(json) };
                TUNR_OK
            }
            _ => {
                unsafe { *out_err = alloc_host_buffer(format!("unsupported op: {op}").into_bytes()) };
                TUNR_ERR_UNSUPPORTED_OP
            }
        }
    }

    #[test]
    fn context_reads_args_and_invokes_host_api() {
        let state = MockHostState {
            last_error: Mutex::new(None),
            logs: Mutex::new(Vec::new()),
        };
        let host_api = TunrHostApi {
            abi_version: TUNR_PLUGIN_ABI_VERSION,
            struct_size: std::mem::size_of::<TunrHostApi>(),
            host_ctx: (&state as *const MockHostState) as *mut c_void,
            free_buffer: mock_free,
            set_error: mock_set_error,
            log: mock_log,
            call: mock_call,
        };

        let cmd_name = CString::new("greet").unwrap();
        let raw_a = CString::new("--name").unwrap();
        let raw_b = CString::new("Ada").unwrap();
        let raw_ptrs = [raw_a.as_ptr(), raw_b.as_ptr()];

        let arg_name = CString::new("name").unwrap();
        let arg_val = CString::new("Ada").unwrap();
        let arg_val_ptrs = [arg_val.as_ptr()];
        let parsed = [TunrParsedArg {
            name: arg_name.as_ptr(),
            values: arg_val_ptrs.as_ptr(),
            values_len: arg_val_ptrs.len(),
            present: true,
        }];

        let raw_ctx = TunrCommandContext {
            abi_version: TUNR_PLUGIN_ABI_VERSION,
            struct_size: std::mem::size_of::<TunrCommandContext>(),
            command_name: cmd_name.as_ptr(),
            raw_args: raw_ptrs.as_ptr(),
            raw_args_len: raw_ptrs.len(),
            parsed_args: parsed.as_ptr(),
            parsed_args_len: parsed.len(),
            host: &host_api,
        };

        fn handler(ctx: &Context<'_>) -> PluginResult<()> {
            assert_eq!(ctx.command_name(), "greet");
            assert_eq!(ctx.raw_args(), &["--name", "Ada"]);
            assert!(ctx.flag("name"));
            assert_eq!(ctx.arg("name"), Some("Ada"));
            ctx.log(LogLevel::Info, "hello log");
            let ver = ctx.host_version()?;
            assert_eq!(ver.tunr_version, "1.0.0");
            assert_eq!(ver.abi_version, TUNR_PLUGIN_ABI_VERSION);
            Ok(())
        }

        let code = unsafe { invoke_command_handler(&raw_ctx, handler) };
        assert_eq!(code, TUNR_OK);
        assert_eq!(state.logs.lock().unwrap().as_slice(), &[(TUNR_LOG_INFO, "hello log".to_string())]);
    }

    #[test]
    fn invoke_command_handler_catches_panics_and_reports_errors() {
        let state = MockHostState {
            last_error: Mutex::new(None),
            logs: Mutex::new(Vec::new()),
        };
        let host_api = TunrHostApi {
            abi_version: TUNR_PLUGIN_ABI_VERSION,
            struct_size: std::mem::size_of::<TunrHostApi>(),
            host_ctx: (&state as *const MockHostState) as *mut c_void,
            free_buffer: mock_free,
            set_error: mock_set_error,
            log: mock_log,
            call: mock_call,
        };
        let cmd_name = CString::new("boom").unwrap();
        let raw_ctx = TunrCommandContext {
            abi_version: TUNR_PLUGIN_ABI_VERSION,
            struct_size: std::mem::size_of::<TunrCommandContext>(),
            command_name: cmd_name.as_ptr(),
            raw_args: std::ptr::null(),
            raw_args_len: 0,
            parsed_args: std::ptr::null(),
            parsed_args_len: 0,
            host: &host_api,
        };

        fn panicking_handler(_ctx: &Context<'_>) -> PluginResult<()> {
            panic!("boom inside plugin");
        }

        let code = unsafe { invoke_command_handler(&raw_ctx, panicking_handler) };
        assert_eq!(code, TUNR_ERR_PANIC);
        assert!(
            state
                .last_error
                .lock()
                .unwrap()
                .as_deref()
                .unwrap_or("")
                .contains("boom inside plugin")
        );

        fn err_handler(_ctx: &Context<'_>) -> PluginResult<()> {
            Err(PluginError::not_found("missing track"))
        }

        let code2 = unsafe { invoke_command_handler(&raw_ctx, err_handler) };
        assert_eq!(code2, TUNR_ERR_NOT_FOUND);
        assert_eq!(
            state.last_error.lock().unwrap().as_deref(),
            Some("missing track")
        );
    }

    #[test]
    fn protocol_dtos_round_trip_json() {
        let status = PlaybackStatusDto {
            daemon_running: true,
            state: PlaybackStateDto::Playing,
            mode: PlayModeDto::Shuffle,
            playlist_name: Some("Focus".to_string()),
            current_track: Some(SongDto {
                id: "1".to_string(),
                title: "Track".to_string(),
                artist: Some("Artist".to_string()),
                album: None,
                path: std::path::PathBuf::from("/music/track.mp3"),
                duration_secs: Some(180.5),
            }),
            queue_index: 0,
            queue_len: 1,
            position_secs: 12.0,
            duration_secs: Some(180.5),
            queue: Vec::new(),
            loop_playback: true,
            volume: 65,
        };
        let encoded = serde_json::to_string(&status).unwrap();
        let decoded: PlaybackStatusDto = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, status);
    }
}

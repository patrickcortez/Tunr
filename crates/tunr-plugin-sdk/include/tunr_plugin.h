/*
 * Tunr Native Plugin C ABI Header (ABI v1)
 *
 * Allows writing Tunr CLI command plugins in C, C++, Zig, or any language
 * capable of exporting C symbols from a shared library (.dll / .so / .dylib).
 *
 * Every plugin MUST export:
 *     TUNR_PLUGIN_EXPORT const TunrPluginDescriptor* tunr_plugin_entry(void);
 *
 * Memory ownership rule:
 *   - Any non-null TunrHostBuffer populated by host->call() was allocated by
 *     Tunr and MUST be released via host->free_buffer(buf).
 *   - Strings passed into host functions are borrowed only for the duration of
 *     the call.
 */

#ifndef TUNR_PLUGIN_H
#define TUNR_PLUGIN_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(_WIN32) || defined(__CYGWIN__)
#define TUNR_PLUGIN_EXPORT __declspec(dllexport)
#else
#define TUNR_PLUGIN_EXPORT __attribute__((visibility("default")))
#endif

/* ABI Version */
#define TUNR_PLUGIN_ABI_VERSION 1u

/* Status Codes */
#define TUNR_OK 0
#define TUNR_ERR_GENERIC -1
#define TUNR_ERR_INVALID_ARG -2
#define TUNR_ERR_NOT_FOUND -3
#define TUNR_ERR_NOT_INITIALIZED -4
#define TUNR_ERR_IPC -5
#define TUNR_ERR_IO -6
#define TUNR_ERR_UNSUPPORTED_OP -7
#define TUNR_ERR_PANIC -8
#define TUNR_ERR_ALREADY_EXISTS -9
#define TUNR_ERR_AMBIGUOUS -10

/* Log Levels */
#define TUNR_LOG_ERROR 1u
#define TUNR_LOG_WARN 2u
#define TUNR_LOG_INFO 3u
#define TUNR_LOG_DEBUG 4u

/* Argument Kinds */
#define TUNR_ARG_FLAG 0u
#define TUNR_ARG_OPTION 1u
#define TUNR_ARG_POSITIONAL 2u
#define TUNR_ARG_TRAILING 3u

typedef struct TunrHostBuffer {
    uint8_t *ptr;
    size_t len;
    size_t cap;
} TunrHostBuffer;

typedef struct TunrHostApi {
    uint32_t abi_version;
    size_t struct_size;
    void *host_ctx;
    void (*free_buffer)(TunrHostBuffer buf);
    void (*set_error)(void *host_ctx, const uint8_t *msg, size_t len);
    void (*log)(void *host_ctx, uint32_t level, const uint8_t *msg, size_t len);
    int32_t (*call)(
        void *host_ctx,
        const uint8_t *op_ptr,
        size_t op_len,
        const uint8_t *req_json_ptr,
        size_t req_json_len,
        TunrHostBuffer *out_resp_json,
        TunrHostBuffer *out_err_msg
    );
} TunrHostApi;

typedef struct TunrParsedArg {
    const char *name;
    const char *const *values;
    size_t values_len;
    bool present;
} TunrParsedArg;

typedef struct TunrCommandContext {
    uint32_t abi_version;
    size_t struct_size;
    const char *command_name;
    const char *const *raw_args;
    size_t raw_args_len;
    const TunrParsedArg *parsed_args;
    size_t parsed_args_len;
    const TunrHostApi *host;
} TunrCommandContext;

typedef struct TunrArgSpec {
    const char *name;
    char short_name;        /* 0 if none */
    const char *long_name;  /* nullable, without leading "--" */
    const char *help;       /* nullable */
    const char *value_name; /* nullable */
    const char *default_value; /* nullable */
    uint32_t kind;          /* TUNR_ARG_* */
    bool required;
    bool multiple;
} TunrArgSpec;

typedef int32_t (*TunrCommandExecuteFn)(const TunrCommandContext *ctx);
typedef int32_t (*TunrPluginInitFn)(const TunrHostApi *host);
typedef void (*TunrPluginShutdownFn)(void);

typedef struct TunrCommandSpec {
    const char *name;
    const char *about;
    const char *long_about; /* nullable */
    const char *usage;      /* nullable */
    const char *const *aliases; /* nullable */
    size_t aliases_len;
    const TunrArgSpec *args; /* nullable */
    size_t args_len;
    bool pass_through_args;
    bool custom_help;
    bool requires_workspace;
    TunrCommandExecuteFn execute;
} TunrCommandSpec;

typedef struct TunrPluginDescriptor {
    uint32_t abi_version;
    size_t struct_size;
    const char *name;
    const char *version;
    const char *description;
    const char *author; /* nullable */
    const TunrCommandSpec *commands;
    size_t commands_len;
    TunrPluginInitFn init;         /* nullable */
    TunrPluginShutdownFn shutdown; /* nullable */
} TunrPluginDescriptor;

/*
 * Supported Host API operations for host->call():
 *   Host & Paths:
 *     "host.version"              req: {}
 *     "paths.get"                 req: {}
 *   Library:
 *     "library.load"              req: {}
 *     "library.list_songs"        req: {}
 *     "library.list_playlists"    req: {}
 *     "library.add_files"         req: {"path":"...","folder":false,"playlist_name":null}
 *     "library.add_existing_song" req: {"query":"...","playlist_name":"..."}
 *     "library.create_playlist"   req: {"name":"...","songs":["..."]}
 *     "library.delete"            req: {"target":"...","kind":"auto"|"song"|"playlist"}
 *     "library.update_workspace"  req: {}
 *   Playback IPC:
 *     "playback.status"           req: {}
 *     "playback.play"             req: {"queue":[...],"start_index":0,"mode":"next","playlist_name":null,"loop_playback":false}
 *     "playback.play_target"      req: {"target":"...","mode":"next","kind":"auto","artist":null,"loop_playback":false}
 *     "playback.pause"            req: {}
 *     "playback.resume"           req: {}
 *     "playback.toggle_pause"     req: {}
 *     "playback.stop"             req: {}
 *     "playback.next"             req: {}
 *     "playback.prev"             req: {}
 *     "playback.seek_relative"    req: {"seconds":10.0}
 *     "playback.seek_absolute"    req: {"seconds":0.0}
 *     "playback.set_volume"       req: {"volume":75}
 *     "playback.daemon_stop"      req: {}
 *   Configuration:
 *     "config.workspace_get"      req: {}
 *     "config.plugin_get"         req: {}
 *     "config.plugin_set"         req: {"value":{...}}
 */

static inline int32_t tunr_host_call(
    const TunrHostApi *host,
    const char *op,
    const char *req_json,
    TunrHostBuffer *out_resp,
    TunrHostBuffer *out_err
) {
    const char *payload = req_json ? req_json : "{}";
    if (out_resp) {
        out_resp->ptr = NULL;
        out_resp->len = 0;
        out_resp->cap = 0;
    }
    if (out_err) {
        out_err->ptr = NULL;
        out_err->len = 0;
        out_err->cap = 0;
    }
    return host->call(
        host->host_ctx,
        (const uint8_t *)op,
        strlen(op),
        (const uint8_t *)payload,
        strlen(payload),
        out_resp,
        out_err
    );
}

static inline void tunr_host_free(const TunrHostApi *host, TunrHostBuffer *buf) {
    if (host && buf && buf->ptr) {
        host->free_buffer(*buf);
        buf->ptr = NULL;
        buf->len = 0;
        buf->cap = 0;
    }
}

static inline void tunr_host_set_error(const TunrHostApi *host, const char *msg) {
    if (host && msg) {
        host->set_error(host->host_ctx, (const uint8_t *)msg, strlen(msg));
    }
}

#ifdef __cplusplus
}
#endif

#endif /* TUNR_PLUGIN_H */

#include <stdio.h>
#include "tunr_plugin.h"

static int32_t cmd_c_hello(const TunrCommandContext *ctx) {
    if (!ctx || !ctx->host) {
        return TUNR_ERR_INVALID_ARG;
    }

    const char *target = "world";
    for (size_t i = 0; i < ctx->parsed_args_len; i++) {
        const TunrParsedArg *arg = &ctx->parsed_args[i];
        if (arg->name && strcmp(arg->name, "name") == 0 && arg->present && arg->values_len > 0) {
            target = arg->values[0];
        }
    }

    TunrHostBuffer resp = {0};
    TunrHostBuffer err = {0};
    int32_t rc = tunr_host_call(ctx->host, "host.version", "{}", &resp, &err);
    if (rc != TUNR_OK) {
        if (err.ptr && err.len > 0) {
            ctx->host->set_error(ctx->host->host_ctx, err.ptr, err.len);
        } else {
            tunr_host_set_error(ctx->host, "failed to query host.version");
        }
        tunr_host_free(ctx->host, &resp);
        tunr_host_free(ctx->host, &err);
        return rc;
    }

    printf("Hello from C, %s! Host: %.*s\n", target, (int)resp.len, (const char *)resp.ptr);
    tunr_host_free(ctx->host, &resp);
    tunr_host_free(ctx->host, &err);
    return TUNR_OK;
}

static const char *const C_HELLO_ALIASES[] = {"chi"};

static const TunrArgSpec C_HELLO_ARGS[] = {
    {
        .name = "name",
        .short_name = 'n',
        .long_name = "name",
        .help = "Name to greet",
        .value_name = "NAME",
        .default_value = NULL,
        .kind = TUNR_ARG_OPTION,
        .required = false,
        .multiple = false,
    },
};

static const TunrCommandSpec PLUGIN_COMMANDS[] = {
    {
        .name = "c-hello",
        .about = "Greet the user from a pure C11 shared-library plugin",
        .long_about = NULL,
        .usage = NULL,
        .aliases = C_HELLO_ALIASES,
        .aliases_len = 1,
        .args = C_HELLO_ARGS,
        .args_len = 1,
        .pass_through_args = false,
        .custom_help = false,
        .requires_workspace = false,
        .execute = cmd_c_hello,
    },
};

static const TunrPluginDescriptor PLUGIN_DESCRIPTOR = {
    .abi_version = TUNR_PLUGIN_ABI_VERSION,
    .struct_size = sizeof(TunrPluginDescriptor),
    .name = "c-hello",
    .version = "0.1.0",
    .description = "Minimal C11 example plugin using tunr_plugin.h",
    .author = "Tunr Contributors",
    .commands = PLUGIN_COMMANDS,
    .commands_len = 1,
    .init = NULL,
    .shutdown = NULL,
};

TUNR_PLUGIN_EXPORT const TunrPluginDescriptor *tunr_plugin_entry(void) {
    return &PLUGIN_DESCRIPTOR;
}

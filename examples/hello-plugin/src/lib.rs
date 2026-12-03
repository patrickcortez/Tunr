use serde::{Deserialize, Serialize};
use tunr_plugin_sdk::prelude::*;

#[derive(Debug, Default, Serialize, Deserialize)]
struct HelloConfig {
    default_name: Option<String>,
}

fn handle_hello(ctx: &Context<'_>) -> PluginResult<()> {
    let saved = ctx
        .config()
        .get_plugin::<HelloConfig>()?
        .unwrap_or_default();

    let name = ctx
        .arg("name")
        .map(str::to_string)
        .or(saved.default_name)
        .unwrap_or_else(|| "world".to_string());

    if ctx.flag("save") {
        ctx.config().set_plugin(&HelloConfig {
            default_name: Some(name.clone()),
        })?;
    }

    let ver = ctx.host_version()?;
    let mut greeting = format!("Hello, {name}! (tunr {}, abi v{})", ver.tunr_version, ver.abi_version);
    if ctx.flag("shout") {
        greeting = greeting.to_uppercase();
    }
    println!("{greeting}");
    Ok(())
}

fn handle_stats(ctx: &Context<'_>) -> PluginResult<()> {
    let library = ctx.library().load()?;
    let status = ctx.playback().status()?;

    if ctx.flag("json") {
        let payload = serde_json::json!({
            "songs": library.songs.len(),
            "playlists": library.playlists.len(),
            "daemon_running": status.daemon_running,
            "state": status.state,
            "volume": status.volume,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "Library: {} song(s), {} playlist(s) | Playback: {:?} (daemon_running={}, vol={}%)",
            library.songs.len(),
            library.playlists.len(),
            status.state,
            status.daemon_running,
            status.volume
        );
    }
    Ok(())
}

tunr_plugin_sdk::export_plugin! {
    name: "hello-plugin",
    version: "0.1.0",
    description: "Reference example plugin adding `hello` and `stats` commands",
    author: "Tunr Contributors",
    commands: [
        {
            name: "hello",
            about: "Print a greeting using the Tunr plugin SDK",
            aliases: ["hi"],
            args: [
                option_arg(
                    c"name",
                    Some(b'n'),
                    Some(c"name"),
                    Some(c"NAME"),
                    None,
                    Some(c"Name to greet"),
                    false,
                    false,
                ),
                flag_arg(c"shout", Some(b's'), Some(c"shout"), Some(c"Print greeting in uppercase")),
                flag_arg(c"save", None, Some(c"save"), Some(c"Persist --name as default in plugin config")),
            ],
            requires_workspace: false,
            handler: handle_hello,
        },
        {
            name: "stats",
            about: "Show library and playback status via the Tunr Host API",
            args: [
                flag_arg(c"json", Some(b'j'), Some(c"json"), Some(c"Output statistics as JSON")),
            ],
            requires_workspace: true,
            handler: handle_stats,
        },
    ]
}

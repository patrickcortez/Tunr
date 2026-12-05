use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tunr-plugin-e2e-{label}-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_hello_plugin_cdylib() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let cargo = env!("CARGO");
    let status = Command::new(cargo)
        .current_dir(&manifest_dir)
        .args(["build", "-p", "hello-plugin", "--locked"])
        .status()
        .expect("failed to invoke cargo build for hello-plugin");
    assert!(status.success(), "cargo build -p hello-plugin failed");

    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.join("target"));
    let lib_name = format!(
        "{}hello_plugin.{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_EXTENSION
    );
    let lib_path = target_dir.join("debug").join(lib_name);
    assert!(
        lib_path.is_file(),
        "expected compiled hello-plugin cdylib at {}",
        lib_path.display()
    );
    lib_path
}

fn run_tunr(xdg_config: &Path, xdg_runtime: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tunr"));
    cmd.args(args)
        .env("XDG_CONFIG_HOME", xdg_config)
        .env("XDG_RUNTIME_DIR", xdg_runtime)
        .env_remove("TUNR_PLUGIN_PATH")
        .env_remove("TUNR_NO_PLUGINS");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to run tunr binary")
}

#[test]
fn end_to_end_rust_plugin_lifecycle_and_host_api() {
    let cdylib = build_hello_plugin_cdylib();
    let root = temp_dir("rust-lifecycle");
    let xdg_config = root.join("xdg_config");
    let xdg_runtime = root.join("xdg_runtime");
    let workspace = root.join("workspace");
    fs::create_dir_all(&xdg_config).unwrap();
    fs::create_dir_all(&xdg_runtime).unwrap();

    // 1. Initialize workspace (creates plugins dir too).
    let init_out = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["init", workspace.to_str().unwrap()],
        &[],
    );
    assert!(
        init_out.status.success(),
        "tunr init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let init_stdout = String::from_utf8_lossy(&init_out.stdout);
    assert!(init_stdout.contains("Plugins:"));
    assert!(workspace.join("plugins").is_dir());

    // 2. Install the compiled hello-plugin shared library.
    let install_out = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["plugin", "install", cdylib.to_str().unwrap()],
        &[],
    );
    assert!(
        install_out.status.success(),
        "tunr plugin install failed: {}",
        String::from_utf8_lossy(&install_out.stderr)
    );
    let install_stdout = String::from_utf8_lossy(&install_out.stdout);
    assert!(install_stdout.contains("Installed plugin 'hello-plugin'"));
    assert!(install_stdout.contains("hello, stats"));

    // 3. `tunr --help` surfaces plugin commands as first-class subcommands.
    let help_out = run_tunr(&xdg_config, &xdg_runtime, &["--help"], &[]);
    assert!(help_out.status.success());
    let help_stdout = String::from_utf8_lossy(&help_out.stdout);
    assert!(help_stdout.contains("hello"));
    assert!(help_stdout.contains("stats"));

    // 4. `tunr hello --help` shows declared options/flags.
    let sub_help = run_tunr(&xdg_config, &xdg_runtime, &["hello", "--help"], &[]);
    assert!(sub_help.status.success());
    let sub_help_stdout = String::from_utf8_lossy(&sub_help.stdout);
    assert!(sub_help_stdout.contains("--name"));
    assert!(sub_help_stdout.contains("--shout"));
    assert!(sub_help_stdout.contains("--save"));

    // 5. Run `tunr hello --name Patrick --save`, then verify plugin config persistence via alias `hi --shout`.
    let hello_out = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["hello", "--name", "Patrick", "--save"],
        &[],
    );
    assert!(
        hello_out.status.success(),
        "tunr hello failed: {}",
        String::from_utf8_lossy(&hello_out.stderr)
    );
    let hello_stdout = String::from_utf8_lossy(&hello_out.stdout);
    assert!(hello_stdout.contains("Hello, Patrick!"));
    assert!(hello_stdout.contains("abi v1"));

    let hi_out = run_tunr(&xdg_config, &xdg_runtime, &["hi", "--shout"], &[]);
    assert!(
        hi_out.status.success(),
        "tunr hi failed: {}",
        String::from_utf8_lossy(&hi_out.stderr)
    );
    let hi_stdout = String::from_utf8_lossy(&hi_out.stdout);
    assert!(hi_stdout.contains("HELLO, PATRICK!"));

    // 6. Run `tunr stats --json` (exercises Library + Playback Host APIs).
    let stats_out = run_tunr(&xdg_config, &xdg_runtime, &["stats", "--json"], &[]);
    assert!(
        stats_out.status.success(),
        "tunr stats failed: {}",
        String::from_utf8_lossy(&stats_out.stderr)
    );
    let stats_json: serde_json::Value =
        serde_json::from_slice(&stats_out.stdout).expect("stats --json must emit valid JSON");
    assert_eq!(stats_json["songs"], 0);
    assert_eq!(stats_json["playlists"], 0);
    assert_eq!(stats_json["daemon_running"], false);
    assert_eq!(stats_json["state"], "stopped");

    // 7. `tunr plugin list` and `tunr plugin info`.
    let list_out = run_tunr(&xdg_config, &xdg_runtime, &["plugin", "list"], &[]);
    assert!(list_out.status.success());
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_stdout.contains("hello-plugin"));
    assert!(list_stdout.contains("enabled"));

    let info_out = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["plugin", "info", "hello-plugin"],
        &[],
    );
    assert!(info_out.status.success());
    let info_stdout = String::from_utf8_lossy(&info_out.stdout);
    assert!(info_stdout.contains("ABI:     v1"));
    assert!(info_stdout.contains("hello (aliases: hi)"));

    // 8. `TUNR_NO_PLUGINS=1` escape hatch disables plugin discovery.
    let bypass_out = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["hello"],
        &[("TUNR_NO_PLUGINS", "1")],
    );
    assert!(!bypass_out.status.success());

    // 9. Disable & re-enable plugin (disabled command surfaces actionable enable hint).
    let disable_out = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["plugin", "disable", "hello-plugin"],
        &[],
    );
    assert!(disable_out.status.success());
    let blocked_hello = run_tunr(&xdg_config, &xdg_runtime, &["hello"], &[]);
    assert!(!blocked_hello.status.success());
    let blocked_stderr = String::from_utf8_lossy(&blocked_hello.stderr);
    assert!(
        blocked_stderr.contains("disabled plugin 'hello-plugin'")
            && blocked_stderr.contains("tunr plugin enable hello-plugin"),
        "expected actionable disabled-plugin error, got: {blocked_stderr}"
    );
    let blocked_alias = run_tunr(&xdg_config, &xdg_runtime, &["hi"], &[]);
    assert!(!blocked_alias.status.success());
    assert!(
        String::from_utf8_lossy(&blocked_alias.stderr).contains("disabled plugin 'hello-plugin'")
    );

    let enable_out = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["plugin", "enable", "hello-plugin"],
        &[],
    );
    assert!(enable_out.status.success());
    let restored_hello = run_tunr(&xdg_config, &xdg_runtime, &["hello"], &[]);
    assert!(restored_hello.status.success());

    // 10. Corrupt library file in plugins/ displays structured error + hint and adds note on unknown commands.
    let corrupt_path = workspace.join("plugins").join(format!(
        "libcorrupt.{}",
        std::env::consts::DLL_EXTENSION
    ));
    fs::write(&corrupt_path, b"not a valid shared library").unwrap();

    let list_with_corrupt = run_tunr(&xdg_config, &xdg_runtime, &["plugin", "list"], &[]);
    assert!(list_with_corrupt.status.success());
    let list_corrupt_stdout = String::from_utf8_lossy(&list_with_corrupt.stdout);
    assert!(list_corrupt_stdout.contains("libcorrupt"));
    assert!(list_corrupt_stdout.contains("error"));
    assert!(list_corrupt_stdout.contains("hint:"));

    let unknown_with_corrupt = run_tunr(&xdg_config, &xdg_runtime, &["nonexistent-cmd"], &[]);
    assert!(!unknown_with_corrupt.status.success());
    let unknown_stderr = String::from_utf8_lossy(&unknown_with_corrupt.stderr);
    assert!(
        unknown_stderr.contains("1 plugin(s) failed to load")
            && unknown_stderr.contains("tunr plugin list"),
        "expected broken-plugin hint on unknown command, got: {unknown_stderr}"
    );

    let status_out = run_tunr(&xdg_config, &xdg_runtime, &["status"], &[]);
    assert!(status_out.status.success());

    // 11. Remove plugin cleans up shared library file.
    let remove_out = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["plugin", "remove", "hello-plugin"],
        &[],
    );
    assert!(
        remove_out.status.success(),
        "tunr plugin remove failed: {}",
        String::from_utf8_lossy(&remove_out.stderr)
    );
    let after_remove = run_tunr(&xdg_config, &xdg_runtime, &["hello"], &[]);
    assert!(!after_remove.status.success());

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn end_to_end_c11_plugin_compiles_and_executes() {
    // Skip gracefully if no C compiler is installed on the test machine.
    let cc_ok = Command::new("cc")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !cc_ok {
        return;
    }

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = temp_dir("c11-plugin");
    let xdg_config = root.join("xdg_config");
    let xdg_runtime = root.join("xdg_runtime");
    fs::create_dir_all(&xdg_config).unwrap();
    fs::create_dir_all(&xdg_runtime).unwrap();

    let out_lib = root.join(format!("libhello_c.{}", std::env::consts::DLL_EXTENSION));
    let mut cc = Command::new("cc");
    cc.args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-fPIC"]);
    if cfg!(target_os = "macos") {
        cc.arg("-dynamiclib");
    } else {
        cc.arg("-shared");
    }
    let compile = cc
        .arg("-I")
        .arg(manifest_dir.join("crates/tunr-plugin-sdk/include"))
        .arg(manifest_dir.join("examples/c-plugin/hello_c.c"))
        .arg("-o")
        .arg(&out_lib)
        .output()
        .expect("failed to invoke cc");
    assert!(
        compile.status.success(),
        "C plugin compilation failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    // Load directly via TUNR_PLUGIN_PATH without even initializing a workspace.
    let out = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["c-hello", "--name", "Ada"],
        &[("TUNR_PLUGIN_PATH", root.to_str().unwrap())],
    );
    assert!(
        out.status.success(),
        "tunr c-hello failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Hello from C, Ada!"));
    assert!(stdout.contains("\"abi_version\":1"));

    let _ = fs::remove_dir_all(&root);
}

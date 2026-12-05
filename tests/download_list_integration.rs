use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tunr-dl-list-e2e-{label}-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_tunr(
    xdg_config: &Path,
    xdg_runtime: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tunr"));
    cmd.args(args)
        .env("XDG_CONFIG_HOME", xdg_config)
        .env("XDG_RUNTIME_DIR", xdg_runtime)
        .env("TUNR_NO_PLUGINS", "1");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to run tunr binary")
}

#[test]
fn zero_arg_download_fails_cleanly_when_download_list_is_empty() {
    let root = temp_dir("empty-list");
    let xdg_config = root.join("xdg_config");
    let xdg_runtime = root.join("xdg_runtime");
    let workspace = root.join("workspace");
    fs::create_dir_all(&xdg_config).unwrap();
    fs::create_dir_all(&xdg_runtime).unwrap();

    let init = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["init", workspace.to_str().unwrap()],
        &[],
    );
    assert!(init.status.success());

    let out = run_tunr(&xdg_config, &xdg_runtime, &["download", "--no-tui"], &[]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("download list is empty") && stderr.contains("tunr search -l"),
        "expected empty download list diagnostic, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn search_list_and_zero_arg_download_reconcile_partial_and_full_runs() {
    use std::os::unix::fs::PermissionsExt;

    let root = temp_dir("search-list-download");
    let xdg_config = root.join("xdg_config");
    let xdg_runtime = root.join("xdg_runtime");
    let workspace = root.join("workspace");
    let bin_dir = root.join("bin");
    fs::create_dir_all(&xdg_config).unwrap();
    fs::create_dir_all(&xdg_runtime).unwrap();
    fs::create_dir_all(&bin_dir).unwrap();

    // Minimal mock yt-dlp supporting both `--dump-single-json` (search) and audio download.
    let mock_ytdlp = bin_dir.join("yt-dlp");
    let script = r#"#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "--dump-single-json" ]; then
    printf '{"entries":[{"id":"abc123","title":"Midnight Synth","url":"https://example.com/ok-track","channel":"Neon FM","duration":120}]}\n'
    exit 0
  fi
done

OUT_DIR=""
LAST_ARG=""
while [ $# -gt 0 ]; do
  case "$1" in
    -P)
      OUT_DIR="$2"
      shift 2
      ;;
    *)
      LAST_ARG="$1"
      shift
      ;;
  esac
done

case "$LAST_ARG" in
  *fail-once*)
    if [ ! -f "$MOCK_RETRY_FLAG" ]; then
      touch "$MOCK_RETRY_FLAG"
      echo "ERROR: simulated transient network failure" >&2
      exit 1
    fi
    ;;
esac

mkdir -p "$OUT_DIR"
OUT_FILE="$OUT_DIR/track-$$.mp3"
printf 'fake-mp3-data' > "$OUT_FILE"
printf '%s\n' "$OUT_FILE"
exit 0
"#;
    fs::write(&mock_ytdlp, script).unwrap();
    fs::set_permissions(&mock_ytdlp, fs::Permissions::from_mode(0o755)).unwrap();

    // Mock ffmpeg/ffprobe so download validation succeeds without host ffmpeg requirement.
    for tool in ["ffmpeg", "ffprobe"] {
        let p = bin_dir.join(tool);
        fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let retry_flag = root.join("retry.flag");
    let dl_dest = root.join("downloads");
    fs::create_dir_all(&dl_dest).unwrap();
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env_vars = [
        ("PATH", path_env.as_str()),
        ("HOME", root.to_str().unwrap()),
        ("TUNR_DEST", dl_dest.to_str().unwrap()),
        ("MOCK_RETRY_FLAG", retry_flag.to_str().unwrap()),
    ];

    // 1. Initialize workspace.
    let init = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["init", workspace.to_str().unwrap()],
        &env_vars,
    );
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    // 2. Run `tunr search --no-tui -l "synth"` to queue result #1 into config/download-list.link.
    let search1 = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["search", "--no-tui", "-l", "synth"],
        &env_vars,
    );
    assert!(
        search1.status.success(),
        "search -l failed: {}",
        String::from_utf8_lossy(&search1.stderr)
    );
    let s1_stdout = String::from_utf8_lossy(&search1.stdout);
    assert!(s1_stdout.contains("Added #1 to download list"));
    assert!(s1_stdout.contains("1 queued"));

    // Repeating search -l deduplicates the same URL cleanly.
    let search2 = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["search", "--no-tui", "-l", "synth"],
        &env_vars,
    );
    assert!(search2.status.success());
    assert!(String::from_utf8_lossy(&search2.stdout).contains("Already in download list"));

    // Append a second URL that will fail on the first download attempt.
    let list_path = workspace.join("config").join("download-list.link");
    let mut existing = fs::read_to_string(&list_path).unwrap();
    assert!(existing.contains("https://example.com/ok-track # Midnight Synth - Neon FM"));
    existing.push_str("https://example.com/fail-once # Flaky Track\n");
    fs::write(&list_path, existing).unwrap();

    // 3. First `tunr download --no-tui --no-add` (zero links): ok-track succeeds, fail-once fails ->
    //    ok-track is removed from download-list.link while fail-once is kept for retry!
    let dl1 = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["download", "--no-tui", "--no-add", "-j", "1"],
        &env_vars,
    );
    assert!(!dl1.status.success(), "expected non-zero exit on partial failure");
    let dl1_stdout = String::from_utf8_lossy(&dl1.stdout);
    let dl1_stderr = String::from_utf8_lossy(&dl1.stderr);
    assert!(
        dl1_stdout.contains("Cleared 1 succeeded item(s) from download list; 1 failed item(s) kept for retry"),
        "unexpected partial-clear stdout: {dl1_stdout}\nstderr: {dl1_stderr}"
    );
    let remaining = fs::read_to_string(&list_path).unwrap();
    assert!(!remaining.contains("ok-track"));
    assert!(remaining.contains("https://example.com/fail-once # Flaky Track"));

    // 4. Retry `tunr download --no-tui --no-add`: fail-once now succeeds and download-list.link is cleared!
    let dl2 = run_tunr(
        &xdg_config,
        &xdg_runtime,
        &["download", "--no-tui", "--no-add", "-j", "1"],
        &env_vars,
    );
    assert!(
        dl2.status.success(),
        "retry download failed: {}",
        String::from_utf8_lossy(&dl2.stderr)
    );
    let dl2_stdout = String::from_utf8_lossy(&dl2.stdout);
    assert!(
        dl2_stdout.contains("Cleared download list (1 item(s) downloaded)."),
        "unexpected full-clear stdout: {dl2_stdout}"
    );
    assert_eq!(fs::read_to_string(&list_path).unwrap(), "");

    let _ = fs::remove_dir_all(&root);
}

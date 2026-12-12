//! Exercise the installed command's actual output, never the user's home tree.
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

fn cli(home: &Path, root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_disk-cleaner"));
    cmd.env("HOME", home)
        .env("XDG_DATA_HOME", home)
        .env("LOCALAPPDATA", home)
        .env("DISK_CLEANER_LOG_WINDOWS_FALLBACKS", "1")
        .arg("scan")
        .arg(root);
    cmd
}

fn command(home: &Path, root: &Path, args: &[&str]) -> Output {
    cli(home, root).args(args).output().unwrap()
}

fn scan(home: &Path, root: &Path, args: &[&str]) -> Value {
    let out = command(home, root, &[&["--json"][..], args].concat());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    serde_json::from_slice(&out.stdout).unwrap()
}

fn fixture() -> (TempDir, TempDir) {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::Builder::new()
        .prefix("private-root")
        .tempdir()
        .unwrap();
    fs::create_dir_all(root.path().join("client-a/node_modules/inside/dist")).unwrap();
    fs::write(root.path().join("client-a/package.json"), "{}").unwrap();
    fs::write(
        root.path().join("client-a/node_modules/secret.png"),
        vec![1u8; 32768],
    )
    .unwrap();
    fs::create_dir_all(root.path().join("client-b/.git/target")).unwrap();
    fs::write(
        root.path().join("client-b/medical.pdf"),
        b"private document",
    )
    .unwrap();
    (home, root)
}

#[test]
fn names_stay_out_of_default_json_and_terminal_output() {
    let (home, root) = fixture();
    for flags in [&[][..], &["--files"], &["--candidates"]] {
        for json in [false, true] {
            let mut args = flags.to_vec();
            if json {
                args.push("--json");
            }
            let out = command(home.path(), root.path(), &args);
            assert!(out.status.success());
            assert!(out.stderr.is_empty());
            let report = String::from_utf8(out.stdout).unwrap();
            for secret in [
                "private-root",
                "client-",
                "secret.png",
                "medical",
                "private document",
                "node_modules",
            ] {
                assert!(!report.contains(secret));
            }
            if json {
                let report: Value = serde_json::from_str(&report).unwrap();
                assert_eq!(report["version"], 1);
                assert!(report["total_bytes"].is_u64());
                for item in report["items"].as_array().unwrap() {
                    assert_eq!(item["id"].as_str().unwrap().len(), 16);
                    assert!(item.get("name").is_none() && item.get("parent").is_none());
                }
            }
        }
    }
}

#[test]
fn drill_down_by_id_and_reveal_each_field_independently() {
    let (home, root) = fixture();
    let scan = |args: &[&str]| scan(home.path(), root.path(), args);
    let review = scan(&["--candidates"]);
    let items = review["items"].as_array().unwrap();
    assert_eq!(items.len(), 1); // no nested dist or Git internals
    assert_eq!(items[0]["category"], "Node.js dependencies");
    let dir = items[0]["id"].as_str().unwrap();
    let contents = scan(&["--inside", dir]);
    assert_eq!(contents["total_bytes"], items[0]["bytes"]);
    let photo = contents["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["category"] == "Images")
        .unwrap();
    assert_eq!(photo["parent_id"], dir);
    let id = photo["id"].as_str().unwrap();
    let named = scan(&["--inside", dir, "--reveal", id]);
    assert!(named.to_string().contains("secret.png"));
    assert!(!named.to_string().contains("client-a"));
    assert!(!named.to_string().contains("node_modules"));
    let parent = scan(&["--candidates", "--reveal-parent", dir]);
    assert_eq!(parent["items"][0]["parent"], "client-a");
    assert!(parent["items"][0].get("name").is_none());
    assert_eq!(review, scan(&["--candidates"]));
}

#[test]
fn session_uses_one_snapshot_and_keeps_each_reveal_local_to_its_query() {
    let (home, root) = fixture();
    let mut child = cli(home.path(), root.path())
        .arg("--session")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut next = || serde_json::from_str::<Value>(&lines.next().unwrap().unwrap()).unwrap();
    let first = next();
    assert_eq!(first["read_errors"], 0);
    // A new scan here would see neither the old ID nor the original file.
    fs::rename(root.path().join("client-a"), root.path().join("renamed")).unwrap();
    writeln!(input, "--candidates").unwrap();
    let candidates = next();
    let id = candidates["items"][0]["id"].as_str().unwrap();
    writeln!(input, "--candidates --reveal-parent {id}").unwrap();
    assert_eq!(next()["items"][0]["parent"], "client-a");
    writeln!(input, "--inside {id}").unwrap();
    assert_eq!(next()["items"][0]["parent_id"], id);
    writeln!(input, "--candidates").unwrap();
    assert_eq!(next(), candidates);
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn private_session_rejects_disclosure_and_changing_the_root() {
    let (home, root) = fixture();
    let initial = scan(home.path(), root.path(), &["--private"]);
    let id = initial["items"][0]["id"].as_str().unwrap();
    let mut child = cli(home.path(), root.path())
        .args(["--session", "--private"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let queries =
        format!("--rust-names\n--reveal {id}\nprivate-path\n--inside invalid\n\n--json\n");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(queries.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty());
    let replies: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 6);
    assert_eq!(replies[0], initial);
    for error in &replies[1..5] {
        assert!(error["error"].is_string());
        assert!(!error.to_string().contains("private-path"));
        assert!(error.get("items").is_none());
    }
    assert_eq!(replies[5], initial);
}

#[test]
fn candidates_skip_installed_software_and_ambiguous_folders() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    for prefix in [
        "X.app/Contents/Resources/app",
        "Program Files/App",
        "tools/lib",
        "AppData/Local/Programs/App",
    ] {
        let project = root.path().join(prefix);
        fs::create_dir_all(project.join("node_modules")).unwrap();
        fs::write(project.join("package.json"), "{}").unwrap();
    }
    for dir in [
        "Documents/build",
        "tool/dist",
        "unknown/target",
        ".gradle/init.d",
        "user/node_modules",
    ] {
        fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    fs::write(root.path().join(".gradle/gradle.properties"), "private").unwrap();
    let candidates = |dir: &Path| scan(home.path(), dir, &["--candidates"]);
    assert_eq!(candidates(root.path())["matched"], 0);
    assert_eq!(
        candidates(&root.path().join("X.app/Contents/Resources/app"))["matched"],
        0
    );
    fs::create_dir_all(root.path().join(".gradle/caches")).unwrap();
    fs::create_dir_all(root.path().join(".gradle/wrapper/dists")).unwrap();
    fs::write(root.path().join("tool/package.json"), "{}").unwrap();
    let data = candidates(root.path());
    assert_eq!(data["matched"], 3);
    for expected in [
        "Gradle caches",
        "Gradle distributions",
        "Possible build output",
    ] {
        assert!(
            data["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["category"] == expected)
        );
    }
}

#[cfg(windows)]
#[test]
fn key_uses_the_selected_windows_profile() {
    let (home, root) = fixture();
    scan(home.path(), root.path(), &[]);
    assert!(home.path().join("disk-cleaner/scan-id.key").is_file());
}

#[test]
fn a_project_named_build_is_never_counted_as_its_own_output() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("build");
    fs::create_dir_all(project.join("target")).unwrap();
    fs::write(project.join("Cargo.toml"), "[workspace]").unwrap();
    fs::write(project.join("source.rs"), vec![1; 131072]).unwrap();
    fs::write(project.join("target/output"), vec![2; 16384]).unwrap();
    fs::create_dir_all(root.path().join("dist/.git")).unwrap();
    let scan = |flags: &[&str]| scan(home.path(), root.path(), flags);
    let review = scan(&["--candidates", "--rust-names"]);
    assert_eq!(review["matched"], 1);
    let candidate = &review["items"][0];
    assert_eq!(candidate["category"], "Rust build output");
    assert_eq!(candidate["rust_project"], "build");
    let inside = scan(&["--inside", candidate["id"].as_str().unwrap()]);
    assert_eq!(inside["matched"], 1);
    assert_eq!(candidate["bytes"], inside["items"][0]["bytes"]);
}

#[cfg(unix)]
#[test]
fn unreadable_directories_warn_without_disclosing_names() {
    use std::os::unix::fs::PermissionsExt;
    let (home, root) = fixture();
    let dir = root.path().join("client-a");
    let original = fs::metadata(&dir).unwrap().permissions();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    let denied = fs::read_dir(&dir).is_err();
    let json = command(home.path(), root.path(), &["--json"]);
    let text = command(home.path(), root.path(), &[]);
    fs::set_permissions(&dir, original).unwrap();
    assert!(json.status.success() && text.status.success());
    assert!(json.stderr.is_empty() && text.stderr.is_empty());
    let report: Value = serde_json::from_slice(&json.stdout).unwrap();
    let message = String::from_utf8(text.stdout).unwrap();
    // Privileged test runners can still read the directory.
    assert_eq!(report["read_errors"], u64::from(denied));
    assert_eq!(message.contains("Incomplete scan"), denied);
    assert!(!message.contains("client-a") && !report.to_string().contains("client-a"));
}

#[test]
fn reordering_never_discloses_a_different_file_and_stale_requests_fail_closed() {
    let (home, root) = fixture();
    let scan = |args: &[&str]| scan(home.path(), root.path(), args);
    let before = scan(&["--files"]);
    let id = before["items"][0]["id"].as_str().unwrap();
    fs::write(root.path().join("client-b/medical.pdf"), vec![2u8; 262144]).unwrap();
    let after = scan(&["--files", "--reveal", id]);
    let named = after["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v.get("name").is_some())
        .unwrap();
    assert_eq!(named["id"], id);
    assert_eq!(named["name"], "secret.png");
    assert!(!after.to_string().contains("medical"));
    fs::rename(
        root.path().join("client-a/node_modules/secret.png"),
        root.path().join("renamed.png"),
    )
    .unwrap();
    let other = after["items"][0]["id"].as_str().unwrap();
    let request = format!("{other},{id}");
    let failed = command(
        home.path(),
        root.path(),
        &["--files", "--json", "--reveal", &request],
    );
    assert!(!failed.status.success());
    assert!(failed.stdout.is_empty());
    let err: Value = serde_json::from_slice(&failed.stderr).unwrap();
    assert!(err["error"].is_string());
    assert!(!err.to_string().contains("medical"));
}

#[test]
fn limit_and_errors_never_echo_input_or_share_a_partial_report() {
    let (home, root) = fixture();
    let data = scan(home.path(), root.path(), &["--limit", "1"]);
    assert_eq!(data["items"].as_array().unwrap().len(), 1);
    assert_eq!(data["matched"], 2);
    assert_eq!(data["truncated"], true);
    for flags in [
        &["--limit", "0"][..],
        &["--reveal", "private-input"],
        &["--private-input"],
        &["--files", "--candidates"],
        &["--inside", "0000000000000000"],
    ] {
        let out = command(home.path(), root.path(), flags);
        assert!(!out.status.success() && out.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("private-input"));
    }
    let failed = command(
        home.path(),
        &root.path().join("nonexistent-private"),
        &["--json"],
    );
    assert!(!failed.status.success() && failed.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&failed.stderr).contains("nonexistent-private"));
}

#[cfg(unix)]
#[test]
fn local_id_key_is_private_and_control_characters_do_not_inject_terminal_lines() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("notes\n\u{1b}[31m.pdf"), "sensitive").unwrap();
    let first = scan(home.path(), root.path(), &[]);
    let id = first["items"][0]["id"].as_str().unwrap();
    let text = command(home.path(), root.path(), &["--reveal", id]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert_eq!(text.lines().count(), 2);
    assert!(!text.contains('\u{1b}'));
    let mut data = home.path().to_path_buf();
    if cfg!(target_os = "macos") {
        data.push("Library/Application Support");
    }
    let key = data.join("disk-cleaner/scan-id.key");
    assert_eq!(fs::metadata(&key).unwrap().permissions().mode() & 0o077, 0);
    let another = tempfile::tempdir().unwrap();
    assert_ne!(scan(another.path(), root.path(), &[])["items"][0]["id"], id);
    fs::write(key, "invalid").unwrap();
    let failed = command(home.path(), root.path(), &["--reveal", id]);
    assert!(!failed.status.success() && failed.stdout.is_empty());
}

#[test]
fn rust_disclosure_is_limited_to_project_directories_and_direct_targets() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("rust-sample");
    for name in ["target", "target-private", "client/target", "build"] {
        fs::create_dir_all(project.join(name)).unwrap();
    }
    fs::write(
        project.join("Cargo.toml"),
        "[workspace]\n# private contents",
    )
    .unwrap();
    fs::write(project.join("target/confidential.txt"), "personal").unwrap();
    fs::create_dir_all(root.path().join("other/target")).unwrap();
    fs::create_dir_all(root.path().join("other/Cargo.toml")).unwrap();

    let scan = |args: &[&str]| scan(home.path(), root.path(), args);
    let normal = scan(&["--private", "--candidates"]);
    let report = scan(&["--candidates", "--rust-names"]);
    assert_eq!(report["matched"], normal["matched"]);
    assert!(!normal.to_string().contains("rust-sample"));
    let mut named = 0;
    for item in report["items"].as_array().unwrap() {
        if item["category"] == "Rust build output" {
            assert_eq!(item["rust_project"], "rust-sample");
            named += 1;
        } else {
            assert!(item.get("rust_project").is_none());
        }
        assert!(item.get("name").is_none() && item.get("parent").is_none());
    }
    assert_eq!(named, 2);
    let top = scan(&["--rust-names"]);
    let rust = top["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["category"] == "Rust project")
        .unwrap();
    assert_eq!(rust["rust_project"], "rust-sample");
    let inside = scan(&["--rust-names", "--inside", rust["id"].as_str().unwrap()]);
    assert!(inside.to_string().contains("rust-sample"));
    let files = scan(&["--rust-names", "--files"]);
    assert!(!files.to_string().contains("rust-sample"));
    let text = command(home.path(), root.path(), &["--rust-names", "--candidates"]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains(r#"rust_project="rust-sample""#));
    for raw in [
        "confidential",
        "client",
        "other",
        "target-private",
        "private contents",
        "Cargo.toml",
    ] {
        assert!(!text.contains(raw));
        for result in [&report, &top, &inside, &files] {
            assert!(!result.to_string().contains(raw));
        }
    }
}

#[cfg(unix)]
#[test]
fn private_overrides_rust_preference_and_manifest_symlinks_never_qualify() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("safe-sample");
    fs::create_dir_all(project.join("target")).unwrap();
    fs::write(project.join("Cargo.toml"), "[package]").unwrap();
    let unrelated = root.path().join("hidden-sample");
    fs::create_dir_all(unrelated.join("target")).unwrap();
    std::os::unix::fs::symlink(project.join("Cargo.toml"), unrelated.join("Cargo.toml")).unwrap();
    let scan = |args: &[&str]| scan(home.path(), root.path(), args);
    let baseline = scan(&["--candidates"]);
    assert!(!baseline.to_string().contains("safe-sample"));
    let mut dir = home.path().to_owned();
    if cfg!(target_os = "macos") {
        dir.push("Library/Application Support");
    }
    let config = dir.join("disk-cleaner/scan.json");
    fs::write(&config, r#"{"rust_names":true}"#).unwrap();
    let revealed = scan(&["--candidates"]);
    assert!(revealed.to_string().contains("safe-sample"));
    assert!(!revealed.to_string().contains("hidden-sample"));
    assert_eq!(baseline, scan(&["--private", "--candidates"]));
    fs::write(config, r#"{"rust_names":"true"}"#).unwrap();
    assert_eq!(baseline, scan(&["--candidates"]));
    for flag in ["--rust-names", "--reveal", "--reveal-parent"] {
        let mut args = vec!["--private", flag];
        if flag != "--rust-names" {
            args.push("0123456789abcdef");
        }
        let err = command(home.path(), root.path(), &args);
        assert!(!err.status.success() && err.stdout.is_empty());
    }
}

//! A launch that owner setup refuses: how the binary reports it and what it starts first.
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn private(path: &std::path::Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// Runs `mimik --loopback <args>` in a fresh folder with no database and returns the output
/// and the folder.
fn refused_launch(args: &[&str]) -> (std::process::Output, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    private(dir.path());
    let output = Command::new(env!("CARGO_BIN_EXE_mimik"))
        .current_dir(dir.path())
        .env_remove("MIMIK_DATABASE")
        .env_remove("MIMIK_EXTERNAL_URL")
        .arg("--loopback")
        .args(args)
        .output()
        .unwrap();
    (output, dir)
}

#[test]
fn the_refusal_prints_with_real_line_breaks_and_exits_with_status_1() {
    let (output, dir) = refused_launch(&[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("Error: Owner setup is required"),
        "{stderr}"
    );
    assert!(stderr.lines().count() >= 3, "{stderr}");
    assert!(!stderr.contains("\\n"), "{stderr}");
    assert!(!stderr.contains('"'), "{stderr}");
    let database = std::path::absolute(dir.path().join("data/mimik.sqlite3")).unwrap();
    assert!(
        stderr.contains(&format!("for database {}.", database.display())),
        "{stderr}"
    );
}

#[test]
fn a_refused_launch_leaves_no_database_or_data_folder_behind() {
    let (output, dir) = refused_launch(&[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("Owner setup is required"), "{stderr}");
    assert!(!dir.path().join("data").exists(), "{stderr}");
}

#[test]
fn a_refused_launch_with_an_existing_data_folder_creates_no_database() {
    let dir = tempfile::tempdir().unwrap();
    private(dir.path());
    private(&dir.path().join("data"));
    let output = Command::new(env!("CARGO_BIN_EXE_mimik"))
        .current_dir(dir.path())
        .env_remove("MIMIK_DATABASE")
        .env_remove("MIMIK_EXTERNAL_URL")
        .arg("--loopback")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("Owner setup is required"), "{stderr}");
    let mut left = std::fs::read_dir(dir.path().join("data")).unwrap();
    assert!(left.next().is_none(), "{stderr}");
}

#[test]
fn an_existing_database_without_an_owner_is_refused_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    private(dir.path());
    // An empty file is an empty SQLite database: the launch opens it, then refuses.
    let database = dir.path().join("existing.sqlite3");
    std::fs::write(&database, b"").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_mimik"))
        .current_dir(dir.path())
        .env_remove("MIMIK_DATABASE")
        .env_remove("MIMIK_EXTERNAL_URL")
        .arg("--loopback")
        .arg("--database")
        .arg(&database)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with(&format!(
            "Error: Owner setup is required for database {}.",
            database.display()
        )),
        "{stderr}"
    );
    assert!(database.exists(), "{stderr}");
}

#[test]
fn a_refused_launch_never_starts_the_assistant() {
    let dir = tempfile::tempdir().unwrap();
    private(dir.path());
    let runtime = dir.path().join("runtime");
    let models = dir.path().join("models");
    private(&runtime);
    private(&models);
    // An existing database without an Owner: the store opens, then the launch is refused
    // before the assistant would start (a missing database is refused earlier still).
    let database = dir.path().join("existing.sqlite3");
    std::fs::write(&database, b"").unwrap();
    let (output, _launch) = refused_launch(&[
        "--database",
        database.to_str().unwrap(),
        "--assistant",
        "--assistant-runtime",
        runtime.to_str().unwrap(),
        "--models-dir",
        models.to_str().unwrap(),
    ]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("Owner setup is required"), "{stderr}");
    assert!(!stdout.contains("Assistant on"), "{stdout}");
    assert!(!stderr.contains("assistant:"), "{stderr}");
    assert!(
        stderr.starts_with(&format!(
            "Error: Owner setup is required for database {}.",
            database.display()
        )),
        "{stderr}"
    );
}

/// A failing search-index check ends the launch before the assistant starts (forced through the
/// development-only flag: after a successful open only a transient storage error fails it).
#[cfg(feature = "dev-endpoint")]
#[test]
fn a_failed_search_index_check_never_starts_the_assistant() {
    let dir = tempfile::tempdir().unwrap();
    private(dir.path());
    let runtime = dir.path().join("runtime");
    let models = dir.path().join("models");
    private(&runtime);
    private(&models);
    let database = dir.path().join("db.sqlite3");
    let password = dir.path().join("password");
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&password)
            .unwrap()
            .write_all(b"synthetic password 123")
            .unwrap();
    }
    let owner = Command::new(env!("CARGO_BIN_EXE_mimik"))
        .env_remove("MIMIK_DATABASE")
        .args(["--database", database.to_str().unwrap(), "bootstrap-owner"])
        .args([
            "--login",
            "owner",
            "--display-name",
            "Owner",
            "--password-file",
        ])
        .arg(&password)
        .output()
        .unwrap();
    assert!(
        owner.status.success(),
        "{}",
        String::from_utf8_lossy(&owner.stderr)
    );
    let (output, _launch) = refused_launch(&[
        "--dev-fail-search-check",
        "--database",
        database.to_str().unwrap(),
        "--assistant",
        "--assistant-runtime",
        runtime.to_str().unwrap(),
        "--models-dir",
        models.to_str().unwrap(),
    ]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("Error: the search index check failed"),
        "{stderr}"
    );
    assert!(!stdout.contains("Assistant on"), "{stdout}");
    assert!(!stderr.contains("assistant:"), "{stderr}");
}

#[test]
fn an_unreadable_source_file_names_the_operating_system_reason() {
    let dir = tempfile::tempdir().unwrap();
    private(dir.path());
    let output = Command::new(env!("CARGO_BIN_EXE_mimik"))
        .env_remove("MIMIK_DATABASE")
        .arg("--database")
        .arg(dir.path().join("cli.sqlite3"))
        .args([
            "import-definition-draft",
            "--expected-revision",
            "0",
            "--file",
        ])
        .arg(dir.path().join("missing.json"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("No such file or directory (os error 2)"),
        "{stderr}"
    );
    assert!(!stderr.contains("missing.json"), "{stderr}");
}

#[test]
fn a_subcommand_failure_prints_the_plain_message_not_the_debug_form() {
    let dir = tempfile::tempdir().unwrap();
    private(dir.path());
    let password = dir.path().join("short");
    std::fs::write(&password, "short").unwrap();
    std::fs::set_permissions(&password, std::fs::Permissions::from_mode(0o600)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_mimik"))
        .env_remove("MIMIK_DATABASE")
        .arg("--database")
        .arg(dir.path().join("cli.sqlite3"))
        .args(["verify-account-password", "--id", "1", "--password-file"])
        .arg(&password)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("Error: Player password must contain 12"),
        "{stderr}"
    );
    assert!(!stderr.contains("Invalid("), "{stderr}");
    assert!(!stderr.contains('"'), "{stderr}");
}

/// clap itself refuses `--database ""`; an empty `MIMIK_DATABASE` reaches Mimik.
#[test]
fn an_empty_database_variable_is_refused_with_or_without_authentication() {
    for flags in [["--loopback"], ["--no-auth"]] {
        let dir = tempfile::tempdir().unwrap();
        private(dir.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_mimik"));
        command
            .current_dir(dir.path())
            .env("MIMIK_DATABASE", "")
            .env_remove("MIMIK_EXTERNAL_URL")
            .args(flags)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        // Before the fix `--no-auth` served from a temporary database: fail, not hang.
        let mut child = command.spawn().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("{flags:?}: still running with an empty database path");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let mut stderr = String::new();
        std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
        assert_eq!(status.code(), Some(1), "{flags:?} {stderr}");
        assert!(
            stderr.starts_with("Error: The database path is empty."),
            "{flags:?} {stderr}"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "{stderr}"
        );
    }
}

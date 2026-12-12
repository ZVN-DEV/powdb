//! End-to-end proof that the CLI user-admin surface and `--user` authenticated
//! remote connect work together against a real `powdb-server`.

use std::process::Command;
use std::time::Duration;

mod common;

fn tmp(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "powdb_userauth_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&p);
    p
}

fn cli(args: &[&str]) -> std::process::Output {
    Command::new(common::CLI_BIN)
        .args(args)
        .output()
        .expect("failed to run powdb-cli")
}

#[test]
fn cli_offline_user_admin_lifecycle() {
    let data = tmp("offline");
    let data_s = data.to_str().unwrap().to_string();
    std::fs::create_dir_all(&data).unwrap();

    // useradd with default role (readwrite) via POWDB_NEW_PASSWORD env.
    let out = Command::new(common::CLI_BIN)
        .args(["--data-dir", &data_s, "useradd", "bob"])
        .env("POWDB_NEW_PASSWORD", "s3cret")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "useradd via env failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("readwrite"));

    // Missing password (no flag, no env) is an error.
    let out = Command::new(common::CLI_BIN)
        .args(["--data-dir", &data_s, "useradd", "carol"])
        .env_remove("POWDB_NEW_PASSWORD")
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "useradd without password should fail"
    );

    // Unknown role rejected.
    let out = cli(&[
        "--data-dir",
        &data_s,
        "useradd",
        "dave",
        "--role",
        "wizard",
        "--password",
        "x",
    ]);
    assert!(!out.status.success(), "unknown role should be rejected");

    // passwd changes the credential.
    let out = cli(&["--data-dir", &data_s, "passwd", "bob", "--password", "new"]);
    assert!(
        out.status.success(),
        "passwd failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // users lists bob + role, never a hash.
    let out = cli(&["--data-dir", &data_s, "users"]);
    assert!(out.status.success());
    let listing = String::from_utf8_lossy(&out.stdout);
    assert!(listing.contains("bob"));
    assert!(!listing.contains("$argon2"), "must not leak password hash");

    // userdel removes bob.
    let out = cli(&["--data-dir", &data_s, "userdel", "bob"]);
    assert!(
        out.status.success(),
        "userdel failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = cli(&["--data-dir", &data_s, "users"]);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("bob"));
}

/// `useradd` must work against a data directory that does not exist yet.
///
/// This is the first security step a careful operator takes, and the docs bless
/// exactly this ordering (the user-admin subcommands work before the first
/// server start). Every other CLI path creates its data dir on the way in;
/// `useradd` used to be the lone exception and died with "failed to save user
/// store: No such file or directory" on a fresh install.
#[test]
fn useradd_creates_a_missing_data_dir_with_owner_only_permissions() {
    // Nested and entirely absent: no component of this path exists yet.
    let data = tmp("freshdir").join("nested").join("powdb_data");
    let data_s = data.to_str().unwrap().to_string();
    assert!(!data.exists(), "precondition: data dir must not exist yet");

    let out = cli(&[
        "--data-dir",
        &data_s,
        "useradd",
        "alice",
        "--role",
        "admin",
        "--password",
        "s3cret",
    ]);
    assert!(
        out.status.success(),
        "useradd into a fresh data dir failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let auth = data.join("auth.json");
    assert!(auth.exists(), "auth.json was not written to {data_s}");

    // The store holds argon2 password hashes. The directory must be created
    // with the same owner-only mode the engine uses (0700), and the file the
    // user store writes itself (0600) — a fresh install must not be looser
    // than one where the engine created the directory first.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(&data).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "data dir mode was {dir_mode:o}, want 700");
        let file_mode = std::fs::metadata(&auth).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            file_mode, 0o600,
            "auth.json mode was {file_mode:o}, want 600"
        );
    }

    // And the user is really in the store.
    let listing = cli(&["--data-dir", &data_s, "users"]);
    assert!(listing.status.success());
    let listing = String::from_utf8_lossy(&listing.stdout);
    assert!(listing.contains("alice"), "users output: {listing:?}");
    assert!(listing.contains("admin"), "users output: {listing:?}");
}

#[test]
fn cli_useradd_then_authenticated_connect() {
    let data = tmp("data");
    let data_s = data.to_str().unwrap().to_string();
    std::fs::create_dir_all(&data).unwrap();

    // 1. Create a user offline (no server running).
    let out = cli(&[
        "--data-dir",
        &data_s,
        "useradd",
        "alice",
        "--role",
        "readwrite",
        "--password",
        "pw",
    ]);
    assert!(
        out.status.success(),
        "useradd failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. `users` lists alice with her role (never a hash).
    let out = cli(&["--data-dir", &data_s, "users"]);
    assert!(out.status.success());
    let listing = String::from_utf8_lossy(&out.stdout);
    assert!(listing.contains("alice"), "users output: {listing:?}");
    assert!(listing.contains("readwrite"), "users output: {listing:?}");

    // 3. Start the server against that data dir (no POWDB_PASSWORD — users gate it).
    let mut cmd = common::server_command(&data);
    cmd.env_remove("POWDB_PASSWORD")
        .env_remove("POWDB_ADMIN_USER")
        .env_remove("POWDB_ADMIN_PASSWORD");
    let (_server, port) = common::spawn_server(cmd, Duration::from_secs(30));

    let addr = format!("localhost:{port}");

    // 4. Authenticated connect as alice with the right password succeeds.
    let ok = cli(&[
        "--remote",
        &addr,
        "--user",
        "alice",
        "--password",
        "pw",
        "-c",
        "type T { required id: int }",
    ]);
    assert!(
        ok.status.success(),
        "alice connect failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // 5. Wrong password is rejected.
    let bad = cli(&[
        "--remote",
        &addr,
        "--user",
        "alice",
        "--password",
        "WRONG",
        "-c",
        "count(T)",
    ]);
    assert!(
        !bad.status.success(),
        "wrong-password connect should fail; stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&bad.stdout),
        String::from_utf8_lossy(&bad.stderr)
    );

    // 6. Unknown user is rejected.
    let nobody = cli(&[
        "--remote",
        &addr,
        "--user",
        "nobody",
        "--password",
        "pw",
        "-c",
        "count(T)",
    ]);
    assert!(
        !nobody.status.success(),
        "unknown-user connect should fail; stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&nobody.stdout),
        String::from_utf8_lossy(&nobody.stderr)
    );
}

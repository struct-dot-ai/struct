//! The built binary: what it prints and how it exits, for its command line and its settings. Each
//! run gets an empty environment and the variables the test names, nothing else.

use std::process::{Command, Output};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn server(arguments: &[&str], vars: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_struct-server"));
    command.args(arguments).env_clear();
    for (name, value) in vars {
        command.env(name, value);
    }
    command.output().expect("the binary runs")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("output is UTF-8")
}

/// A port nothing listens on.
fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn version_prints_only_the_version() {
    for flag in ["--version", "-V"] {
        let output = server(&[flag], &[("STRUCT_ROLE", "api")]);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(text(&output.stdout), format!("struct-server {VERSION}\n"));
    }
}

#[test]
fn help_names_the_roles_and_migrate() {
    let output = server(&["--help"], &[]);
    assert_eq!(output.status.code(), Some(0));
    let help = text(&output.stdout);
    assert!(help.starts_with("Usage: struct-server [ROLE]\n       struct-server migrate\n"));
    assert!(help.contains("all, ingest, api and evaluator"));
}

#[test]
fn an_unknown_role_fails_with_usage() {
    let output = server(&["web"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(text(&output.stdout), "");
    let stderr = text(&output.stderr);
    assert!(stderr.starts_with(
        "struct-server: unknown role `web`; the roles are all, ingest, api and evaluator\n"
    ));
    assert!(stderr.contains("Usage: struct-server [ROLE]"));

    let output = server(&[], &[("STRUCT_ROLE", "web")]);
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output.stderr).starts_with("struct-server: unknown role `web` in STRUCT_ROLE;"));
}

#[test]
fn settings_that_are_not_usable_stop_it_before_anything_runs() {
    let output = server(&[], &[]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = text(&output.stderr);
    assert!(
        stderr.starts_with(
            "struct-server: these settings are not usable, so nothing was started:\n  \
             STRUCT_POSTGRES_URL is not set"
        ),
        "{stderr}"
    );

    let output = server(
        &["migrate"],
        &[
            ("STRUCT_POSTGRES_URL", "mysql://struct:s3cret-pw@db/struct"),
            ("STRUCT_PORT", "http"),
            ("STRUCT_CLICKHOUSE_DATABASE", "my-db"),
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    let stderr = text(&output.stderr);
    let problems: Vec<&str> = stderr.lines().skip(1).collect();
    assert_eq!(problems.len(), 3, "{stderr}");
    assert!(problems[0].starts_with("  STRUCT_PORT "));
    assert!(problems[1].starts_with("  STRUCT_POSTGRES_URL "));
    assert!(problems[2].starts_with("  STRUCT_CLICKHOUSE_DATABASE "));
    assert!(!stderr.contains("s3cret-pw"), "{stderr}");
}

#[test]
fn an_evaluator_setting_it_cannot_use_stops_the_start_before_any_store() {
    let output = server(
        &["evaluator"],
        &[
            (
                "STRUCT_POSTGRES_URL",
                "postgresql://struct@127.0.0.1:1/struct",
            ),
            ("STRUCT_EVALUATOR_CHECKS", "many"),
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    let stdout = text(&output.stdout);
    assert!(stdout.contains("the evaluator's settings: "), "{stdout}");
    assert!(stdout.contains("STRUCT_EVALUATOR_CHECKS"), "{stdout}");
    assert!(!stdout.contains("connected to PostgreSQL"), "{stdout}");
}

#[test]
fn a_start_names_the_postgresql_it_could_not_reach_and_never_its_password() {
    let port = closed_port();
    let url = format!("postgresql://struct:s3cret-pw@127.0.0.1:{port}/struct");
    for arguments in [&["migrate"][..], &[][..]] {
        let output = server(
            arguments,
            &[
                ("STRUCT_POSTGRES_URL", &url),
                ("STRUCT_STORE_WAIT_SECONDS", "0"),
                ("STRUCT_DATA_DIR", "/nonexistent/struct-server-test"),
            ],
        );
        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        let stdout = text(&output.stdout);
        assert!(
            stdout.contains(&format!(
                "PostgreSQL did not answer: tried 127.0.0.1:{port}, database struct, user struct \
                 (STRUCT_POSTGRES_URL) 1 attempt over 0s"
            )),
            "{stdout}"
        );
        assert!(!stdout.contains("s3cret-pw"), "{stdout}");
        assert!(!text(&output.stderr).contains("s3cret-pw"));
    }
}

#[test]
fn sigterm_while_a_store_does_not_answer_ends_the_start_within_the_budget() {
    let port = closed_port();
    let child = Command::new(env!("CARGO_BIN_EXE_struct-server"))
        .env_clear()
        .env(
            "STRUCT_POSTGRES_URL",
            format!("postgresql://struct@127.0.0.1:{port}/struct"),
        )
        .env("STRUCT_STORE_WAIT_SECONDS", "60")
        .env("STRUCT_DATA_DIR", "/nonexistent/struct-server-test")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let asked = std::time::Instant::now();
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let output = child.wait_with_output().unwrap();
    let took = asked.elapsed();
    assert_eq!(output.status.code(), Some(0));
    assert!(took < std::time::Duration::from_secs(7), "{took:?}");
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("PostgreSQL does not answer yet"),
        "{stdout}"
    );
    assert!(
        stdout.contains("stopped before the start finished"),
        "{stdout}"
    );
    assert!(!stdout.contains("struct-server is serving"), "{stdout}");
}

#[test]
fn sigterm_while_migrate_waits_stops_it_holding_no_lock() {
    let port = closed_port();
    let child = Command::new(env!("CARGO_BIN_EXE_struct-server"))
        .arg("migrate")
        .env_clear()
        .env(
            "STRUCT_POSTGRES_URL",
            format!("postgresql://struct@127.0.0.1:{port}/struct"),
        )
        .env("STRUCT_STORE_WAIT_SECONDS", "60")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let asked = std::time::Instant::now();
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let output = child.wait_with_output().unwrap();
    let took = asked.elapsed();
    // Not at head, so not a success; but promptly, and saying the next run carries on.
    assert_eq!(output.status.code(), Some(1));
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("PostgreSQL does not answer yet"),
        "{stdout}"
    );
    assert!(
        stdout.contains("holds no migration lock, and the next run carries on"),
        "{stdout}"
    );
}

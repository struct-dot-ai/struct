//! Questions to ClickHouse over its HTTP interface. They are asked with curl, so an external
//! ClickHouse over TLS is checked against the system's certificate authorities, and those in
//! `STRUCT_CLICKHOUSE_CA_FILE` when it is set, as the collector checks it. The login reaches curl
//! on its standard input, never in its arguments, which other processes can read; nothing printed
//! carries it.

use std::process::Command;
use std::time::Duration;

use crate::config::Endpoint;
use crate::runtime::{Output, Runtime};

const CURL: &str = "/usr/bin/curl";
/// The system's certificate authorities, one file each under its hash: curl reads them here when a
/// file of other authorities takes the place of its own bundle.
const SYSTEM_AUTHORITIES: &str = "/etc/ssl/certs";

/// A ClickHouse address and the login used there.
pub struct Login<'a> {
    pub endpoint: &'a Endpoint,
    pub user: &'a str,
    pub password: &'a str,
    /// A PEM file of certificate authorities the certificate is also checked against.
    pub ca_file: Option<&'a str>,
}

pub enum Query<'a> {
    /// A read, in `database`.
    Read { database: &'a str, sql: &'a str },
}

/// What ClickHouse answered, or why it did not.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Ok(String),
    Refused { status: String, body: String },
    Silent { curl_exit: i32 },
}

/// Asks one question. `name` labels anything curl prints. An error means curl could not run.
pub fn ask(
    runtime: &mut Runtime,
    name: &'static str,
    login: &Login,
    query: Query,
    path: &str,
) -> Result<Answer, String> {
    let mut command = Command::new(CURL);
    command.env_clear().env("PATH", "/usr/bin:/bin").args([
        "-q",
        "--config",
        "-",
        "--silent",
        "--globoff",
        "--proto",
        "=http,https",
        "--connect-timeout",
        "10",
        "--max-time",
        "20",
        "--user-agent",
        "struct-supervisor",
        "--write-out",
        "\n%{http_code}",
    ]);
    command.args(trust(login.ca_file));
    match query {
        Query::Read { database, sql } => {
            command.args([
                "--get",
                "--data-urlencode",
                &format!("database={database}"),
                "--data-urlencode",
                &format!("query={sql}"),
            ]);
        }
    }
    command.arg(format!("{}{path}", login.endpoint.url()));
    let config = curl_login(login.user, login.password);
    let helper = runtime.run_helper(
        name,
        command,
        Some(config.as_bytes()),
        Output::Capture,
        Duration::from_secs(25),
    )?;
    let out = String::from_utf8_lossy(&helper.stdout).into_owned();
    match helper.exit.code() {
        Some(0) => {
            let (body, status) = out.rsplit_once('\n').unwrap_or(("", out.as_str()));
            if status == "200" {
                Ok(Answer::Ok(body.to_owned()))
            } else {
                Ok(Answer::Refused {
                    status: status.to_owned(),
                    body: body.to_owned(),
                })
            }
        }
        Some(code) => Ok(Answer::Silent { curl_exit: code }),
        None => Err(format!("curl {}", helper.exit)),
    }
}

/// curl's arguments for the certificate authorities: none, the system's, or the file's as well as
/// the system's (`--cacert` takes the place of curl's own bundle, so the system's are named again).
fn trust(ca_file: Option<&str>) -> Vec<&str> {
    match ca_file {
        None => Vec::new(),
        Some(file) => vec!["--cacert", file, "--capath", SYSTEM_AUTHORITIES],
    }
}

/// curl's `user = "name:password"` line. Inside double quotes a backslash, a double quote and
/// the control characters curl knows need a backslash.
fn curl_login(user: &str, password: &str) -> String {
    let escape = |text: &str| {
        let mut escaped = String::with_capacity(text.len());
        for c in text.chars() {
            match c {
                '\\' => escaped.push_str("\\\\"),
                '"' => escaped.push_str("\\\""),
                '\n' => escaped.push_str("\\n"),
                '\r' => escaped.push_str("\\r"),
                '\t' => escaped.push_str("\\t"),
                c => escaped.push(c),
            }
        }
        escaped
    };
    format!("user = \"{}:{}\"\n", escape(user), escape(password))
}

/// Why an answer is not the one wanted, in a few words: the error's number and name, never its
/// message, which can name the login.
pub fn describe(answer: &Answer, host: &str) -> String {
    match answer {
        Answer::Ok(_) => format!("ClickHouse at {host} answered"),
        Answer::Refused { status, body } => {
            format!(
                "ClickHouse at {host} answered HTTP {status}{}",
                error_name(body)
            )
        }
        Answer::Silent { curl_exit } => {
            format!(
                "no answer from ClickHouse at {host} ({})",
                curl_error(*curl_exit)
            )
        }
    }
}

/// ", Code 60 (UNKNOWN_TABLE)" from a ClickHouse error body, or nothing. Bodies start
/// "Code: 60. DB::Exception: ..." and name the error last, in capitals: "(UNKNOWN_TABLE)".
fn error_name(body: &str) -> String {
    let Some(rest) = body.strip_prefix("Code: ") else {
        return String::new();
    };
    let number: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if number.is_empty() {
        return String::new();
    }
    let name = body
        .match_indices('(')
        .filter_map(|(at, _)| {
            let inner = &body[at + 1..];
            let end = inner.find(')')?;
            let candidate = &inner[..end];
            (candidate.len() > 1
                && candidate.starts_with(|c: char| c.is_ascii_uppercase())
                && candidate
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
            .then_some(candidate)
        })
        .next_back();
    match name {
        Some(name) => format!(", Code {number} ({name})"),
        None => format!(", Code {number}"),
    }
}

fn curl_error(code: i32) -> String {
    let words = match code {
        6 => "could not resolve the host",
        7 => "could not connect",
        28 => "timed out",
        35 => "TLS handshake failed",
        52 => "empty reply",
        56 => "connection reset",
        60 => "certificate not trusted",
        _ => "failed",
    };
    format!("{words}, curl exit {code}")
}

/// True when `DESC TABLE ... FORMAT TabSeparated` lists a column named EventName.
pub fn has_event_name(description: &str) -> bool {
    description
        .lines()
        .any(|line| line.split('\t').next() == Some("EventName"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_login_is_escaped_for_curl() {
        assert_eq!(curl_login("struct", "pw"), "user = \"struct:pw\"\n");
        assert_eq!(
            curl_login("a\"b", "c\\d\ne"),
            "user = \"a\\\"b:c\\\\d\\ne\"\n"
        );
    }

    #[test]
    fn a_file_of_authorities_is_trusted_beside_the_system_s() {
        assert!(trust(None).is_empty());
        assert_eq!(
            trust(Some("/run/secrets/ca.pem")),
            [
                "--cacert",
                "/run/secrets/ca.pem",
                "--capath",
                "/etc/ssl/certs"
            ]
        );
    }

    #[test]
    fn errors_are_named_without_their_message() {
        let body = "Code: 60. DB::Exception: Unknown table expression identifier 'otel_logs' \
                    in scope (UNKNOWN_TABLE) (version 26.6.8.7 (official build))\n";
        assert_eq!(error_name(body), ", Code 60 (UNKNOWN_TABLE)");
        let login = "Code: 516. DB::Exception: struct: Authentication failed: password is \
                     incorrect, or there is no user with such name. (AUTHENTICATION_FAILED) \
                     (version 26.6.8.7 (official build))";
        assert_eq!(error_name(login), ", Code 516 (AUTHENTICATION_FAILED)");
        assert_eq!(error_name("Bad Gateway"), "");
        assert_eq!(error_name("Code: 999. no name here"), ", Code 999");
        assert_eq!(
            describe(
                &Answer::Refused {
                    status: "404".into(),
                    body: body.into()
                },
                "ch:8123"
            ),
            "ClickHouse at ch:8123 answered HTTP 404, Code 60 (UNKNOWN_TABLE)"
        );
        assert_eq!(
            describe(&Answer::Silent { curl_exit: 7 }, "ch:8123"),
            "no answer from ClickHouse at ch:8123 (could not connect, curl exit 7)"
        );
    }

    #[test]
    fn event_name_is_found_only_as_a_column() {
        let columns = "Timestamp\tDateTime64(9)\t\t\t\t\t\nEventName\tString\t\t\t\t\t\n";
        assert!(has_event_name(columns));
        assert!(has_event_name("EventName\tString"));
        assert!(!has_event_name(
            "Timestamp\tDateTime64(9)\nBody\tString\tEventName"
        ));
        assert!(!has_event_name(""));
    }
}

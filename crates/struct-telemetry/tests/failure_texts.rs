//! The client's errors against stand-ins for a failing ClickHouse, on this machine: none of their
//! texts holds what the request asked for. Each request binds a marker as a statement's value
//! (`param_<name>`, sent in the URL), and each stand-in quotes it back as a failing ClickHouse
//! would.

use std::time::Duration;

use serde::Deserialize;
use struct_telemetry::{ClickHouse, Connection, Error};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MARKER: &str = "marker-0c4e7f1d";
/// Quoted by a long refusal so that it ends where the client cuts ClickHouse's message, as an
/// error's name would.
const TOKEN: &str = "MARKER_0C4E7F1D";

/// How the stand-in answers each request.
#[derive(Clone, Copy)]
enum Fails {
    /// It reads the request, then closes the connection without an answer.
    Drops,
    /// It answers ClickHouse's exception for a statement it can't parse, quoting the marker.
    Refuses,
    /// It answers an exception whose quoted text ends with `(TOKEN)` at the 2,000th character,
    /// ClickHouse's own name and version after it.
    RefusesLong,
    /// It answers a row whose column holds the marker where a number belongs.
    Malformed,
}

/// A stand-in ClickHouse on a port of this machine, answering every request as `fails` says.
async fn stand_in(fails: Fails) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(answer(stream, fails));
        }
    });
    format!("http://{address}")
}

async fn answer(mut stream: TcpStream, fails: Fails) {
    read_request(&mut stream).await;
    let (status, headers, body) = match fails {
        Fails::Drops => return,
        Fails::Refuses => (
            "400 Bad Request",
            "X-ClickHouse-Exception-Code: 62\r\n",
            format!(
                "Code: 62. DB::Exception: Syntax error: failed at position 8 ('{MARKER}'): \
                 {MARKER}. Expected one of: ... (SYNTAX_ERROR) (version 26.6.8.7 (official build))"
            ),
        ),
        Fails::RefusesLong => {
            let start = "Code: 62. DB::Exception: Syntax error: failed at position 8 (";
            let token = format!("({TOKEN})");
            let filler = "x".repeat(2_000 - start.len() - token.len());
            (
                "400 Bad Request",
                "X-ClickHouse-Exception-Code: 62\r\n",
                format!(
                    "{start}{filler}{token}. (SYNTAX_ERROR) (version 26.6.8.7 (official build))"
                ),
            )
        }
        Fails::Malformed => (
            "200 OK",
            "",
            format!("{{\"service\":\"{MARKER}\",\"n\":\"{MARKER}\"}}\n"),
        ),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Reads a request's head and its body, by its `Content-Length`.
async fn read_request(stream: &mut TcpStream) {
    let mut seen = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let Ok(read) = stream.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            return;
        }
        seen.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&seen);
        let Some(end) = text.find("\r\n\r\n") else {
            continue;
        };
        let length = text[..end]
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        if seen.len() >= end + 4 + length {
            return;
        }
    }
}

fn client(endpoint: String) -> ClickHouse {
    ClickHouse::new(Connection {
        endpoint,
        user: "default".into(),
        password: String::new(),
        timeout: Duration::from_secs(10),
    })
    .unwrap()
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Counted {
    service: String,
    n: u64,
}

/// One read of the stand-in, with the marker bound as the statement's value.
async fn read(fails: Fails) -> Error {
    client(stand_in(fails).await)
        .rows::<Counted>(
            "SELECT service, count() AS n FROM traces WHERE service = {value:String} GROUP BY service",
            &[("param_value", MARKER)],
        )
        .await
        .unwrap_err()
}

fn assert_clean(error: &Error) {
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(MARKER), "{text}");
    }
}

#[tokio::test]
async fn a_dropped_connection_s_error_leaves_out_the_url_and_its_values() {
    let error = read(Fails::Drops).await;
    assert!(matches!(error, Error::Transport(_)), "{error:?}");
    assert_clean(&error);
    assert_eq!(
        error.to_string(),
        "ClickHouse could not be reached: error sending request"
    );
}

#[tokio::test]
async fn a_refusal_s_text_keeps_its_code_and_name_and_leaves_out_the_statement() {
    let error = read(Fails::Refuses).await;
    assert_clean(&error);
    assert_eq!(
        error.to_string(),
        "ClickHouse refused the statement: code 62 (SYNTAX_ERROR)"
    );
    // ClickHouse's own words stay with the error, for an answer that must carry them.
    let Error::Server { code, message, .. } = &error else {
        panic!("{error:?}")
    };
    assert_eq!(*code, Some(62));
    assert!(message.contains(MARKER));
}

#[tokio::test]
async fn a_refusal_s_name_is_read_from_the_whole_answer_not_from_where_it_is_cut() {
    let error = read(Fails::RefusesLong).await;
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(TOKEN), "{text}");
    }
    assert_eq!(
        error.to_string(),
        "ClickHouse refused the statement: code 62 (SYNTAX_ERROR)"
    );
    // The message kept for answers is cut at 2,000 characters, right after the token.
    let Error::Server { message, .. } = &error else {
        panic!("{error:?}")
    };
    assert!(message.ends_with(&format!("({TOKEN})")), "{message}");
}

#[tokio::test]
async fn a_malformed_row_is_named_by_its_column_and_type_not_its_values() {
    let error = read(Fails::Malformed).await;
    assert_clean(&error);
    assert_eq!(
        error.to_string(),
        "ClickHouse's answer could not be read: row 1: the column n should hold u64"
    );
}

//! A stand-in webhook receiver and Slack Web API for trying the evaluator: HTTPS on 127.0.0.1 with a
//! certificate authority it makes at start, keeping every request it is sent.
//!
//! ```text
//! cargo run --example receiver -- <port> <directory>
//! ```
//!
//! In `<directory>` it writes `ca.pem` (give it to the evaluator as `STRUCT_WEBHOOK_CA_FILE`) and appends
//! one JSON line per request to `requests.jsonl`: when it arrived, whether it was signed and whether the
//! signature is right for the secret `proof-secret`, whether it came with a bearer token, and the body.
//! A request whose path ends in `/chat.postMessage` or `/chat.update` is Slack's (point
//! `STRUCT_SLACK_API_URL` at `https://127.0.0.1:<port>/slack/`) and is answered as Slack answers a
//! post (`{"ok": true, "channel": ..., "ts": ...}`, a new `ts`) or an edit (the edited message's
//! `ts`). While `<directory>/slack-answers` has lines, each Slack request takes the first one as its
//! answer instead, and it is taken out: `{"status": 200, "body": {...}}` answers with that body,
//! `{"status": 429, "retry_after": <seconds>}` as a rate limit, and `{"hold": <seconds>}` holds the
//! request that long (a client that gives up first is written down as `closed_by_client`). When
//! `<directory>/slack-tokens` exists, its lines are the bot tokens this Slack
//! knows, and a post is answered as Slack answers one without a token (`not_authed`) or with one it
//! does not know (`invalid_auth`); the journal says whether the post's token was one of them
//! (`token_known`), never the token. It answers by `<directory>/mode`, read at each request: `ok` (the default) answers
//! 200, `fail` 503 (`fail <path>`: 503 to requests for that path only, 200 to the rest), `hold <seconds>` holds the request that long before answering 200 (a send in flight
//! when a process is killed), a client that goes away meanwhile written down as `closed_by_client`, and
//! `ratelimit <seconds>` answers the next request 429 with `Retry-After: <seconds>` and sets the mode
//! back to `ok`.
//!
//! It also stands in for the Slack calls the alert card's chart makes, answered as Slack answers
//! them and kept in the journal with `"files": true` (none takes a line of `slack-answers`):
//! `auth.test` names the token's scopes in `x-oauth-scopes`, `<directory>/slack-scopes` when it
//! exists, else `chat:write,files:write,files:read`; `files.getUploadURLExternal` gives an upload
//! address on this receiver, where the bytes are kept as `<directory>/uploads/<file id>.png`;
//! `files.completeUploadExternal` finishes the upload; `files.info` names the file's `mimetype`,
//! `image/png` from `<directory>/files-ready-ms` milliseconds (default 500) after the upload was
//! finished and empty before, as Slack's processing goes; and `files.delete` deletes it.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, SanType};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

const SECRET: &str = "proof-secret";

#[tokio::main]
async fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(port), Some(dir)) = (args.next(), args.next()) else {
        eprintln!("usage: receiver <port> <directory>");
        return ExitCode::from(2);
    };
    let Ok(port) = port.parse::<u16>() else {
        eprintln!("receiver: not a port: {port}");
        return ExitCode::from(2);
    };
    match listen(port, PathBuf::from(dir)).await {
        Ok((port, server)) => {
            println!("receiver: listening on https://127.0.0.1:{port}");
            let _ = server.await;
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("receiver: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Listen on 127.0.0.1:`port` (0: any free port), with `ca.pem` written to `dir` first: the port
/// bound, and the task that answers.
pub async fn listen(port: u16, dir: PathBuf) -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let (pem, config) = authority().map_err(|e| e.to_string())?;
    std::fs::write(dir.join("ca.pem"), pem).map_err(|e| e.to_string())?;
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let acceptor = acceptor.clone();
            let dir = dir.clone();
            tokio::spawn(async move {
                if let Ok(stream) = acceptor.accept(stream).await {
                    answer(stream, &dir).await;
                }
            });
        }
    });
    Ok((port, server))
}

/// A certificate authority, and a certificate it signed for 127.0.0.1 and `localhost`.
fn authority() -> Result<(String, rustls::ServerConfig), Box<dyn std::error::Error>> {
    let authority_key = KeyPair::generate()?;
    let mut authority = CertificateParams::new(Vec::<String>::new())?;
    authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    authority
        .distinguished_name
        .push(DnType::CommonName, "stand-in receiver authority");
    let authority = authority.self_signed(&authority_key)?;
    let leaf_key = KeyPair::generate()?;
    let mut leaf = CertificateParams::new(vec!["localhost".to_string()])?;
    leaf.subject_alt_names
        .push(SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    let leaf = leaf.signed_by(&leaf_key, &authority, &authority_key)?;
    let chain: Vec<CertificateDer<'static>> = vec![leaf.der().clone()];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
    // The ring provider the senders use too; post-quantum key exchange doesn't matter to a
    // stand-in.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    Ok((authority.pem(), config))
}

fn mode(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("mode"))
        .map(|mode| mode.trim().to_string())
        .unwrap_or_else(|_| "ok".to_string())
}

/// The bot tokens this Slack knows, one a line in `<directory>/slack-tokens`; none when the file
/// isn't there, and then any post is answered.
fn slack_tokens(dir: &Path) -> Option<Vec<String>> {
    std::fs::read_to_string(dir.join("slack-tokens"))
        .ok()
        .map(|tokens| {
            tokens
                .lines()
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .map(str::to_string)
                .collect()
        })
}

/// The first of `<directory>/slack-answers`' lines, taken out of it; none when it has none.
fn next_answer(dir: &Path) -> Option<serde_json::Value> {
    static ANSWERS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one_at_a_time = ANSWERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = dir.join("slack-answers");
    let text = std::fs::read_to_string(&path).ok()?;
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let first = lines.next()?;
    let rest: Vec<&str> = lines.collect();
    let _ = std::fs::write(&path, rest.join("\n"));
    serde_json::from_str(first).ok()
}

/// Append `entry` to the journal as one line: requests answered at once never interleave theirs.
fn record(dir: &Path, entry: serde_json::Value) {
    use std::io::Write;
    static JOURNAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let line = format!("{entry}\n");
    let _one_at_a_time = JOURNAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("requests.jsonl"))
    {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Slack's answer to a call of the chart's (`auth.test`, the `files.*` methods, the upload address it
/// gives): its status, extra headers and body; `None` for any other request.
fn files(
    dir: &Path,
    path: &str,
    host: Option<String>,
    body: &[u8],
) -> Option<(u16, String, String)> {
    let uploads = dir.join("uploads");
    let form: std::collections::HashMap<String, String> = url::form_urlencoded::parse(body)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let ok = |value: serde_json::Value| Some((200, String::new(), value.to_string()));
    let missing = || ok(serde_json::json!({"ok": false, "error": "file_not_found"}));
    let id_ok = |id: &str| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric());
    if let Some(id) = path.strip_prefix("/slack-upload/") {
        if !id_ok(id) {
            return Some((404, String::new(), String::new()));
        }
        let _ = std::fs::create_dir_all(&uploads);
        let _ = std::fs::write(uploads.join(format!("{id}.png")), body);
        return Some((200, String::new(), String::new()));
    }
    let method = path.rsplit('/').next().unwrap_or_default();
    match method {
        "auth.test" => {
            let scopes = std::fs::read_to_string(dir.join("slack-scopes"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "chat:write,files:write,files:read".to_string());
            Some((
                200,
                format!("x-oauth-scopes: {scopes}\r\n"),
                serde_json::json!({"ok": true, "team": "Stand-in", "user": "struct"}).to_string(),
            ))
        }
        "files.getUploadURLExternal" => {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            let id = format!(
                "F0PROOF{:04}",
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            let host = host.unwrap_or_else(|| "127.0.0.1".to_string());
            ok(serde_json::json!({
                "ok": true,
                "upload_url": format!("https://{host}/slack-upload/{id}"),
                "file_id": id,
            }))
        }
        "files.completeUploadExternal" => {
            let listed: serde_json::Value = form
                .get("files")
                .and_then(|files| serde_json::from_str(files).ok())
                .unwrap_or(serde_json::Value::Null);
            let mut done = Vec::new();
            for file in listed.as_array().into_iter().flatten() {
                let id = file["id"].as_str().unwrap_or_default();
                if !id_ok(id) || !uploads.join(format!("{id}.png")).exists() {
                    return missing();
                }
                let _ = std::fs::write(
                    uploads.join(format!("{id}.complete")),
                    chrono::Utc::now().timestamp_millis().to_string(),
                );
                done.push(serde_json::json!({"id": id, "title": file["title"]}));
            }
            ok(serde_json::json!({"ok": true, "files": done}))
        }
        "files.info" => {
            let id = form.get("file").cloned().unwrap_or_default();
            if !id_ok(&id) {
                return missing();
            }
            let Ok(finished) = std::fs::read_to_string(uploads.join(format!("{id}.complete")))
            else {
                return missing();
            };
            let ready_ms: i64 = std::fs::read_to_string(dir.join("files-ready-ms"))
                .ok()
                .and_then(|text| text.trim().parse().ok())
                .unwrap_or(500);
            let finished: i64 = finished.trim().parse().unwrap_or(0);
            let ready = chrono::Utc::now().timestamp_millis() >= finished + ready_ms;
            ok(serde_json::json!({
                "ok": true,
                "file": {"id": id, "mimetype": if ready { "image/png" } else { "" }},
            }))
        }
        "files.delete" => {
            let id = form.get("file").cloned().unwrap_or_default();
            if !id_ok(&id) || !uploads.join(format!("{id}.png")).exists() {
                return missing();
            }
            let _ = std::fs::rename(
                uploads.join(format!("{id}.png")),
                uploads.join(format!("{id}.deleted.png")),
            );
            let _ = std::fs::remove_file(uploads.join(format!("{id}.complete")));
            ok(serde_json::json!({"ok": true}))
        }
        _ => None,
    }
}

async fn answer<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, dir: &Path) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let header = |name: &str| {
        headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.clone())
    };
    let length: usize = header("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => body.extend_from_slice(&chunk[..read]),
        }
    }
    let signature = header("x-struct-signature");
    let expected = struct_notify::webhook::signature(SECRET, &body);
    let token = header("authorization").and_then(|value| {
        value
            .strip_prefix("Bearer ")
            .map(|token| token.trim().to_string())
    });
    let bearer = token.is_some();
    let path = request_line
        .split(' ')
        .nth(1)
        .unwrap_or_default()
        .to_string();
    if let Some((status, headers, answer)) = files(dir, &path, header("host"), &body) {
        let mut logged = serde_json::json!({
            "at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            "request": request_line,
            "files": true,
            "bearer": bearer,
            "outcome": status.to_string(),
            "bytes": body.len(),
            "answer": serde_json::from_str::<serde_json::Value>(&answer).unwrap_or(serde_json::Value::Null),
        });
        if !path.starts_with("/slack-upload/") {
            logged["form"] = serde_json::Value::Object(
                url::form_urlencoded::parse(&body)
                    .map(|(k, v)| (k.into_owned(), serde_json::Value::String(v.into_owned())))
                    .collect(),
            );
        }
        record(dir, logged);
        let reply = format!(
            "HTTP/1.1 {status} Stand-in\r\nContent-Type: application/json\r\n{headers}\
             Content-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }
    let slack = request_line
        .split(' ')
        .nth(1)
        .is_some_and(|path| path.ends_with("/chat.postMessage") || path.ends_with("/chat.update"));
    let update = request_line
        .split(' ')
        .nth(1)
        .is_some_and(|path| path.ends_with("/chat.update"));
    // Slack's refusal of the post's token, when this Slack knows its tokens.
    let known = slack_tokens(dir).filter(|_| slack).map(|tokens| {
        token
            .as_ref()
            .is_some_and(|token| tokens.iter().any(|known| known == token))
    });
    let refusal = match (known, token.as_deref()) {
        (Some(false), None | Some("")) => Some("not_authed"),
        (Some(false), Some(_)) => Some("invalid_auth"),
        _ => None,
    };
    let mode = mode(dir);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
    let entry = |outcome: &str| {
        serde_json::json!({
            "at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            "request": request_line,
            "slack": slack,
            "bearer": bearer,
            "token_known": known,
            "signed": signature.is_some(),
            "signature_ok": signature.as_deref() == Some(expected.as_str()),
            "mode": mode,
            "outcome": outcome,
            "body": json,
        })
    };
    if let Some(error) = refusal {
        // As Slack refuses a post's token: 200, and the error in the body.
        record(dir, entry(error));
        let answer = serde_json::json!({"ok": false, "error": error}).to_string();
        let reply = format!(
            "HTTP/1.1 200 Stand-in\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{answer}",
            answer.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }
    if let Some(scripted) = slack.then(|| next_answer(dir)).flatten() {
        let mut logged = entry("scripted");
        logged["answer"] = scripted.clone();
        record(dir, logged);
        if let Some(seconds) = scripted["hold"].as_u64() {
            let closed =
                tokio::time::timeout(Duration::from_secs(seconds), stream.read(&mut chunk)).await;
            if matches!(closed, Ok(Ok(0)) | Ok(Err(_))) {
                record(dir, entry("closed_by_client"));
                return;
            }
        }
        let status = scripted["status"].as_u64().unwrap_or(200);
        let answer = scripted
            .get("body")
            .map(|body| body.to_string())
            .unwrap_or_default();
        let retry_after = scripted["retry_after"]
            .as_u64()
            .map(|seconds| format!("Retry-After: {seconds}\r\n"))
            .unwrap_or_default();
        let reply = format!(
            "HTTP/1.1 {status} Stand-in\r\nContent-Type: application/json\r\n{retry_after}\
             Content-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }
    if let Some(seconds) = mode
        .strip_prefix("ratelimit ")
        .and_then(|s| s.parse::<u64>().ok())
    {
        // Once: the next request is answered as usual.
        let _ = std::fs::write(dir.join("mode"), "ok\n");
        record(dir, entry("429"));
        let reply = format!(
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: {seconds}\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        let _ = stream.write_all(reply.as_bytes()).await;
        let _ = stream.shutdown().await;
        return;
    }
    let failing = mode == "fail" || mode.strip_prefix("fail ") == Some(path.as_str());
    let status = if failing {
        503
    } else if let Some(seconds) = mode
        .strip_prefix("hold ")
        .and_then(|s| s.parse::<u64>().ok())
    {
        record(dir, entry("held"));
        // Hold the answer; a client that goes away meanwhile ends the read with nothing.
        let closed =
            tokio::time::timeout(Duration::from_secs(seconds), stream.read(&mut chunk)).await;
        if matches!(closed, Ok(Ok(0)) | Ok(Err(_))) {
            record(dir, entry("closed_by_client"));
            return;
        }
        200
    } else {
        200
    };
    record(dir, entry(&status.to_string()));
    // Slack's answer to a post: the channel's id and the message's timestamp, which a thread is
    // named by; to an edit, the edited message's.
    let answer = if slack && status == 200 {
        let now = chrono::Utc::now();
        let ts = match json["ts"].as_str() {
            Some(ts) if update => ts.to_string(),
            _ => format!("{}.{:06}", now.timestamp(), now.timestamp_subsec_micros()),
        };
        serde_json::json!({
            "ok": true,
            "channel": json["channel"].as_str().unwrap_or("C0PROOF0001"),
            "ts": ts,
        })
        .to_string()
    } else {
        String::new()
    };
    let reply = format!(
        "HTTP/1.1 {status} Stand-in\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{answer}",
        answer.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

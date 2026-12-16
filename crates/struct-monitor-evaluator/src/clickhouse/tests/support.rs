use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use struct_ql::{ParamValue, ReadRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::clickhouse::request::ClientSettings;
use crate::clickhouse::{Admission, Login, Reader, Settings};

pub fn local_settings(port: u16) -> Settings {
    Settings {
        host: "127.0.0.1".into(),
        port,
        database: "default".into(),
        username: "telemetry_monitor".into(),
        password: "secret".into(),
        login: Login::Monitor,
        secure: false,
    }
}

pub fn read_request() -> ReadRequest {
    ReadRequest {
        sql: "SELECT 1 AS x".into(),
        parameters: vec![("p0".into(), ParamValue::Str("v".into()))],
        settings: struct_ql::evaluate::monitor_query_settings(),
    }
}

pub async fn serve(
    answer: impl Fn(usize) -> Option<Vec<u8>> + Send + Sync + 'static,
) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let seen = seen.clone();
            let answer = answer.clone();
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let Ok(n) = socket.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..n]);
                    let Some(head_end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buffer[..head_end]).to_lowercase();
                    let length: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .map(|v| v.trim().parse().unwrap())
                        .unwrap_or(0);
                    if buffer.len() < head_end + 4 + length {
                        continue;
                    }
                    buffer.drain(..head_end + 4 + length);
                    let n = seen.fetch_add(1, Ordering::SeqCst);
                    match answer(n) {
                        Some(response) => {
                            if socket.write_all(&response).await.is_err() {
                                return;
                            }
                        }
                        None => return,
                    }
                }
            });
        }
    });
    (port, count)
}

pub fn http(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

pub async fn local_reader(port: u16) -> Reader {
    Reader::new(
        local_settings(port),
        Admission::monitor(),
        ClientSettings::python_defaults(),
        struct_ql::scope::ReadScope::single("default"),
    )
    .unwrap()
}

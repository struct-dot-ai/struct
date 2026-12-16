//! One read's HTTP request, as clickhouse-connect 1.x sends it for the Python reader (recorded in
//! `tests/data/clickhouse/samples.json`): the same URL parameters in the same order, the same body.
//!
//! URL: the client settings its start-up chose (`date_time_input_format`,
//! `cast_string_to_dynamic_use_inference`, `cancel_http_readonly_queries_on_client_close`, each only
//! while the login may change it), `database`, `client_protocol_version`, the read's settings in the
//! caller's order, the block size default for raw attribute aggregates, `query_id`, the server-side
//! parameters (`param_<name>`), then `wait_end_of_query`
//! and the progress-header settings. Body: `<sql>\n FORMAT Native`. When the parameters, URL-encoded,
//! pass 4096 characters, the query and the parameters go as a `multipart/form-data` body instead, as
//! clickhouse-connect's `use_form_encoding` decides. Python's `enable_http_compression` is left out: it
//! only asks for compressed answers, which this reader doesn't accept. A failure that names the request's
//! URL names Python's ([`python_url`]), with it.

use struct_ql::pyfmt::float_repr;
use struct_ql::ParamValue;

use super::Settings;

/// clickhouse-connect's `MAX_URL_BIND_PARAM_LENGTH`.
pub const MAX_URL_PARAMETERS: usize = 4096;

/// What the login's start-up found the reader should send on every read (clickhouse-connect's
/// `init_sequence` and `apply_http_server_settings`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientSettings {
    /// The settings sent before `database`, in order.
    pub leading: Vec<(String, String)>,
    /// `client_protocol_version`: `Some(54405)` when the start-up probe saw the Native block info.
    pub protocol_version: Option<u32>,
    /// `send_progress_in_http_headers` and `http_headers_progress_interval_ms`, when sent.
    pub trailing: Vec<(String, String)>,
    /// Whether the Python reader asks for compressed answers with `enable_http_compression=1` after the
    /// `query_id` (the login may change it and it isn't on: `send_comp_setting`). Not sent here; only the
    /// URL a failure names has it ([`python_url`]).
    pub compression: bool,
}

impl ClientSettings {
    /// What the Python reader sends to a login that may change every setting it sets (`telemetry_reader`
    /// and the workload logins locally): the recorded requests' parameters.
    pub fn python_defaults() -> ClientSettings {
        ClientSettings {
            leading: vec![
                ("date_time_input_format".into(), "best_effort".into()),
                ("cast_string_to_dynamic_use_inference".into(), "1".into()),
                (
                    "cancel_http_readonly_queries_on_client_close".into(),
                    "1".into(),
                ),
            ],
            protocol_version: Some(super::native::PROTOCOL_VERSION),
            trailing: vec![
                ("send_progress_in_http_headers".into(), "1".into()),
                ("http_headers_progress_interval_ms".into(), "55000".into()),
            ],
            compression: true,
        }
    }
}

/// A request's URL as aiohttp names it in an error (`str(ClientRequest.url)`, yarl's
/// `URL(base).extend_query(params)`): the client's `scheme://host:port/` as yarl writes it (the host in
/// lower case, the scheme's default port left out), then `query`, the parameters this reader sends, in
/// clickhouse-connect's order, with `enable_http_compression=1` after the `query_id` when the Python
/// reader asks for compressed answers, each name and value quoted as yarl quotes a query part.
pub fn python_url(
    settings: &Settings,
    client: &ClientSettings,
    query: &[(String, String)],
) -> String {
    let scheme = if settings.secure { "https" } else { "http" };
    let default_port = if settings.secure { 443 } else { 80 };
    let host = settings.host.trim().to_ascii_lowercase();
    let mut url = if settings.port == default_port {
        format!("{scheme}://{host}/")
    } else {
        format!("{scheme}://{host}:{}/", settings.port)
    };
    let mut pairs: Vec<String> = Vec::with_capacity(query.len() + 1);
    for (name, value) in query {
        pairs.push(format!("{}={}", yarl_quote(name), yarl_quote(value)));
        if name == "query_id" && client.compression {
            pairs.push("enable_http_compression=1".into());
        }
    }
    if !pairs.is_empty() {
        url.push('?');
        url.push_str(&pairs.join("&"));
    }
    url
}

/// yarl's `QUERY_PART_QUOTER` (`_Quoter(safe="?/:@", qs=True, requote=False)`): letters, digits,
/// `-._~!$'()*,` and `?/:@` stay, a space is `+`, and every other UTF-8 byte is `%XX` in upper case.
pub fn yarl_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b' ' => out.push('+'),
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'.'
            | b'_'
            | b'~'
            | b'!'
            | b'$'
            | b'\''
            | b'('
            | b')'
            | b'*'
            | b','
            | b'?'
            | b'/'
            | b':'
            | b'@' => out.push(char::from(byte)),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// A read's request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRead {
    pub query: Vec<(String, String)>,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// The request for `sql` with `parameters` and the (already capped and checked) `settings`.
pub fn build(
    client: &ClientSettings,
    database: &str,
    sql: &str,
    parameters: &[(String, ParamValue)],
    settings: &[(String, String)],
    query_id: &str,
    boundary: &str,
) -> HttpRead {
    let mut query: Vec<(String, String)> = client.leading.clone();
    query.push(("database".into(), database.to_string()));
    if let Some(version) = client.protocol_version {
        query.push(("client_protocol_version".into(), version.to_string()));
    }
    query.extend(settings.iter().cloned());
    if let Some(size) = struct_ql::compile::raw::attribute_aggregate_block_size(sql, settings) {
        query.push(("max_block_size".into(), size.into()));
    }
    query.push(("query_id".into(), query_id.to_string()));
    let bound: Vec<(String, String)> = parameters
        .iter()
        .map(|(name, value)| (format!("param_{name}"), bind_value(value, true)))
        .collect();
    let final_query = format!("{sql}\n FORMAT Native");
    let (content_type, body) = if use_form(&bound) {
        let mut body = Vec::new();
        let mut part = |name: &str, value: &str| {
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Type: text/plain\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(value.as_bytes());
            body.extend_from_slice(b"\r\n");
        };
        part("query", &final_query);
        for (name, value) in &bound {
            part(name, value);
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        (format!("multipart/form-data; boundary={boundary}"), body)
    } else {
        query.extend(bound);
        (
            "text/plain; charset=utf-8".to_string(),
            final_query.into_bytes(),
        )
    };
    query.push(("wait_end_of_query".into(), "1".into()));
    query.extend(client.trailing.iter().cloned());
    HttpRead {
        query,
        content_type,
        body,
    }
}

/// clickhouse-connect's `use_form_encoding`: the parameters' raw length, or failing that their
/// `urlencode(..., quote_via=quote)` length, past [`MAX_URL_PARAMETERS`].
pub fn use_form(bound: &[(String, String)]) -> bool {
    if bound.is_empty() {
        return false;
    }
    let raw: usize = bound
        .iter()
        .map(|(k, v)| k.chars().count() + v.chars().count())
        .sum();
    if raw > MAX_URL_PARAMETERS {
        return true;
    }
    let encoded: usize = bound
        .iter()
        .map(|(k, v)| quoted_length(k) + 1 + quoted_length(v))
        .sum::<usize>()
        + bound.len().saturating_sub(1);
    encoded > MAX_URL_PARAMETERS
}

/// `len(urllib.parse.quote(text, safe=""))`: unreserved characters stay, every other UTF-8 byte is `%XX`.
fn quoted_length(text: &str) -> usize {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~') {
                1
            } else {
                3
            }
        })
        .sum()
}

/// clickhouse-connect's `format_bind_value`: a top-level string is escaped but not quoted; inside an
/// array it is quoted. Numbers are Python's `str()`.
pub fn bind_value(value: &ParamValue, top_level: bool) -> String {
    match value {
        ParamValue::Str(text) => {
            if top_level {
                escape_str(text)
            } else {
                format!("'{}'", escape_str(text))
            }
        }
        ParamValue::Int(number) => number.to_string(),
        ParamValue::Float(number) => float_repr(*number),
        ParamValue::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|item| bind_value(item, false))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// `escape_str`: a backslash before each `\`, `'`, `` ` ``, tab and newline.
pub fn escape_str(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '\'' | '`' | '\t' | '\n') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

//! Logs: one line per event on stdout, each naming the role that wrote it, and never a key.
//!
//! - **The role.** Each role runs its tasks and requests inside a span named for it
//!   ([`LogRole::span`]). A line takes the nearest such span it is in; a line written outside
//!   any, by a task a library started, takes the role its crate belongs to; anything else is the
//!   server's.
//! - **No key.** Every line is scrubbed before it is written ([`scrub`]): text shaped like a
//!   Struct key keeps its first 8 characters and loses the rest. The libraries already log key
//!   ids and prefixes only; this holds for any line, whoever wrote it.
//! - **Never blocking.** Lines go through ingest's writer: a background thread writes them, and
//!   when stdout cannot keep up, new lines are dropped and counted rather than held, so a stalled
//!   log reader never stalls a request. Ingest reports the count with its totals.

use std::borrow::Cow;
use std::fmt::Write as _;

use serde_json::Value;
use tracing::field::{Field, Visit};
use tracing::{Event, Span, Subscriber};
use tracing_appender::non_blocking::ErrorCounter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use crate::config::LogFormat;

/// The target of the spans that name a role.
pub const ROLE_TARGET: &str = "struct_server::role";

/// The log filter without `RUST_LOG`: `info`, but the MCP library's own lines only from `warn`, as
/// it writes three for every request to `/mcp`, whose tool calls the API's request lines show.
pub const DEFAULT_FILTER: &str = "info,rmcp=warn";

/// Who wrote a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogRole {
    /// Start-up, shutdown, the stores and anything no role owns.
    Server,
    Ingest,
    Api,
    /// The reader of the Observation batches ingest queues.
    Observations,
    Evaluator,
}

impl LogRole {
    pub fn name(self) -> &'static str {
        match self {
            LogRole::Server => "server",
            LogRole::Ingest => "ingest",
            LogRole::Api => "api",
            LogRole::Observations => "observations",
            LogRole::Evaluator => "evaluator",
        }
    }

    /// A span that marks everything inside it as this role's. At the error level, so a filter
    /// that lets any line through keeps it: under `RUST_LOG=warn` too, a line names its role.
    pub fn span(self) -> Span {
        match self {
            LogRole::Server => tracing::error_span!(target: ROLE_TARGET, "server"),
            LogRole::Ingest => tracing::error_span!(target: ROLE_TARGET, "ingest"),
            LogRole::Api => tracing::error_span!(target: ROLE_TARGET, "api"),
            LogRole::Observations => tracing::error_span!(target: ROLE_TARGET, "observations"),
            LogRole::Evaluator => tracing::error_span!(target: ROLE_TARGET, "evaluator"),
        }
    }

    /// The role of a line written outside every role's span, by the crate that wrote it.
    fn of_target(target: &str) -> LogRole {
        let crate_name = target.split("::").next().unwrap_or(target);
        match crate_name {
            "struct_ingest" => LogRole::Ingest,
            "struct_api" | "struct_mcp" | "rmcp" => LogRole::Api,
            "struct_observations" | "struct_observation_consumer" => LogRole::Observations,
            // The evaluator's checks and sends run in tasks of its own, outside its span: their
            // crates' lines are the evaluator's too.
            "struct_evaluator"
            | "struct_monitor_evaluator"
            | "struct_monitors"
            | "struct_monitors_postgres"
            | "struct_notify" => LogRole::Evaluator,
            _ => LogRole::Server,
        }
    }
}

/// Keeps the log writer running; dropping it gives the writer a moment to write what it holds.
pub struct Guard(struct_ingest::logging::LogGuard);

impl Guard {
    /// Let the writer write what it holds, waiting at most `limit`; lines it has not written by
    /// then are lost rather than hold up the exit.
    pub fn flush_within(mut self, limit: std::time::Duration) {
        if let Some(writer) = (self.0).0.take() {
            struct_ingest::logging::drop_within(writer, limit);
        }
    }
}

/// Install the log writer, filtered by `RUST_LOG` (default [`DEFAULT_FILTER`]). Returns the guard
/// to keep until the process ends, and the count of lines dropped because stdout was slow.
pub fn init(format: LogFormat) -> (Guard, ErrorCounter) {
    let (writer, guard) = struct_ingest::logging::log_writer(
        std::io::stdout(),
        struct_ingest::logging::LOG_BUFFER_LINES,
    );
    let dropped = writer.error_counter();
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(Lines { format })
                .with_writer(writer),
        )
        .try_init();
    (
        Guard(struct_ingest::logging::LogGuard(Some(guard))),
        dropped,
    )
}

/// The line format: JSON or text, with the role, scrubbed.
pub struct Lines {
    pub format: LogFormat,
}

impl<S, N> FormatEvent<S, N> for Lines
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let metadata = event.metadata();
        // The scope runs from the innermost span out: the nearest role span names the role.
        let role = ctx
            .event_scope()
            .and_then(|mut scope| {
                scope
                    .find(|span| span.metadata().target() == ROLE_TARGET)
                    .map(|span| span.name())
            })
            .unwrap_or_else(|| LogRole::of_target(metadata.target()).name());
        let mut fields = Fields::default();
        event.record(&mut fields);
        let line = render(
            self.format,
            &timestamp(),
            metadata.level().as_str(),
            role,
            metadata.target(),
            fields,
        );
        writer.write_str(&scrub(&line))?;
        writer.write_char('\n')
    }
}

fn timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// One line, unscrubbed.
fn render(
    format: LogFormat,
    timestamp: &str,
    level: &str,
    role: &str,
    target: &str,
    fields: Fields,
) -> String {
    match format {
        LogFormat::Json => {
            // Written in this order, which a JSON map would not keep: what every line carries,
            // then the event's fields as it gave them.
            let mut line = String::from("{");
            let mut names: Vec<String> = Vec::new();
            let mut put = |name: &str, value: &Value| {
                // A field may not repeat a name, nor replace what every line carries.
                if names.iter().any(|seen| seen == name) {
                    return;
                }
                if !names.is_empty() {
                    line.push(',');
                }
                names.push(name.to_string());
                line.push_str(&Value::from(name).to_string());
                line.push(':');
                line.push_str(&value.to_string());
            };
            put("timestamp", &Value::from(timestamp));
            put("level", &Value::from(level));
            put("role", &Value::from(role));
            put("target", &Value::from(target));
            if let Some(message) = &fields.message {
                put("message", message);
            }
            for (name, value) in &fields.rest {
                put(name, value);
            }
            line.push('}');
            line
        }
        LogFormat::Text => {
            let mut line = format!("{timestamp} {level:>5} {role} {target}:");
            if let Some(Value::String(message)) = &fields.message {
                let _ = write!(line, " {message}");
            }
            for (name, value) in &fields.rest {
                match value {
                    Value::String(text) => {
                        let _ = write!(line, " {name}={text:?}");
                    }
                    other => {
                        let _ = write!(line, " {name}={other}");
                    }
                }
            }
            line
        }
    }
}

/// An event's fields, in the order it gave them.
#[derive(Default)]
struct Fields {
    message: Option<Value>,
    rest: Vec<(String, Value)>,
}

impl Fields {
    fn put(&mut self, field: &Field, value: Value) {
        if field.name() == "message" {
            self.message = Some(value);
        } else {
            self.rest.push((field.name().to_string(), value));
        }
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field, Value::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field, Value::from(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.put(field, Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.put(field, Value::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.put(field, Value::from(value));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.put(field, Value::from(value.to_string()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.put(field, Value::from(format!("{value:?}")));
    }
}

/// What a scrubbed key keeps: as much as a key list shows of it.
const KEY_KEPT: usize = 8;

/// Minimum run after the three-character prefix. Only signed formats can include dots.
const OPAQUE_TAIL: usize = 43;
const DOTTED_TAIL: usize = 40;

/// `line` with every key in it cut to its first 8 characters. A key is found
/// wherever it stands, inside a longer token too (a request id that ends with one, say); shorter
/// runs, such as the 8 characters a key list shows, are left as they are.
pub fn scrub(line: &str) -> Cow<'_, str> {
    let bytes = line.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut at = 0;
    while at + 3 <= bytes.len() {
        let rest = &bytes[at..];
        let (dots, minimum) = if rest.starts_with(b"sk-v1.") || rest.starts_with(b"pk-") {
            (true, DOTTED_TAIL)
        } else if rest.starts_with(b"ak-") || rest.starts_with(b"sk-") {
            (false, OPAQUE_TAIL)
        } else {
            at += 1;
            continue;
        };
        let tail = rest[3..]
            .iter()
            .take_while(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b'-' | b'_')
                    || (dots && **byte == b'.')
            })
            .count();
        if tail < minimum {
            at += 1;
            continue;
        }
        let end = at + 3 + tail;
        let text = out.get_or_insert_with(|| String::with_capacity(line.len()));
        text.push_str(&line[copied..at + KEY_KEPT]);
        text.push_str("[redacted]");
        copied = end;
        at = end;
    }
    match out {
        None => Cow::Borrowed(line),
        Some(mut text) => {
            text.push_str(&line[copied..]);
            Cow::Owned(text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use struct_api::auth::keys::{new_admin_key, new_api_key};
    use struct_api::auth::signing::SigningSecret;

    /// One key of each kind, as the server makes them.
    fn keys() -> Vec<String> {
        let signed = SigningSecret::generate("k1")
            .unwrap()
            .mint("local", None)
            .unwrap();
        vec![new_admin_key(), new_api_key(), signed]
    }

    #[test]
    fn a_key_anywhere_in_a_line_keeps_its_first_eight_characters() {
        let [admin, api, signed] = <[String; 3]>::try_from(keys()).unwrap();
        let line = format!("{{\"message\":\"bad {admin}\",\"key\":\"{signed}\",\"other\":{api}}}");
        assert_eq!(
            scrub(&line),
            format!(
                "{{\"message\":\"bad {}[redacted]\",\"key\":\"{}[redacted]\",\"other\":{}[redacted]}}",
                &admin[..8],
                &signed[..8],
                &api[..8]
            )
        );
    }

    #[test]
    fn signed_api_keys_lose_every_part_after_the_display_prefix() {
        let key = format!("sk-v1.local.k1.{}.{}", "a".repeat(43), "_".repeat(43));
        assert_eq!(
            scrub(&format!("trace_{key} key={key} end")),
            "trace_sk-v1.lo[redacted] key=sk-v1.lo[redacted] end"
        );
    }

    #[test]
    fn a_key_inside_a_longer_token_is_found_too() {
        for key in keys() {
            for before in ["trace_", "x", "-", ".", "a.b-", "id=", ""] {
                for after in ["", "_1", ".x", " end"] {
                    let request_id = format!("{before}{key}{after}");
                    for format in [LogFormat::Json, LogFormat::Text] {
                        let fields = Fields {
                            message: Some(Value::from("request")),
                            rest: vec![("request_id".into(), Value::from(request_id.clone()))],
                        };
                        let line =
                            render(format, "now", "INFO", "api", "struct_api::request", fields);
                        let scrubbed = scrub(&line);
                        assert!(!scrubbed.contains(&key), "{scrubbed}");
                        assert!(!scrubbed.contains(&key[..20]), "{scrubbed}");
                        assert!(scrubbed.contains(&key[..8]), "{scrubbed}");
                    }
                }
            }
        }
    }

    #[test]
    fn prefixes_ids_and_words_are_left_alone() {
        for line in [
            "api_key_prefix=pk-v2.lo",
            "api_key_prefix=sk-v1.abcd",
            "prefix sk-abcde and pk-v2.abcd",
            "task-0123456789abcdefghij0123456789 and disk-0123456789abcdefghij",
            "key_id=6f9619ff-8b86-d011-b42d-00cf4fc964ff",
            "hash 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
        ] {
            assert_eq!(scrub(line), line);
            assert!(matches!(scrub(line), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn a_line_names_its_role_level_target_and_fields() {
        let fields = Fields {
            message: Some(Value::from("serving")),
            rest: vec![
                ("address".into(), Value::from("0.0.0.0:8080")),
                ("level".into(), Value::from("not this")),
                ("count".into(), Value::from(3)),
            ],
        };
        let line = render(
            LogFormat::Json,
            "2026-12-04T00:00:00.000000Z",
            "INFO",
            "api",
            "struct_server::server",
            fields,
        );
        assert_eq!(
            line,
            "{\"timestamp\":\"2026-12-04T00:00:00.000000Z\",\"level\":\"INFO\",\"role\":\"api\",\
             \"target\":\"struct_server::server\",\"message\":\"serving\",\
             \"address\":\"0.0.0.0:8080\",\"count\":3}"
        );
        let fields = Fields {
            message: Some(Value::from("serving")),
            rest: vec![("address".into(), Value::from("0.0.0.0:8080"))],
        };
        let text = render(
            LogFormat::Text,
            "2026-12-04T00:00:00.000000Z",
            "INFO",
            "api",
            "struct_server",
            fields,
        );
        assert_eq!(
            text,
            "2026-12-04T00:00:00.000000Z  INFO api struct_server: serving address=\"0.0.0.0:8080\""
        );
    }

    #[test]
    fn a_line_outside_every_role_takes_its_crates_role() {
        assert_eq!(
            LogRole::of_target("struct_ingest::native_batches"),
            LogRole::Ingest
        );
        assert_eq!(LogRole::of_target("struct_ingest"), LogRole::Ingest);
        assert_eq!(LogRole::of_target("struct_api::request"), LogRole::Api);
        // The evaluator's checks and sends run outside its span.
        for target in [
            "struct_notify::webhook",
            "struct_monitors_postgres::store",
            "struct_monitor_evaluator::check_loop",
        ] {
            assert_eq!(LogRole::of_target(target), LogRole::Evaluator, "{target}");
        }
        assert_eq!(LogRole::of_target("sqlx::query"), LogRole::Server);
        assert_eq!(LogRole::of_target("struct_server"), LogRole::Server);
    }
}

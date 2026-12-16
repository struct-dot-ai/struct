//! Console output follows the Python logging format
//! `[%(asctime)s] %(levelname)-8s [%(name)s:%(lineno)d] %(message)s`.
//! Timestamps use local time to the second (`TZ=UTC` in the container).
//! Container Apps stores the lines in `ContainerAppConsoleLogs.Log_s`.
//! Fields follow the message so errors such as `delivery_failed` include their cause.
//!
//! - `exception.message` (a line Python logs with a traceback) alone on the next line, where the
//!   traceback's last line would be;
//! - each other field as `name: value` on a line of its own, in the order the call gives them. Python's
//!   console prints no fields: these carry what Python's text or traceback carries there;
//! - `critical = true` is the level, `CRITICAL` (Python's `logger.critical`; tracing has no such level);
//! - a `log` record bridged into tracing (rustls, rdkafka) is named by its own logger and line
//!   (`log.target`, `log.line`); its `log.module_path` and `log.file` have no place in the format.
//!
//! The lines after the first never match the first-line pattern, as a traceback's don't. The logger
//! is this crate's module path with dots (`struct_monitor_evaluator.check_loop`) and the line is the
//! Rust source line: neither can be the Python module's and line number.

use std::fmt::Write as _;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

/// `%(levelname)-8s`.
pub fn level_name(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "ERROR   ",
        Level::WARN => "WARNING ",
        Level::INFO => "INFO    ",
        Level::DEBUG | Level::TRACE => "DEBUG   ",
    }
}

/// What one event prints: its message, its exception, its level marker, a bridged record's logger,
/// and every other field.
#[derive(Default)]
struct Message {
    message: String,
    exception: Option<String>,
    /// `critical = true`: the line is Python's `logger.critical` (tracing has no such level).
    critical: bool,
    /// A bridged `log` record's own logger and line.
    log_target: Option<String>,
    log_line: Option<u32>,
    /// Every other field as `name: value`, in the order the call gives them.
    fields: Vec<String>,
}

impl Message {
    /// A field other than the message, as text. Every kind of value reaches here: numbers, errors
    /// and `%`/`?` values through `record_debug`, strings through `record_str`.
    fn field(&mut self, field: &Field, value: String) {
        match field.name() {
            "message" => self.message.push_str(&value),
            "exception.message" => self.exception = Some(value),
            "log.target" => self.log_target = Some(value),
            "log.line" => self.log_line = value.parse().ok(),
            "log.module_path" | "log.file" => {}
            name => self.fields.push(format!("{name}: {value}")),
        }
    }
}

impl Visit for Message {
    fn record_bool(&mut self, field: &Field, value: bool) {
        if field.name() == "critical" {
            self.critical = value;
        } else {
            self.field(field, value.to_string());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.field(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.field(field, format!("{value:?}"));
        }
    }
}

/// The Python console line for one event.
pub struct Console;

impl<S, N> FormatEvent<S, N> for Console
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let mut message = Message::default();
        event.record(&mut message);
        let metadata = event.metadata();
        let level = if message.critical {
            "CRITICAL"
        } else {
            level_name(metadata.level())
        };
        let (target, line) = match &message.log_target {
            Some(target) => (target.as_str(), message.log_line),
            None => (metadata.target(), metadata.line()),
        };
        writeln!(
            writer,
            "{}",
            named_line(chrono::Local::now(), level, target, line, &message.message)
        )?;
        if let Some(exception) = &message.exception {
            writeln!(writer, "{exception}")?;
        }
        for field in &message.fields {
            writeln!(writer, "{field}")?;
        }
        Ok(())
    }
}

/// `[2026-12-01 06:11:25] INFO     [struct_monitor_evaluator.check_loop:123] <message>`.
pub fn line<Tz: chrono::TimeZone>(
    at: chrono::DateTime<Tz>,
    level: &Level,
    target: &str,
    line: Option<u32>,
    message: &str,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    named_line(at, level_name(level), target, line, message)
}

/// The same line with the level's padded name given (`CRITICAL` included).
pub fn named_line<Tz: chrono::TimeZone>(
    at: chrono::DateTime<Tz>,
    level: &str,
    target: &str,
    line: Option<u32>,
    message: &str,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    format!(
        "[{}] {:<8} [{}:{}] {}",
        at.format("%Y-%m-%d %H:%M:%S"),
        level.trim_end(),
        target.replace("::", "."),
        line.unwrap_or(0),
        message
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn a_line_reads_as_the_python_console_line_the_drill_parses() {
        let at = chrono::Utc
            .with_ymd_and_hms(2026, 12, 1, 6, 11, 25)
            .single()
            .unwrap();
        let text = line(
            at,
            &Level::WARN,
            "struct_monitor_evaluator::check_runner",
            Some(42),
            "monitor_evaluator.lease_expired context=t_a monitor_id=m_1 due_at=2026-12-01T06:10:00+00:00 attempts=2: its \
             previous check's lease ran out unfinished; checking it now",
        );
        assert!(text.starts_with(
            "[2026-12-01 06:11:25] WARNING  [struct_monitor_evaluator.check_runner:42] monitor_evaluator.lease_expired \
             context=t_a"
        ));
        // Expected first-line pattern: `^\[(date time)\] (\w+)\s+\[([^\]]+)\] (.*)$`.
        let rest = text.strip_prefix("[2026-12-01 06:11:25] ").unwrap();
        let (level, rest) = rest.split_once(' ').unwrap();
        assert_eq!(level, "WARNING");
        let rest = rest.trim_start();
        assert!(rest.starts_with('['));
        let (logger, message) = rest[1..].split_once("] ").unwrap();
        assert_eq!(logger, "struct_monitor_evaluator.check_runner:42");
        assert!(message.starts_with("monitor_evaluator.lease_expired context=t_a monitor_id=m_1"));
        assert_eq!(level_name(&Level::INFO), "INFO    ");
        assert_eq!(level_name(&Level::ERROR), "ERROR   ");
    }

    #[derive(Clone, Default)]
    struct Buffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// What stdout shows of the lines `emit` logs, through this console.
    fn stdout_of(emit: impl FnOnce()) -> String {
        let buffer = Buffer::default();
        let writer = buffer.clone();
        let subscriber = tracing_subscriber::fmt()
            .event_format(Console)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, emit);
        let text = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        text
    }

    /// Python logs a refused start and a dead loop with `logger.critical`: the line says CRITICAL.
    #[test]
    fn a_critical_line_reads_critical_as_pythons() {
        let text = stdout_of(|| {
            tracing::error!(critical = true, "Monitor evaluator refused to start: x");
            tracing::error!("monitor_evaluator.check_failed context=t");
        });
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[0].contains("] CRITICAL [")
                && lines[0].ends_with("Monitor evaluator refused to start: x")
        );
        assert!(lines[1].contains("] ERROR    ["));
        assert_eq!(
            lines.len(),
            2,
            "`critical` is the level, not a line of its own"
        );
    }

    /// A check's line Python logs with a traceback (the rollup catalog's warning, through
    /// `join::CheckSignals`) keeps Python's text, and its exception follows alone, where the traceback's
    /// last line would be.
    #[test]
    fn a_check_line_logged_with_its_exception_prints_the_exception_where_a_traceback_ends() {
        use struct_monitors::Signals as _;
        let signals = crate::join::CheckSignals {
            signals: crate::signals::Signals::silent("replica-a"),
        };
        let warning = "Could not read rollup overflow records, coverage or dimension changes for context t1; its \
                       conditions read raw rows for 60 s";
        let exception =
            "DatabaseError: Received ClickHouse exception, code: 241, server response: …";
        let text = stdout_of(|| {
            signals.log_exception(struct_monitors::signals::Level::Warning, warning, exception)
        });
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(
            lines[0].contains("] WARNING  [struct_monitor_evaluator.join:")
                && lines[0].ends_with(&format!("] {warning}")),
            "{text}"
        );
        assert_eq!(lines[1], exception);
    }

    /// A line's fields reach stdout, whatever their kind. The message line
    /// stays Python's; `exception.message` follows alone, where Python's traceback ends; each other
    /// field follows as `name: value`. Over many values of every kind a field can be recorded as.
    #[test]
    fn every_field_of_every_kind_reaches_stdout() {
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut values: Vec<u64> = (0..200)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed
            })
            .collect();
        values.extend([0, 1, u64::MAX]);
        let text = stdout_of(|| {
            for (round, n) in values.iter().copied().enumerate() {
                let text = format!("text {n:x}: with spaces");
                let int = n as i64;
                let unsigned = n;
                let float = (n % 100_000) as f64 / 7.0;
                let flag = n % 2 == 0;
                let wide = i128::from(int) * 3;
                let uwide = u128::from(unsigned) * 5;
                let failure = std::io::Error::other(format!("io failed {n:x}"));
                let failure: &(dyn std::error::Error + 'static) = &failure;
                tracing::warn!(
                    exception.message = %failure,
                    text = text.as_str(),
                    owned = text.clone(),
                    display = %text,
                    debug = ?text,
                    int,
                    unsigned,
                    float,
                    flag,
                    wide,
                    uwide,
                    error = failure,
                    dotted.name.field = int,
                    "monitor_evaluator.round n={}",
                    round
                );
            }
        });
        let lines: Vec<&str> = text.lines().collect();
        let blocks: Vec<&[&str]> = lines.chunks(14).collect();
        assert_eq!(blocks.len(), values.len(), "{text}");
        for ((round, n), block) in values.iter().copied().enumerate().zip(blocks) {
            let text = format!("text {n:x}: with spaces");
            let int = n as i64;
            let float = (n % 100_000) as f64 / 7.0;
            assert!(block[0].ends_with(&format!("] monitor_evaluator.round n={round}")));
            assert!(block[0].contains("] WARNING  [struct_monitor_evaluator.console.tests:"));
            let expected = vec![
                format!("io failed {n:x}"),
                format!("text: {text}"),
                format!("owned: {text}"),
                format!("display: {text}"),
                format!("debug: {text:?}"),
                format!("int: {int}"),
                format!("unsigned: {n}"),
                format!("float: {float:?}"),
                format!("flag: {}", n % 2 == 0),
                format!("wide: {}", i128::from(int) * 3),
                format!("uwide: {}", u128::from(n) * 5),
                format!("error: io failed {n:x}"),
                format!("dotted.name.field: {int}"),
            ];
            assert_eq!(block[1..], expected[..], "round {round}");
        }
    }

    /// A `log` record bridged into tracing (rustls, rdkafka) names its own logger and line in fields
    /// (`log.target`, `log.line`): the console prints them where Python prints its logger and line,
    /// not as lines of their own.
    #[test]
    fn a_bridged_log_record_is_named_by_its_own_logger() {
        let text = stdout_of(|| {
            tracing::warn!(
                log.target = "rustls::conn",
                log.module_path = "rustls::conn",
                log.file = "src/conn.rs",
                log.line = 42u64,
                "Sending fatal alert BadCertificate"
            );
        });
        assert!(
            text.ends_with("] WARNING  [rustls.conn:42] Sending fatal alert BadCertificate\n"),
            "{text}"
        );
        assert_eq!(text.lines().count(), 1);
    }

    /// Every field name logged by the engine or the evaluator that runs it must be rendered.
    /// The `tracing::` macro calls of every source file are scanned for their fields, and an event
    /// carrying each name is given to the console, which must print its value.
    #[test]
    fn every_field_a_log_call_in_src_carries_is_rendered() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let scanned = scan::log_fields(root, &["src", "../struct-evaluator/src"]);
        assert!(
            scanned.imports.is_empty(),
            "call tracing's macros by path, so the scan sees them: {:?}",
            scanned.imports
        );
        assert!(scanned.calls > 50, "the scan read {} calls", scanned.calls);
        for known in [
            "exception.message",
            "critical",
            "microsoft.custom_event.name",
            "evaluation_context",
        ] {
            assert!(
                scanned.fields.contains_key(known),
                "the scan finds `{known}`: {:?}",
                scanned.fields.keys()
            );
        }
        let value = "the field's value";
        let mut dropped = Vec::new();
        for (name, sites) in &scanned.fields {
            let text = stdout_of(|| scan::emit_one_field(name, value));
            let first = text.lines().next().unwrap_or_default();
            let shown = match name.as_str() {
                "critical" => first.contains("] CRITICAL ["),
                "exception.message" => text.lines().nth(1) == Some(value),
                _ => text.lines().any(|line| line == format!("{name}: {value}")),
            };
            if !shown || !first.ends_with("] monitor_evaluator.scanned") {
                dropped.push(format!("{name} (at {}): {text:?}", sites.join(", ")));
            }
        }
        assert!(
            dropped.is_empty(),
            "fields the console drops:\n{}",
            dropped.join("\n")
        );
    }

    /// The scan of the source trees for the fields their log calls carry, and an event that carries one.
    mod scan {
        use std::collections::BTreeMap;
        use std::path::Path;
        use std::sync::OnceLock;

        #[derive(Clone, Debug, PartialEq)]
        enum Token {
            Ident(String),
            Punct(char),
            /// A string literal's text (escapes left as written).
            Str(String),
            /// A number, a char or a lifetime: never part of a field's name.
            Other,
        }

        /// What the scan found.
        #[derive(Debug, Default)]
        pub struct Scanned {
            /// Each field name, with the `file:line`s of the calls that carry it.
            pub fields: BTreeMap<String, Vec<String>>,
            /// How many `tracing::` event macro calls were read.
            pub calls: usize,
            /// `use tracing::…` lines that import an event macro (called unqualified, the scan would
            /// miss them).
            pub imports: Vec<String>,
        }

        const MACROS: [&str; 6] = ["trace", "debug", "info", "warn", "error", "event"];

        /// Every `.rs` file under each of `trees` (folders of `root`, which each call's `file:line` is
        /// relative to), scanned.
        pub fn log_fields(root: &Path, trees: &[&str]) -> Scanned {
            let mut scanned = Scanned::default();
            let mut dirs: Vec<_> = trees.iter().map(|tree| root.join(tree)).collect();
            while let Some(next) = dirs.pop() {
                for entry in std::fs::read_dir(&next).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        dirs.push(path);
                    } else if path.extension().is_some_and(|ext| ext == "rs")
                        // The console's own tests feed it every kind of field on purpose, the log
                        // bridge's included.
                        && !path.ends_with("console.rs")
                    {
                        let source = std::fs::read_to_string(&path).unwrap();
                        let file = path
                            .strip_prefix(root)
                            .unwrap_or(&path)
                            .display()
                            .to_string();
                        scan_file(&file, &source, &mut scanned);
                    }
                }
            }
            scanned
        }

        fn scan_file(file: &str, source: &str, scanned: &mut Scanned) {
            let tokens = tokens(source);
            let at = |i: usize| tokens.get(i).map(|(token, _)| token);
            for i in 0..tokens.len() {
                let ident =
                    |offset: usize, text: &str| at(i + offset) == Some(&Token::Ident(text.into()));
                let punct = |offset: usize, c: char| at(i + offset) == Some(&Token::Punct(c));
                if ident(0, "use") && ident(1, "tracing") && punct(2, ':') && punct(3, ':') {
                    let imported = tokens[i..]
                        .iter()
                        .take_while(|(token, _)| *token != Token::Punct(';'))
                        .any(|(token, _)| matches!(token, Token::Ident(name) if MACROS.contains(&name.as_str())));
                    if imported {
                        scanned.imports.push(format!("{file}:{}", tokens[i].1));
                    }
                }
                let Some(Token::Ident(name)) = at(i + 3) else {
                    continue;
                };
                if !(ident(0, "tracing")
                    && punct(1, ':')
                    && punct(2, ':')
                    && MACROS.contains(&name.as_str())
                    && punct(4, '!'))
                {
                    continue;
                }
                let Some(arguments) = group(&tokens, i + 5) else {
                    continue;
                };
                scanned.calls += 1;
                let site = format!("{file}:{}", tokens[i].1);
                for field in fields_of(name == "event", &arguments) {
                    scanned.fields.entry(field).or_default().push(site.clone());
                }
            }
        }

        /// The arguments of the bracketed group opening at `start`, split at its top-level commas.
        fn group(tokens: &[(Token, usize)], start: usize) -> Option<Vec<Vec<Token>>> {
            if !matches!(tokens.get(start), Some((Token::Punct('(' | '[' | '{'), _))) {
                return None;
            }
            let mut depth = 0usize;
            let mut arguments = vec![Vec::new()];
            for (token, _) in &tokens[start..] {
                match token {
                    Token::Punct('(' | '[' | '{') => {
                        depth += 1;
                        if depth == 1 {
                            continue;
                        }
                    }
                    Token::Punct(')' | ']' | '}') => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(arguments);
                        }
                    }
                    Token::Punct(',') if depth == 1 => {
                        arguments.push(Vec::new());
                        continue;
                    }
                    _ => {}
                }
                if let Some(argument) = arguments.last_mut() {
                    argument.push(token.clone());
                }
            }
            None
        }

        /// A name of dotted identifiers at the start of `tokens`, and what follows it.
        fn dotted(tokens: &[Token]) -> Option<(String, &[Token])> {
            let Some(Token::Ident(first)) = tokens.first() else {
                return None;
            };
            let mut name = first.clone();
            let mut rest = &tokens[1..];
            while let [Token::Punct('.'), Token::Ident(next), tail @ ..] = rest {
                name.push('.');
                name.push_str(next);
                rest = tail;
            }
            Some((name, rest))
        }

        /// The field names a call's arguments carry, before its format string: `name = value`,
        /// `"name" = value`, `%name`, `?name` and the shorthand `name`, after the `target:`, `parent:`
        /// and `name:` settings and, for `event!`, the level.
        fn fields_of(event: bool, arguments: &[Vec<Token>]) -> Vec<String> {
            let mut arguments = arguments
                .iter()
                .filter(|argument| !argument.is_empty())
                .peekable();
            while let Some([Token::Ident(_), Token::Punct(':'), next, ..]) =
                arguments.peek().map(|argument| argument.as_slice())
            {
                if *next == Token::Punct(':') {
                    break;
                }
                arguments.next();
            }
            if event {
                arguments.next();
            }
            let mut names = Vec::new();
            for argument in arguments {
                match argument.as_slice() {
                    [Token::Str(name), Token::Punct('='), ..] => names.push(name.clone()),
                    [Token::Str(_), ..] => break,
                    [Token::Punct('%' | '?'), rest @ ..] => match dotted(rest) {
                        Some((name, [])) => names.push(name),
                        _ => break,
                    },
                    tokens => match dotted(tokens) {
                        Some((name, [])) => names.push(name),
                        Some((name, [Token::Punct('='), rest @ ..]))
                            if rest.first() != Some(&Token::Punct('=')) =>
                        {
                            names.push(name)
                        }
                        _ => break,
                    },
                }
            }
            names
        }

        /// Rust source as tokens with their lines, comments dropped and literals whole.
        fn tokens(source: &str) -> Vec<(Token, usize)> {
            let chars: Vec<char> = source.chars().collect();
            let at = |i: usize| chars.get(i).copied();
            let mut tokens = Vec::new();
            let (mut i, mut line) = (0usize, 1usize);
            // A string literal's text from `start` (after its quote) to its closing quote followed by
            // `hashes` `#`s; where it ends and how many lines it spans.
            let literal = |start: usize, hashes: usize, raw: bool| -> (String, usize, usize) {
                let (mut j, mut lines) = (start, 0);
                while j < chars.len() {
                    match chars[j] {
                        '\\' if !raw => j += 2,
                        '"' if (1..=hashes).all(|k| at(j + k) == Some('#')) => {
                            let text: String = chars[start..j].iter().collect();
                            lines += text.matches('\n').count();
                            return (text, j + 1 + hashes, lines);
                        }
                        _ => j += 1,
                    }
                }
                (chars[start..].iter().collect(), chars.len(), lines)
            };
            while let Some(c) = at(i) {
                let start_line = line;
                match c {
                    '\n' => {
                        line += 1;
                        i += 1;
                    }
                    c if c.is_whitespace() => i += 1,
                    '/' if at(i + 1) == Some('/') => {
                        while at(i).is_some_and(|c| c != '\n') {
                            i += 1;
                        }
                    }
                    '/' if at(i + 1) == Some('*') => {
                        let mut depth = 0usize;
                        while let Some(c) = at(i) {
                            if c == '/' && at(i + 1) == Some('*') {
                                depth += 1;
                                i += 2;
                            } else if c == '*' && at(i + 1) == Some('/') {
                                depth -= 1;
                                i += 2;
                                if depth == 0 {
                                    break;
                                }
                            } else {
                                line += usize::from(c == '\n');
                                i += 1;
                            }
                        }
                    }
                    '"' => {
                        let (text, end, lines) = literal(i + 1, 0, false);
                        tokens.push((Token::Str(text), start_line));
                        (i, line) = (end, line + lines);
                    }
                    '\'' => {
                        if at(i + 1) == Some('\\') {
                            // An escaped char: up to its closing quote.
                            i += 2;
                            while at(i).is_some_and(|c| c != '\'') {
                                i += 1;
                            }
                            i += 1;
                        } else if at(i + 2) == Some('\'') {
                            i += 3; // a char
                        } else {
                            i += 1; // a lifetime or a label: its name follows as an identifier
                            while at(i).is_some_and(|c| c.is_alphanumeric() || c == '_') {
                                i += 1;
                            }
                        }
                        tokens.push((Token::Other, start_line));
                    }
                    c if c.is_alphabetic() || c == '_' => {
                        let begin = i;
                        while at(i).is_some_and(|c| c.is_alphanumeric() || c == '_') {
                            i += 1;
                        }
                        let word: String = chars[begin..i].iter().collect();
                        let prefix = matches!(word.as_str(), "r" | "b" | "br" | "c" | "cr");
                        let raw = word.contains('r');
                        let hashes = (0..).take_while(|k| raw && at(i + k) == Some('#')).count();
                        if prefix && at(i + hashes) == Some('"') {
                            let (text, end, lines) = literal(i + hashes + 1, hashes, raw);
                            tokens.push((Token::Str(text), start_line));
                            (i, line) = (end, line + lines);
                        } else if word == "b" && at(i) == Some('\'') {
                            continue; // a byte char: read as a char next
                        } else if word == "r" && hashes == 1 {
                            i += 1; // a raw identifier: its name follows
                        } else {
                            tokens.push((Token::Ident(word), start_line));
                        }
                    }
                    c if c.is_ascii_digit() => {
                        while at(i).is_some_and(|c| {
                            c.is_alphanumeric()
                                || c == '_'
                                || (c == '.' && at(i + 1).is_some_and(|d| d.is_ascii_digit()))
                        }) {
                            i += 1;
                        }
                        tokens.push((Token::Other, start_line));
                    }
                    c => {
                        tokens.push((Token::Punct(c), start_line));
                        i += 1;
                    }
                }
            }
            tokens
        }

        /// A callsite made at run time, for an event whose field names come from the scan.
        struct RuntimeCallsite(OnceLock<tracing::Metadata<'static>>);

        impl tracing::callsite::Callsite for RuntimeCallsite {
            fn set_interest(&self, _: tracing::subscriber::Interest) {}

            fn metadata(&self) -> &tracing::Metadata<'_> {
                self.0.get().expect("set before the callsite is used")
            }
        }

        /// Log `monitor_evaluator.scanned` at WARNING carrying one field, `name`, set to `value`
        /// (`true` for `critical`, the console's level marker), as a call carrying it would.
        pub fn emit_one_field(name: &str, value: &str) {
            let name: &'static str = Box::leak(name.to_string().into_boxed_str());
            let names: &'static [&'static str] =
                Box::leak(vec!["message", name].into_boxed_slice());
            let callsite: &'static RuntimeCallsite =
                Box::leak(Box::new(RuntimeCallsite(OnceLock::new())));
            let metadata = tracing::Metadata::new(
                "event",
                "struct_monitor_evaluator::console",
                tracing::Level::WARN,
                Some(file!()),
                Some(line!()),
                Some(module_path!()),
                tracing::field::FieldSet::new(names, tracing::callsite::Identifier(callsite)),
                tracing::metadata::Kind::EVENT,
            );
            let _ = callsite.0.set(metadata);
            let metadata: &'static tracing::Metadata<'static> = callsite.0.get().unwrap();
            let fields = metadata.fields();
            let (message, field) = (
                fields.field("message").unwrap(),
                fields.field(name).unwrap(),
            );
            let text = "monitor_evaluator.scanned";
            let on = true;
            let value: &dyn tracing::Value = if name == "critical" { &on } else { &value };
            let values = [
                (&message, Some(&text as &dyn tracing::Value)),
                (&field, Some(value)),
            ];
            tracing::Event::dispatch(metadata, &fields.value_set(&values));
        }
    }
}

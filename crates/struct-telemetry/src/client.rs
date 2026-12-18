//! ClickHouse over its HTTP interface: one statement per request, the SQL in the body, settings
//! as URL parameters. Large arrays travel in the body as request-local external data.
//!
//! An error's text says what failed and never what the request asked for: the URL, which carries
//! a statement's bound values (`param_<name>`), the statement, and the rows of the answer are left
//! out of it, so a log line that holds it holds none of them. ClickHouse's own message, which can
//! quote the statement, is kept apart ([`Error::Server`]).
//!
//! Over `https://`, ClickHouse's certificate is checked against the public certificate authorities
//! built into the client, and against [`Authorities`] given to [`ClickHouse::trusting`].

mod arrays;

use std::fmt;
use std::time::Duration;

use serde::de::value::{
    MapAccessDeserializer, MapDeserializer, SeqDeserializer, StrDeserializer, StringDeserializer,
};
use serde::de::{self, DeserializeOwned, IntoDeserializer, Visitor};
use serde_json::Value;

use crate::authorities::Authorities;

/// Sent with every request: ClickHouse answers only once the statement has finished, so an
/// error is never reported after a success status.
const ALWAYS: [(&str, &str); 1] = [("wait_end_of_query", "1")];

/// Where and as whom to connect.
#[derive(Clone)]
pub struct Connection {
    /// The HTTP endpoint, such as `http://localhost:8123` or `https://host:8443`.
    pub endpoint: String,
    pub user: String,
    pub password: String,
    /// How long one statement may take, its answer included.
    pub timeout: Duration,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("endpoint", &self.endpoint)
            .field("user", &self.user)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// What went wrong with one request. Its text ([`fmt::Display`], and [`fmt::Debug`]) holds neither
/// the request's URL, its statement nor a row of the answer.
pub enum Error {
    /// The request didn't get an answer: the server couldn't be reached, or it timed out. What
    /// failed, without the URL.
    Transport(String),
    /// ClickHouse refused the statement.
    Server {
        /// ClickHouse's error code, such as 57 for a table that already exists.
        code: Option<u32>,
        /// ClickHouse's name for the error, such as `TABLE_ALREADY_EXISTS` ([`exception_name`]),
        /// read from the whole answer before `message` was cut to its length.
        name: Option<String>,
        /// The answer's HTTP status.
        status: u16,
        /// ClickHouse's message, at most 2,000 characters. It can quote the statement and the
        /// values sent with it: the error's text leaves it out, and only an answer that must
        /// carry ClickHouse's words should.
        message: String,
    },
    /// The answer wasn't what the statement should return: which row and column, and what the
    /// column should have held, never the values.
    Decode(String),
}

impl Error {
    /// ClickHouse's error code, when ClickHouse refused the statement.
    pub fn code(&self) -> Option<u32> {
        match self {
            Error::Server { code, .. } => *code,
            _ => None,
        }
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Transport(message) => f.debug_tuple("Transport").field(message).finish(),
            Error::Server {
                code, name, status, ..
            } => f
                .debug_struct("Server")
                .field("code", code)
                .field("name", name)
                .field("status", status)
                .finish_non_exhaustive(),
            Error::Decode(message) => f.debug_tuple("Decode").field(message).finish(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Transport(message) => write!(f, "ClickHouse could not be reached: {message}"),
            Error::Server {
                code: Some(code),
                name,
                ..
            } => {
                write!(f, "ClickHouse refused the statement: code {code}")?;
                match name {
                    Some(name) => write!(f, " ({name})"),
                    None => Ok(()),
                }
            }
            Error::Server {
                code: None, status, ..
            } => write!(
                f,
                "ClickHouse refused the statement: HTTP {status}, with no error code"
            ),
            Error::Decode(message) => write!(f, "ClickHouse's answer could not be read: {message}"),
        }
    }
}

impl std::error::Error for Error {}

/// A request that got no answer ([`ClickHouse::probe`]), told with each of its causes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unanswered {
    /// What failed, then each of its causes, without the URL: such as `error sending request:
    /// client error (Connect): invalid peer certificate: UnknownIssuer`.
    pub causes: String,
    /// Whether this client refused ClickHouse's TLS certificate: signed by an authority it doesn't
    /// trust, made out for another name, or out of date. Asking again gets the same refusal.
    pub certificate_refused: bool,
}

impl fmt::Display for Unanswered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.causes)
    }
}

/// Why [`ClickHouse::probe`] got no answer it could use.
#[derive(Debug)]
pub enum ProbeError {
    /// No answer came.
    Unanswered(Unanswered),
    /// ClickHouse answered with an error, or with an answer that can't be read.
    Answered(Error),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProbeError::Unanswered(unanswered) => {
                write!(f, "ClickHouse could not be reached: {unanswered}")
            }
            ProbeError::Answered(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ProbeError {}

/// Why one request failed, before it is told as an [`Error`].
enum Failure {
    /// No answer came.
    Unanswered(reqwest::Error),
    /// ClickHouse answered, with an error or an answer that can't be read.
    Answered(Error),
}

/// What ClickHouse said one statement read: its `X-ClickHouse-Summary` response header, which with
/// `wait_end_of_query` comes once the statement has finished, so its counts are final. `elapsed_ns`
/// is the server's own time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    pub read_rows: u64,
    pub read_bytes: u64,
    pub elapsed_ns: u64,
}

impl Summary {
    /// The header's JSON object, whose counts ClickHouse writes as strings of digits. `None` without
    /// `read_rows` and `read_bytes` that read as counts; `elapsed_ns` counts as 0 when it is missing.
    pub fn parse(header: &str) -> Option<Summary> {
        let value: serde_json::Value = serde_json::from_str(header).ok()?;
        let object = value.as_object()?;
        let count = |name: &str| -> Option<u64> {
            match object.get(name)? {
                serde_json::Value::String(text) => text.trim().parse().ok(),
                serde_json::Value::Number(number) => number.as_u64(),
                _ => None,
            }
        };
        Some(Summary {
            read_rows: count("read_rows")?,
            read_bytes: count("read_bytes")?,
            elapsed_ns: match object.get("elapsed_ns") {
                None => 0,
                Some(_) => count("elapsed_ns")?,
            },
        })
    }
}

/// ClickHouse error codes the runner acts on.
pub mod codes {
    pub const UNKNOWN_TABLE: u32 = 60;
    pub const TABLE_ALREADY_EXISTS: u32 = 57;
}

/// A ClickHouse server. Cloning it shares its connections.
#[derive(Clone, Debug)]
pub struct ClickHouse {
    http: reqwest::Client,
    connection: Connection,
}

impl ClickHouse {
    pub fn new(connection: Connection) -> Result<ClickHouse, Error> {
        let http = http_client(connection.timeout, &Authorities::default())?;
        let mut connection = connection;
        connection.endpoint = connection.endpoint.trim_end_matches('/').to_string();
        Ok(ClickHouse { http, connection })
    }

    /// This client, its TLS trusting `authorities` as well as the public certificate authorities
    /// built in: for a ClickHouse whose certificate a private authority signed. Its connections are
    /// made afresh; a clone taken before keeps the old trust.
    pub fn trusting(mut self, authorities: &Authorities) -> Result<ClickHouse, Error> {
        self.http = http_client(self.connection.timeout, authorities)?;
        Ok(self)
    }

    /// Whether ClickHouse answers `SELECT 1`, as a start asks before anything else. A request that
    /// gets no answer is told with each of its causes, and says whether the certificate was
    /// refused, which waiting doesn't change. Every other call keeps reqwest's own words for it
    /// ([`Error::Transport`]), which answers and log lines quote.
    pub async fn probe(&self) -> Result<(), ProbeError> {
        match self.request("SELECT 1", &[]).await {
            Ok(_) => Ok(()),
            Err(Failure::Unanswered(error)) => Err(ProbeError::Unanswered(unanswered(error))),
            Err(Failure::Answered(error)) => Err(ProbeError::Answered(error)),
        }
    }

    /// Run a statement that returns no rows.
    pub async fn execute(&self, sql: &str, settings: &[(&str, &str)]) -> Result<(), Error> {
        self.send(sql, settings).await.map(|_| ())
    }

    /// Run a query and read its rows (`FORMAT JSONEachRow` is added).
    pub async fn rows<T: DeserializeOwned>(
        &self,
        sql: &str,
        settings: &[(&str, &str)],
    ) -> Result<Vec<T>, Error> {
        let (sql, all) = rows_request(sql, settings);
        let body = self.send(&sql, &all).await?;
        body.lines()
            .filter(|line| !line.trim().is_empty())
            .enumerate()
            .map(|(index, line)| row(index + 1, line))
            .collect()
    }

    /// Run a query and return ClickHouse's answer as it is, in the format the statement names
    /// (`FORMAT ...` at its end) or ClickHouse's default.
    pub async fn text(&self, sql: &str, settings: &[(&str, &str)]) -> Result<String, Error> {
        self.send(sql, settings).await
    }

    /// [`ClickHouse::text`], with what ClickHouse said the statement read ([`Summary`]); `None` when
    /// the answer carried no summary that reads as one.
    pub async fn text_summarized(
        &self,
        sql: &str,
        settings: &[(&str, &str)],
    ) -> Result<(String, Option<Summary>), Error> {
        self.answer(sql, settings).await
    }

    /// The bytes of the statement [`ClickHouse::text`] and [`ClickHouse::text_summarized`] send
    /// for `sql` with `settings`, after large array parameters move into the request body: what
    /// ClickHouse's `max_query_size` counts. No request is made.
    pub fn text_bytes(sql: &str, settings: &[(&str, &str)]) -> usize {
        let mut query: Vec<(&str, &str)> = ALWAYS.to_vec();
        query.extend_from_slice(settings);
        arrays::statement_bytes(sql, &query)
    }

    /// [`ClickHouse::text_bytes`] for the statement [`ClickHouse::rows`] sends.
    pub fn rows_bytes(sql: &str, settings: &[(&str, &str)]) -> usize {
        let (sql, all) = rows_request(sql, settings);
        ClickHouse::text_bytes(&sql, &all)
    }

    async fn send(&self, sql: &str, settings: &[(&str, &str)]) -> Result<String, Error> {
        self.answer(sql, settings).await.map(|(body, _)| body)
    }

    async fn answer(
        &self,
        sql: &str,
        settings: &[(&str, &str)],
    ) -> Result<(String, Option<Summary>), Error> {
        self.request(sql, settings)
            .await
            .map_err(|failure| match failure {
                Failure::Unanswered(error) => transport(error),
                Failure::Answered(error) => error,
            })
    }

    async fn request(
        &self,
        sql: &str,
        settings: &[(&str, &str)],
    ) -> Result<(String, Option<Summary>), Failure> {
        let mut query: Vec<(&str, &str)> = ALWAYS.to_vec();
        query.extend_from_slice(settings);
        let request = self
            .http
            .post(format!("{}/", self.connection.endpoint))
            .basic_auth(&self.connection.user, Some(&self.connection.password));
        let response = arrays::post(request, sql, &query)
            .send()
            .await
            .map_err(Failure::Unanswered)?;
        let status = response.status();
        let header_code = response
            .headers()
            .get("x-clickhouse-exception-code")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u32>().ok());
        let summary = response
            .headers()
            .get("x-clickhouse-summary")
            .and_then(|value| value.to_str().ok())
            .and_then(Summary::parse);
        let body = response.text().await.map_err(Failure::Unanswered)?;
        if status.is_success() && header_code.is_none() {
            return Ok((body, summary));
        }
        // The name is read from the whole answer, where ClickHouse ends it: a message cut short
        // could end inside what it quotes.
        let name = exception_name(&body).map(str::to_owned);
        let message = body.trim().chars().take(2_000).collect::<String>();
        Err(Failure::Answered(Error::Server {
            code: header_code.or_else(|| code_in(&message)),
            name,
            status: status.as_u16(),
            message: if message.is_empty() {
                format!("HTTP {status}")
            } else {
                message
            },
        }))
    }
}

/// What [`ClickHouse::rows`] sends for `sql` with `settings`: the statement, its rows asked for as
/// JSON lines, and its settings, integers of 64 bits written as numbers.
fn rows_request<'a>(
    sql: &str,
    settings: &[(&'a str, &'a str)],
) -> (String, Vec<(&'a str, &'a str)>) {
    let mut all = vec![("output_format_json_quote_64bit_integers", "0")];
    all.extend_from_slice(settings);
    (format!("{sql}\nFORMAT JSONEachRow"), all)
}

/// The HTTP client: each statement answered within `timeout`, its TLS trusting `authorities` as
/// well as the public certificate authorities built in.
fn http_client(timeout: Duration, authorities: &Authorities) -> Result<reqwest::Client, Error> {
    authorities
        .added_to(reqwest::Client::builder())
        .timeout(timeout)
        // Under ClickHouse's keep-alive timeout (10 s by default), so no request is sent on a
        // connection the server has closed.
        .pool_idle_timeout(Duration::from_secs(5))
        .build()
        .map_err(transport)
}

/// A request that got no answer, without its URL: the URL carries the statement's bound values.
fn transport(error: reqwest::Error) -> Error {
    Error::Transport(error.without_url().to_string())
}

/// A request that got no answer, told with each of its causes and without its URL.
fn unanswered(error: reqwest::Error) -> Unanswered {
    use std::error::Error as _;
    let certificate_refused = refused_certificate(&error);
    let error = error.without_url();
    let mut causes = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        // A cause whose text the one before it already ends with adds nothing.
        if !causes.ends_with(&text) {
            causes.push_str(": ");
            causes.push_str(&text);
        }
        source = cause.source();
    }
    Unanswered {
        causes,
        certificate_refused,
    }
}

/// How rustls starts its text for a certificate it refused (its `Error::InvalidCertificate`). Its
/// errors reach the client inside an `io::Error` of kind `InvalidData` (tokio-rustls's), which the
/// TLS connector wraps in another `io::Error` (hyper-rustls's). This crate does not name rustls's
/// types; the tests against a real handshake (`tests/tls.rs`) hold this true.
const REFUSED_CERTIFICATE: &str = "invalid peer certificate";

/// Whether the TLS handshake failed because this client refused the server's certificate.
fn refused_certificate(error: &reqwest::Error) -> bool {
    use std::error::Error as _;
    let mut source = error.source();
    while let Some(cause) = source {
        // An `io::Error`'s own causes skip the error it wraps, so the wrapped ones are read here.
        let mut io = cause.downcast_ref::<std::io::Error>();
        while let Some(error) = io {
            if error.kind() == std::io::ErrorKind::InvalidData
                && error.to_string().starts_with(REFUSED_CERTIFICATE)
            {
                return true;
            }
            io = error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<std::io::Error>());
        }
        source = cause.source();
    }
    false
}

/// The code in a ClickHouse error message: `Code: 57. DB::Exception: ...`.
fn code_in(message: &str) -> Option<u32> {
    let rest = message.split("Code: ").nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// ClickHouse's name for the error its message ends with, such as `UNKNOWN_TABLE` in
/// `Code: 60. DB::Exception: Unknown table ... (UNKNOWN_TABLE) (version 26.6.8.7 (official build))`.
/// What follows the name, the server's version or a client's `(for url ...)`, is passed over;
/// nothing else is taken from the message.
pub fn exception_name(message: &str) -> Option<&str> {
    let mut text = message.trim_end();
    loop {
        let open = enclosing_open(text)?;
        let inner = &text[open + 1..text.len() - 1];
        if inner.starts_with("version ") || inner.starts_with("for url ") {
            text = text[..open].trim_end();
            continue;
        }
        let named = !inner.is_empty()
            && inner.len() <= 64
            && inner.starts_with(|c: char| c.is_ascii_uppercase())
            && inner
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        return named.then_some(inner);
    }
}

/// Where the parenthesis that closes at the end of `text` opens, when `text` ends with one.
fn enclosing_open(text: &str) -> Option<usize> {
    if !text.ends_with(')') {
        return None;
    }
    let mut depth = 0usize;
    for (at, c) in text.char_indices().rev() {
        match c {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// Row `number` of a `JSONEachRow` answer, read as `T`. A row that can't be read is named by its
/// number, the column and what the column should have held: the values are left out, since they
/// can be what the request asked for.
fn row<T: DeserializeOwned>(number: usize, line: &str) -> Result<T, Error> {
    let Entries(columns) = serde_json::from_str(line)
        .map_err(|_| Error::Decode(format!("row {number} is not a JSON object")))?;
    T::deserialize(Columns(columns))
        .map_err(|unread| Error::Decode(format!("row {number}: {unread}")))
}

/// A JSON object's entries in their order, a name that appears twice kept twice, so that a row
/// type refuses it as it refuses it in JSON.
struct Entries(Vec<(String, Value)>);

impl<'de> de::Deserialize<'de> for Entries {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Entries, D::Error> {
        struct Collect;

        impl<'de> Visitor<'de> for Collect {
            type Value = Entries;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Entries, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry::<String, Value>()? {
                    entries.push(entry);
                }
                Ok(Entries(entries))
            }
        }

        deserializer.deserialize_map(Collect)
    }
}

/// Why a column could not be read: the column, and what it should have held. Built only from
/// the names of columns and of types, so it never holds a value.
#[derive(Debug)]
struct Unread {
    column: Option<String>,
    problem: String,
}

impl Unread {
    fn problem(problem: impl Into<String>) -> Unread {
        Unread {
            column: None,
            problem: problem.into(),
        }
    }

    fn of(column: &str, problem: &str) -> Unread {
        Unread {
            column: Some(column.to_owned()),
            problem: problem.to_owned(),
        }
    }
}

impl fmt::Display for Unread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.column {
            Some(column) => write!(f, "the column {column} {}", self.problem),
            None => f.write_str(&self.problem),
        }
    }
}

impl std::error::Error for Unread {}

impl de::Error for Unread {
    // A message of a type's own can quote the value it refused: it is left out.
    fn custom<T: fmt::Display>(_message: T) -> Unread {
        Unread::problem("could not be read")
    }

    fn invalid_type(_value: de::Unexpected, expected: &dyn de::Expected) -> Unread {
        Unread::problem(format!("should hold {expected}"))
    }

    fn invalid_value(_value: de::Unexpected, expected: &dyn de::Expected) -> Unread {
        Unread::problem(format!("should hold {expected}"))
    }

    fn invalid_length(_length: usize, expected: &dyn de::Expected) -> Unread {
        Unread::problem(format!("should hold {expected}"))
    }

    fn unknown_variant(_variant: &str, expected: &'static [&'static str]) -> Unread {
        Unread::problem(format!("should hold one of {}", expected.join(", ")))
    }

    fn unknown_field(field: &str, _expected: &'static [&'static str]) -> Unread {
        Unread::of(field, "is not one the read expects")
    }

    fn missing_field(field: &'static str) -> Unread {
        Unread::of(field, "is missing")
    }

    fn duplicate_field(field: &'static str) -> Unread {
        Unread::of(field, "appears twice")
    }
}

/// A row's columns by name. A failure to read a column's value is given the column's name.
struct Columns(Vec<(String, Value)>);

impl<'de> de::Deserializer<'de> for Columns {
    type Error = Unread;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Unread> {
        visitor.visit_map(Named {
            columns: self.0.into_iter(),
            next: None,
        })
    }

    // A row read into `Option<T>` or a newtype is the row, as JSON reads it.
    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Unread> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Unread> {
        visitor.visit_newtype_struct(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
        unit unit_struct seq tuple tuple_struct map struct enum identifier ignored_any
    }
}

/// [`Columns`] read one at a time: the column whose value comes next is kept to name a failure.
struct Named {
    columns: std::vec::IntoIter<(String, Value)>,
    next: Option<(String, Value)>,
}

impl<'de> de::MapAccess<'de> for Named {
    type Error = Unread;

    fn next_key_seed<K: de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Unread> {
        let Some((column, value)) = self.columns.next() else {
            return Ok(None);
        };
        let name: StrDeserializer<'_, Unread> = column.as_str().into_deserializer();
        let key = seed.deserialize(name)?;
        self.next = Some((column, value));
        Ok(Some(key))
    }

    fn next_value_seed<V: de::DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Unread> {
        let (column, value) = self
            .next
            .take()
            .ok_or_else(|| Unread::problem("a value came without its column"))?;
        seed.deserialize(Cell(value)).map_err(|mut unread| {
            unread.column.get_or_insert(column);
            unread
        })
    }
}

/// One value of a row, read with [`Unread`] as its error, so that what refuses it can't quote it.
struct Cell(Value);

impl<'de> IntoDeserializer<'de, Unread> for Cell {
    type Deserializer = Cell;

    fn into_deserializer(self) -> Cell {
        self
    }
}

impl<'de> de::Deserializer<'de> for Cell {
    type Error = Unread;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Unread> {
        match self.0 {
            Value::Null => visitor.visit_unit(),
            Value::Bool(value) => visitor.visit_bool(value),
            Value::Number(number) => match (number.as_u64(), number.as_i64(), number.as_f64()) {
                (Some(value), _, _) => visitor.visit_u64(value),
                (None, Some(value), _) => visitor.visit_i64(value),
                (None, None, Some(value)) => visitor.visit_f64(value),
                (None, None, None) => Err(Unread::problem("holds a number out of range")),
            },
            Value::String(value) => visitor.visit_string(value),
            Value::Array(items) => {
                visitor.visit_seq(SeqDeserializer::new(items.into_iter().map(Cell)))
            }
            Value::Object(entries) => visitor.visit_map(MapDeserializer::new(
                entries.into_iter().map(|(key, value)| (key, Cell(value))),
            )),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Unread> {
        match self.0 {
            Value::Null => visitor.visit_none(),
            value => visitor.visit_some(Cell(value)),
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Unread> {
        visitor.visit_newtype_struct(self)
    }

    // As JSON writes an enum: a unit variant's name, or an object of one variant and its content.
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Unread> {
        match self.0 {
            Value::String(variant) => {
                let variant: StringDeserializer<Unread> = variant.into_deserializer();
                visitor.visit_enum(variant)
            }
            Value::Object(entries) => visitor.visit_enum(MapAccessDeserializer::new(
                MapDeserializer::new(entries.into_iter().map(|(key, value)| (key, Cell(value)))),
            )),
            other => de::Deserializer::deserialize_any(Cell(other), visitor),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
        unit unit_struct seq tuple tuple_struct map struct identifier ignored_any
    }
}

/// A string literal for ClickHouse SQL.
pub fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            _ => out.push(c),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_is_read_as_the_hosted_client_reads_it() {
        // ClickHouse's header: every count a string of digits.
        let header = r#"{"read_rows":"8192","read_bytes":"65536","written_rows":"0","written_bytes":"0","total_rows_to_read":"8192","result_rows":"1","result_bytes":"256","elapsed_ns":"1500000"}"#;
        assert_eq!(
            Summary::parse(header),
            Some(Summary {
                read_rows: 8192,
                read_bytes: 65536,
                elapsed_ns: 1_500_000
            })
        );
        // Without the server's time it counts as none; without the rows or bytes there is no summary.
        assert_eq!(
            Summary::parse(r#"{"read_rows":"1","read_bytes":"2"}"#),
            Some(Summary {
                read_rows: 1,
                read_bytes: 2,
                elapsed_ns: 0
            })
        );
        assert_eq!(Summary::parse(r#"{"read_rows":"1"}"#), None);
        assert_eq!(
            Summary::parse(r#"{"read_rows":"x","read_bytes":"2"}"#),
            None
        );
        assert_eq!(Summary::parse("not json"), None);
    }

    #[test]
    fn the_code_is_read_from_the_message() {
        let message = "Code: 57. DB::Exception: Table db.t already exists. (TABLE_ALREADY_EXISTS)";
        assert_eq!(code_in(message), Some(57));
        assert_eq!(code_in("HTTP 502 Bad Gateway"), None);
    }

    #[test]
    fn the_name_is_the_last_one_before_the_version_or_the_url() {
        let at = "Code: 60. DB::Exception: Unknown table expression identifier 'x' in scope \
                  SELECT a FROM x WHERE b = 'SECRET'. (UNKNOWN_TABLE)";
        assert_eq!(exception_name(at), Some("UNKNOWN_TABLE"));
        assert_eq!(
            exception_name(&format!("{at} (version 26.6.8.7 (official build))")),
            Some("UNKNOWN_TABLE")
        );
        assert_eq!(
            exception_name(&format!("{at} (for url http://127.0.0.1:8123)")),
            Some("UNKNOWN_TABLE")
        );
        // A message without a name gives none, even when the statement it quotes ends in capitals.
        assert_eq!(
            exception_name("Code: 62. DB::Exception: near (SECRET) x"),
            None
        );
        assert_eq!(
            exception_name("Code: 62. ... WHERE a IN (Mixed_Case)"),
            None
        );
        assert_eq!(exception_name("HTTP 502 Bad Gateway"), None);
        assert_eq!(exception_name(""), None);
    }

    #[test]
    fn a_refusal_s_text_holds_its_code_and_name_and_never_its_message() {
        let refused = Error::Server {
            code: Some(62),
            name: Some("SYNTAX_ERROR".into()),
            status: 400,
            message: "Code: 62. DB::Exception: Syntax error near 'SECRET'. (SYNTAX_ERROR)".into(),
        };
        assert_eq!(
            refused.to_string(),
            "ClickHouse refused the statement: code 62 (SYNTAX_ERROR)"
        );
        assert!(!format!("{refused:?}").contains("SECRET"));
        let uncoded = Error::Server {
            code: None,
            name: None,
            status: 502,
            message: "<html>SECRET</html>".into(),
        };
        assert_eq!(
            uncoded.to_string(),
            "ClickHouse refused the statement: HTTP 502, with no error code"
        );
        assert!(!format!("{uncoded:?}").contains("SECRET"));
    }

    #[derive(Debug, serde::Deserialize, PartialEq)]
    struct Counted {
        service: String,
        n: u64,
        since: Option<String>,
    }

    #[test]
    fn a_row_is_read_by_its_columns() {
        let read: Counted = row(1, r#"{"service":"checkout","n":3,"since":null}"#).unwrap();
        assert_eq!(
            read,
            Counted {
                service: "checkout".into(),
                n: 3,
                since: None
            }
        );
        let any: Value = row(1, r#"{"a":[1,-2,0.5],"b":{"c":"d"},"e":true}"#).unwrap();
        assert_eq!(
            any,
            serde_json::json!({"a": [1, -2, 0.5], "b": {"c": "d"}, "e": true})
        );
    }

    #[derive(Debug, serde::Deserialize, PartialEq)]
    struct Count(u64);

    #[derive(Debug, serde::Deserialize, PartialEq)]
    enum State {
        Ready,
        Held(String),
    }

    #[derive(Debug, serde::Deserialize, PartialEq)]
    struct Shaped {
        n: Count,
        state: State,
        held: State,
    }

    #[derive(Debug, serde::Deserialize, PartialEq)]
    struct Wrapped(Counted);

    #[test]
    fn a_row_reads_newtypes_enums_and_wrappers_as_json_does() {
        let line = r#"{"n":3,"state":"Ready","held":{"Held":"x"}}"#;
        let read: Shaped = row(1, line).unwrap();
        assert_eq!(read, serde_json::from_str::<Shaped>(line).unwrap());
        assert_eq!(
            read,
            Shaped {
                n: Count(3),
                state: State::Ready,
                held: State::Held("x".into())
            }
        );
        let counted = r#"{"service":"checkout","n":3,"since":null}"#;
        let some: Option<Counted> = row(1, counted).unwrap();
        assert_eq!(
            some,
            serde_json::from_str::<Option<Counted>>(counted).unwrap()
        );
        let wrapped: Wrapped = row(1, counted).unwrap();
        assert_eq!(wrapped, serde_json::from_str::<Wrapped>(counted).unwrap());
        assert_eq!(
            row::<Shaped>(2, r#"{"n":3,"state":"SECRET","held":"Ready"}"#)
                .unwrap_err()
                .to_string(),
            "ClickHouse's answer could not be read: row 2: the column state should hold one of \
             Ready, Held"
        );
    }

    #[test]
    fn a_column_written_twice_is_refused_as_json_refuses_it() {
        let line = r#"{"service":"SECRET","n":1,"n":2,"since":null}"#;
        assert!(serde_json::from_str::<Counted>(line).is_err());
        assert_eq!(
            row::<Counted>(1, line).unwrap_err().to_string(),
            "ClickHouse's answer could not be read: row 1: the column n appears twice"
        );
    }

    #[test]
    fn a_row_that_can_t_be_read_is_named_by_its_column_and_type_never_its_values() {
        let text = |line: &str| row::<Counted>(4, line).unwrap_err().to_string();
        assert_eq!(
            text(r#"{"service":"SECRET","n":"SECRET","since":null}"#),
            "ClickHouse's answer could not be read: row 4: the column n should hold u64"
        );
        assert_eq!(
            text(r#"{"service":"SECRET","n":-1,"since":null}"#),
            "ClickHouse's answer could not be read: row 4: the column n should hold u64"
        );
        assert_eq!(
            text(r#"{"service":"SECRET","since":"SECRET"}"#),
            "ClickHouse's answer could not be read: row 4: the column n is missing"
        );
        assert_eq!(
            text(r#"{"service":"SECRET","n":1,"since":["SECRET"]}"#),
            "ClickHouse's answer could not be read: row 4: the column since should hold a string"
        );
        assert_eq!(
            text(r#"{"service":"SECRET", n: 1}"#),
            "ClickHouse's answer could not be read: row 4 is not a JSON object"
        );
        assert_eq!(
            text(r#"["SECRET"]"#),
            "ClickHouse's answer could not be read: row 4 is not a JSON object"
        );
    }

    #[test]
    fn a_literal_escapes_quotes_and_backslashes() {
        assert_eq!(quote("plain"), "'plain'");
        assert_eq!(quote("it's"), r"'it\'s'");
        assert_eq!(quote(r"a\b"), r"'a\\b'");
    }

    #[test]
    fn the_password_is_never_printed() {
        let connection = Connection {
            endpoint: "http://localhost:8123".into(),
            user: "default".into(),
            password: "secret".into(),
            timeout: Duration::from_secs(1),
        };
        assert!(!format!("{connection:?}").contains("secret"));
    }
}

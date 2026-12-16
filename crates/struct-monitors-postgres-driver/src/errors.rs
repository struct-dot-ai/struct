//! [`StoreError::Database`] messages begin with the error class, followed by SQLSTATE and the
//! PostgreSQL message when available. [`driver_error_class`] uses the naming conventions of
//! SQLAlchemy 2.0.54 and psycopg 3.1.18. The PostgreSQL cases in `tests/errors.rs` exercise this
//! mapping.

use struct_monitors::store::{GuardError, StoreError};

/// A sqlx error fails the check. Another claim can retry the point after lease expiry.
pub(crate) fn db(error: sqlx::Error) -> StoreError {
    StoreError::Database(describe(&error))
}

/// Whether PostgreSQL cancelled the statement at the transaction's `statement_timeout` (`57014` with
/// its message; the same SQLSTATE also says a client asked for the cancel, which is a failure).
pub(crate) fn statement_timed_out(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Database(e) => {
            e.code().as_deref() == Some("57014") && e.message().contains("statement timeout")
        }
        _ => false,
    }
}

/// The write guard's own failures other than a busy lock or a moved switch.
pub(crate) fn guard_db(error: sqlx::Error) -> GuardError {
    GuardError::Database(describe(&error))
}

/// `"<class> (<SQLSTATE>): <message>"` for an error PostgreSQL raised, `"<class>: <sqlx's text>"`
/// for any other.
pub(crate) fn describe(error: &sqlx::Error) -> String {
    let class = error_class(error);
    match error {
        sqlx::Error::Database(e) => match e.code() {
            Some(code) => format!("{class} ({code}): {}", e.message()),
            None => format!("{class}: {}", e.message()),
        },
        other => format!("{class}: {other}"),
    }
}

/// Format a database error with its class and available server details. A dropped guard
/// connection uses the server's termination message or sqlx's connection error.
pub(crate) fn python_text(error: &sqlx::Error) -> String {
    let class = error_class(error);
    let message = match error {
        sqlx::Error::Database(e) => e.message().to_string(),
        other => other.to_string(),
    };
    format!("{class}: (psycopg.{class}) {message}")
}

/// Map SQLSTATE to the DB-API class
/// psycopg raises for the SQLSTATE (`psycopg.errors.get_base_exception`), which SQLAlchemy wraps in a
/// class of the same name; `OperationalError` for a connection lost, cut or closed (with or without
/// the server's `57P01`); `TimeoutError` when no pool connection came in time (SQLAlchemy's
/// `QueuePool` limit); `DataError` for a value that doesn't convert. The latest-outcome record's
/// savepoint logs it (`monitor.outcome_write_failed ... error=<class>`).
pub(crate) fn error_class(error: &sqlx::Error) -> String {
    match error {
        sqlx::Error::Database(e) => e
            .code()
            .map_or("DatabaseError", |code| psycopg_class(&code))
            .to_string(),
        sqlx::Error::PoolTimedOut => "TimeoutError".to_string(),
        sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::Protocol(_)
        | sqlx::Error::PoolClosed
        | sqlx::Error::WorkerCrashed => "OperationalError".to_string(),
        sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_) => "DataError".to_string(),
        sqlx::Error::Configuration(_)
        | sqlx::Error::ColumnNotFound(_)
        | sqlx::Error::ColumnIndexOutOfBounds { .. }
        | sqlx::Error::TypeNotFound { .. } => "ProgrammingError".to_string(),
        _ => "DatabaseError".to_string(),
    }
}

/// `MonitorStore::driver_error_class`: the class a store error's text leads with (every error this
/// store makes does), or `OperationalError`, a lost connection's, for one that doesn't.
pub fn driver_error_class(error: &StoreError) -> String {
    let StoreError::Database(text) = error else {
        return "OperationalError".to_string();
    };
    let lead = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default();
    if lead.ends_with("Error") && lead.len() > "Error".len() {
        lead.to_string()
    } else {
        "OperationalError".to_string()
    }
}

/// psycopg's `_base_exc_map`: the DB-API class of a SQLSTATE, by its first two characters, then its
/// first, else `DatabaseError`.
pub fn psycopg_class(sqlstate: &str) -> &'static str {
    let two = sqlstate.get(..2).unwrap_or(sqlstate);
    let by_two = match two {
        "08" | "27" | "28" | "2F" | "38" | "39" | "3B" | "40" | "53" | "54" | "55" | "57"
        | "58" => Some("OperationalError"),
        "0A" => Some("NotSupportedError"),
        "20" | "21" | "26" | "34" | "3D" | "3F" | "42" | "44" => Some("ProgrammingError"),
        "22" => Some("DataError"),
        "23" => Some("IntegrityError"),
        "24" | "25" | "2B" | "2D" => Some("InternalError"),
        _ => None,
    };
    if let Some(class) = by_two {
        return class;
    }
    match sqlstate.get(..1) {
        Some("F") | Some("H") => "OperationalError",
        Some("P") => "ProgrammingError",
        Some("X") => "InternalError",
        _ => "DatabaseError",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_error_names_the_class_it_leads_with() {
        let named = |text: &str| driver_error_class(&StoreError::Database(text.into()));
        assert_eq!(
            named("ProgrammingError (42P01): relation does not exist"),
            "ProgrammingError"
        );
        assert_eq!(
            named("TimeoutError: pool timed out while waiting for an open connection"),
            "TimeoutError"
        );
        assert_eq!(
            named("ValueError: No delivery row for action \"X\""),
            "ValueError"
        );
        assert_eq!(named("something else"), "OperationalError");
        assert_eq!(named(""), "OperationalError");
        assert_eq!(
            driver_error_class(&StoreError::Fenced(
                struct_monitors::store::FenceRefusal::LeaseLost
            )),
            "OperationalError"
        );
        assert_eq!(
            describe(&sqlx::Error::PoolTimedOut),
            "TimeoutError: pool timed out while waiting for an open connection"
        );
    }

    #[test]
    fn sqlstates_map_to_psycopgs_base_classes() {
        assert_eq!(psycopg_class("23505"), "IntegrityError");
        assert_eq!(psycopg_class("22P02"), "DataError");
        assert_eq!(psycopg_class("40001"), "OperationalError");
        assert_eq!(psycopg_class("55P03"), "OperationalError");
        assert_eq!(psycopg_class("57014"), "OperationalError");
        assert_eq!(psycopg_class("42P01"), "ProgrammingError");
        assert_eq!(psycopg_class("25P02"), "InternalError");
        assert_eq!(psycopg_class("P0001"), "ProgrammingError");
        assert_eq!(psycopg_class("XX000"), "InternalError");
        assert_eq!(psycopg_class("F0000"), "OperationalError");
        assert_eq!(psycopg_class("99999"), "DatabaseError");
        assert_eq!(psycopg_class(""), "DatabaseError");
    }
}

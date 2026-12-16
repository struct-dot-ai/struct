//! An Observation refusal: `{"detail": {"code", "message", "diagnostics", "problems"}}` with a status,
//! as the hosted API answers one on every Observation route.

use axum::response::Response;
use http::StatusCode;
use serde::Serialize;

use super::model::{DraftFinding, SilDiagnostic};
use super::store::StoreError;
use crate::error::{json_response, ApiError};

/// A refusal the Observation routes answer with. `code` is what clients branch on.
#[derive(Debug, Clone, PartialEq)]
pub struct ObservationError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
    pub diagnostics: Vec<SilDiagnostic>,
    pub problems: Vec<DraftFinding>,
}

#[derive(Serialize)]
struct Body<'a> {
    code: &'a str,
    message: &'a str,
    diagnostics: &'a [SilDiagnostic],
    problems: &'a [DraftFinding],
}

#[derive(Serialize)]
struct Envelope<'a> {
    detail: Body<'a>,
}

impl ObservationError {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            code: code.to_owned(),
            message: message.into(),
            diagnostics: Vec::new(),
            problems: Vec::new(),
        }
    }

    pub fn with_diagnostics(mut self, diagnostics: Vec<SilDiagnostic>) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    pub fn with_problems(mut self, problems: Vec<DraftFinding>) -> Self {
        self.problems = problems;
        self
    }

    pub fn into_response(self) -> Response {
        json_response(
            self.status,
            &Envelope {
                detail: Body {
                    code: &self.code,
                    message: &self.message,
                    diagnostics: &self.diagnostics,
                    problems: &self.problems,
                },
            },
        )
    }

    /// The body, for tests.
    pub fn body(&self) -> serde_json::Value {
        serde_json::to_value(Envelope {
            detail: Body {
                code: &self.code,
                message: &self.message,
                diagnostics: &self.diagnostics,
                problems: &self.problems,
            },
        })
        .unwrap_or(serde_json::Value::Null)
    }
}

impl std::fmt::Display for ObservationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {}: {}",
            self.status.as_u16(),
            self.code,
            self.message
        )
    }
}

impl std::error::Error for ObservationError {}

/// What an Observation handler fails with: a refusal of its own, or one of the server's errors
/// (a validation problem, a key check, an unexpected failure).
#[derive(Debug)]
pub enum Failure {
    Observation(ObservationError),
    Api(ApiError),
}

impl From<ObservationError> for Failure {
    fn from(error: ObservationError) -> Self {
        Failure::Observation(error)
    }
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        Failure::Api(error)
    }
}

impl From<StoreError> for Failure {
    /// A store failure nobody planned for is a 500 whose body says nothing, as the hosted API
    /// answers an unexpected database error. A read the store ended at its deadline is the
    /// verification's 504: it alone gives its store reads one (`store::reads_due_by`).
    fn from(error: StoreError) -> Self {
        if error == StoreError::TimedOut {
            tracing::warn!(%error, "an Observation store read ran past the verification's budget");
            return Failure::Api(ApiError::text(
                StatusCode::GATEWAY_TIMEOUT,
                super::verify::TIMED_OUT,
            ));
        }
        tracing::error!(%error, "an Observation store read or write failed");
        Failure::Api(ApiError::internal())
    }
}

impl Failure {
    pub fn into_response(self) -> Response {
        use axum::response::IntoResponse;
        match self {
            Failure::Observation(error) => error.into_response(),
            Failure::Api(error) => error.into_response(),
        }
    }
}

/// The refusals more than one service gives.
pub fn compiler_fault(cause: &str) -> ObservationError {
    // The cause can hold a panic message, so it goes to the log, not the answer.
    tracing::error!(cause, "SIL compiler fault");
    ObservationError::new(
        500,
        "sil_compiler_fault",
        "The SIL compiler failed on the server. The request itself may be fine; try again.",
    )
}

pub fn draft_not_found() -> ObservationError {
    ObservationError::new(404, "draft_not_found", "No draft has this ID.")
}

pub fn scope_not_found() -> ObservationError {
    ObservationError::new(404, "scope_not_found", "No scope has this ID.")
}

pub fn definition_unreadable(definition_id: &str, reason: &str) -> ObservationError {
    tracing::error!(
        definition_id,
        reason,
        "a stored Observation definition can't be read back"
    );
    ObservationError::new(
        500,
        "definition_unreadable",
        "A stored definition can't be read back. This is a server fault, not the request.",
    )
}

pub fn invalid_cursor() -> ObservationError {
    ObservationError::new(
        400,
        "invalid_cursor",
        "The cursor isn't one this API returned.",
    )
}

pub fn stale_cursor() -> ObservationError {
    ObservationError::new(
        409,
        "cursor_stale",
        "The configuration or cursor format changed since this listing started. Start again without a cursor.",
    )
}

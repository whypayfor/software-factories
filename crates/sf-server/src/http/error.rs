//! API errors and the standard JSON error response.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use sf_core::store::StoreError;

/// An error returned by an HTTP handler.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// No valid credentials were supplied.
    #[error("unauthorized")]
    Unauthorized,
    /// An email and password sign-in did not match a user and org membership.
    #[error("invalid credentials")]
    InvalidCredentials,
    /// The user belongs to multiple orgs and did not name one.
    #[error("org is required")]
    OrgRequired,
    /// Too many failed sign-in attempts for the email.
    #[error("too many attempts")]
    TooManyAttempts,
    /// The authenticated principal lacks the required permission.
    #[error("forbidden")]
    Forbidden,
    /// The requested resource does not exist.
    #[error("not found")]
    NotFound,
    /// The request conflicts with the current state.
    #[error("conflict: {0}")]
    Conflict(String),
    /// The request is invalid.
    #[error("bad request: {0}")]
    BadRequest(String),
    /// The request body exceeds the allowed size.
    #[error("payload too large")]
    PayloadTooLarge,
    /// The requested byte range is not satisfiable.
    #[error("range not satisfiable")]
    RangeNotSatisfiable,
    /// An unexpected internal failure.
    #[error("internal error")]
    Internal(#[source] Box<dyn std::error::Error + Send + Sync>),
}

#[derive(Serialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    code: &'static str,
    message: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "unauthorized".to_owned(),
            ),
            Self::InvalidCredentials => (
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
                "invalid credentials".to_owned(),
            ),
            Self::OrgRequired => (
                StatusCode::BAD_REQUEST,
                "org_required",
                "pass org to choose an org".to_owned(),
            ),
            Self::TooManyAttempts => (
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_attempts",
                "too many attempts".to_owned(),
            ),
            Self::Forbidden => (StatusCode::FORBIDDEN, "forbidden", "forbidden".to_owned()),
            Self::NotFound => (StatusCode::NOT_FOUND, "not_found", "not found".to_owned()),
            Self::Conflict(message) => (StatusCode::CONFLICT, "conflict", message),
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, "bad_request", message),
            Self::PayloadTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "payload too large".to_owned(),
            ),
            Self::RangeNotSatisfiable => (
                StatusCode::RANGE_NOT_SATISFIABLE,
                "range_not_satisfiable",
                "range not satisfiable".to_owned(),
            ),
            Self::Internal(error) => {
                tracing::error!(error = %error_chain(error.as_ref()), "internal error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "internal error".to_owned(),
                )
            }
        };
        (
            status,
            Json(ErrorBody {
                error: ErrorDetail { code, message },
            }),
        )
            .into_response()
    }
}

fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut chain = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        chain.push_str(": ");
        chain.push_str(&cause.to_string());
        source = cause.source();
    }
    chain
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => Self::NotFound,
            StoreError::Conflict(message) => Self::Conflict(message),
            other => Self::Internal(Box::new(other)),
        }
    }
}

impl From<sf_db::MinionError> for ApiError {
    fn from(error: sf_db::MinionError) -> Self {
        match error {
            sf_db::MinionError::NotFound => Self::NotFound,
            sf_db::MinionError::Conflict(message) => Self::Conflict(message),
            sf_db::MinionError::BadRequest(message) => Self::BadRequest(message),
            sf_db::MinionError::Store(error) => Self::from(error),
        }
    }
}

impl From<sf_db::OrgError> for ApiError {
    fn from(error: sf_db::OrgError) -> Self {
        match error {
            sf_db::OrgError::NotFound => Self::NotFound,
            sf_db::OrgError::Conflict(message) => Self::Conflict(message),
            sf_db::OrgError::BadRequest(message) => Self::BadRequest(message),
            sf_db::OrgError::Forbidden => Self::Forbidden,
            sf_db::OrgError::Store(error) => Self::from(error),
        }
    }
}

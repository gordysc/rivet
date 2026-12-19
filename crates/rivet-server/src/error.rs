//! How a request fails.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rivet_core::{ApiError, ErrorCode};

/// What a request handler returns.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Why a request failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The caller can do something about it, and is told what.
    #[error(transparent)]
    Api(#[from] ApiError),
    /// The server's fault. The caller learns nothing but that; the details are logged.
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Internal(error.into())
    }
}

/// Whether a query failed because of the unique constraint or index with this name.
#[must_use]
pub fn is_duplicate(error: &sqlx::Error, constraint: &str) -> bool {
    error.as_database_error().is_some_and(|e| e.is_unique_violation() && e.constraint() == Some(constraint))
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let error = match self {
            Self::Api(error) => error,
            Self::Internal(error) => {
                tracing::error!(error = format!("{error:#}"), "a request failed");
                ApiError::new(ErrorCode::Internal, "Something went wrong on the server. Try again in a moment.")
            }
        };
        let status = match error.code {
            ErrorCode::Invalid => StatusCode::BAD_REQUEST,
            ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
            ErrorCode::Forbidden => StatusCode::FORBIDDEN,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::Conflict => StatusCode::CONFLICT,
            ErrorCode::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(error)).into_response()
    }
}

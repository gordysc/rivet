//! The one shape every failed call takes.

use serde::{Deserialize, Serialize};

/// Why a call failed, for code to act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorCode {
    /// The request makes no sense as sent.
    Invalid,
    /// Not signed in, or the session ended.
    Unauthenticated,
    /// Signed in, but not allowed.
    Forbidden,
    /// It doesn't exist, or the caller may not know that it does.
    NotFound,
    /// It clashes with something that exists, such as a channel's name.
    Conflict,
    /// Too many calls. Try again later.
    RateLimited,
    /// The server's fault.
    Internal,
    /// The call never reached the server, or its answer never came back.
    Unreachable,
    /// A code from a newer server.
    #[serde(other)]
    Unknown,
}

/// A failed call: a code for the program and a sentence for the person.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct ApiError {
    /// What kind of failure it was.
    pub code: ErrorCode,
    /// Shown to people as it is, so it says what went wrong and what to do about it.
    pub message: String,
}

impl ApiError {
    /// A failure of any kind.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    /// The request makes no sense: [`ErrorCode::Invalid`].
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Invalid, message)
    }

    /// The caller isn't allowed: [`ErrorCode::Forbidden`].
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Forbidden, message)
    }

    /// There's no such thing: [`ErrorCode::NotFound`].
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    /// It clashes with something: [`ErrorCode::Conflict`].
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }
}

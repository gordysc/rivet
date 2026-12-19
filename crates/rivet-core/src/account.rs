//! Accounts and sessions: who someone is, whichever workspace they're in.

use std::fmt;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::workspace::WorkspaceEntry;
use crate::{AccountId, Empty, method};

/// A person's login, shared by every workspace they're in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// Its ID.
    pub id: AccountId,
    /// Where mail goes, and what they sign in with. Lowercase.
    pub email: String,
    /// Their full name, which new workspaces start from.
    pub name: String,
    /// When they signed up.
    pub created_at: Timestamp,
}

/// Text that must stay out of logs: `Debug` hides it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Wraps a secret.
    pub fn new(secret: impl Into<String>) -> Self {
        Self(secret.into())
    }

    /// The text itself. Never log it or put it in an error.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(…)")
    }
}

/// The shortest password allowed. Length is what makes one strong, so nothing else is asked of it.
pub const MIN_PASSWORD: usize = 10;

/// Makes an account and signs in to it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignUp {
    /// The address to sign in with. Only one account can have it.
    pub email: String,
    /// The person's full name.
    pub name: String,
    /// At least [`MIN_PASSWORD`] characters.
    pub password: Secret,
}
method!(SignUp, "accounts.signUp", Public => Session);

/// Signs in with a password.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignIn {
    /// The account's address, in any case.
    pub email: String,
    /// The account's password.
    pub password: Secret,
}
method!(SignIn, "accounts.signIn", Public => Session);

/// A signed-in account. Whoever holds the token is that account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    /// What to send as `Authorization: Bearer <token>`. Shown only this once.
    pub token: Secret,
    /// Who signed in.
    pub account: Account,
}

/// Ends the session the call is made with.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignOut {}
method!(SignOut, "accounts.signOut", Account => Empty);

/// The account, and the workspaces it belongs to.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Me {}
method!(Me, "accounts.me", Account => MeOutput);

/// Who the caller is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MeOutput {
    /// The account signed in to.
    pub account: Account,
    /// Where they're an active member, by name.
    pub workspaces: Vec<WorkspaceEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_never_shows_in_debug_output() {
        let sign_in = SignIn { email: "ada@example.com".into(), password: Secret::new("correct horse") };
        assert!(!format!("{sign_in:?}").contains("correct horse"));
    }
}

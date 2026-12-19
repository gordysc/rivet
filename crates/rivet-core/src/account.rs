//! Accounts and sessions: who someone is, whichever workspace they're in.

use std::fmt;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::workspace::WorkspaceEntry;
use crate::{AccountId, Empty, SessionId, method};

/// A person's login, shared by every workspace they're in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// Its ID.
    pub id: AccountId,
    /// Where mail goes, and what they sign in with. Lowercase.
    pub email: String,
    /// Their full name, which new workspaces start from.
    pub name: String,
    /// Whether they've proved they own the address.
    pub email_verified: bool,
    /// Whether signing in asks for a second step.
    pub totp_enabled: bool,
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
method!(SignIn, "accounts.signIn", Public => SignInOutput);

/// What [`SignIn`] gives back: a session, or a second step to finish first.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SignInOutput {
    /// Signed in.
    SignedIn {
        /// The new session.
        session: Session,
    },
    /// Two-factor sign-in is on: answer with a code from the authenticator app or a recovery code.
    TwoFactor {
        /// A short-lived token tying [`VerifyTwoFactor`] to this password check. Shown once.
        challenge: Secret,
    },
}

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

/// Emails a fresh verification code to the caller's address, ending any older one.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RequestEmailVerification {}
method!(RequestEmailVerification, "accounts.requestEmailVerification", Account => Empty);

/// Marks the caller's email address as verified using the single-use code sent to it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerifyEmail {
    /// The code from the email. Spaces and hyphens don't matter.
    pub code: Secret,
}
method!(VerifyEmail, "accounts.verifyEmail", Account => Account);

/// Emails a single-use password reset code if an account has this address.
///
/// Always answers the same whether or not the address has an account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RequestPasswordReset {
    /// The address to send the code to, in any case.
    pub email: String,
}
method!(RequestPasswordReset, "accounts.requestPasswordReset", Public => Empty);

/// Sets a new password using a reset code, and ends every session on the account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResetPassword {
    /// The account's address, in any case.
    pub email: String,
    /// The single-use code from the email.
    pub code: Secret,
    /// The new password, at least [`MIN_PASSWORD`] characters.
    pub password: Secret,
}
method!(ResetPassword, "accounts.resetPassword", Public => Empty);

/// Begins turning on two-factor sign-in with an authenticator app.
///
/// Does not turn it on yet: call [`ConfirmTwoFactor`] with the password and a code from the app.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StartTwoFactor {}
method!(StartTwoFactor, "accounts.startTwoFactor", Account => TwoFactorSetup);

/// What an authenticator app needs to set up two-factor sign-in.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TwoFactorSetup {
    /// The shared secret in base32, for typing into the app by hand.
    pub secret: Secret,
    /// An `otpauth://` URL that the app can scan as a QR code.
    pub otpauth_url: Secret,
}

/// Finishes turning on two-factor sign-in and issues ten single-use recovery codes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConfirmTwoFactor {
    /// The account's password.
    pub password: Secret,
    /// A six-digit code from the authenticator app.
    pub code: Secret,
}
method!(ConfirmTwoFactor, "accounts.confirmTwoFactor", Account => RecoveryCodes);

/// Single-use recovery codes for signing in without the authenticator app.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecoveryCodes {
    /// Ten single-use codes. Shown only this once.
    pub codes: Vec<Secret>,
}

/// Finishes signing in when [`SignIn`] asked for a second step.
///
/// A wrong code answers [`Invalid`](crate::ErrorCode::Invalid), and the person can try another. Once the
/// challenge has expired or had too many wrong codes, the answer is
/// [`Unauthenticated`](crate::ErrorCode::Unauthenticated): start again from [`SignIn`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerifyTwoFactor {
    /// The challenge returned by [`SignIn`].
    pub challenge: Secret,
    /// A six-digit code from the authenticator app, or one of the recovery codes.
    pub code: Secret,
}
method!(VerifyTwoFactor, "accounts.verifyTwoFactor", Public => Session);

/// Turns off two-factor sign-in and discards all recovery codes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DisableTwoFactor {
    /// The account's password.
    pub password: Secret,
    /// A six-digit code from the authenticator app, or a recovery code.
    pub code: Secret,
}
method!(DisableTwoFactor, "accounts.disableTwoFactor", Account => Empty);

/// Lists every active session on the caller's account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sessions {}
method!(Sessions, "accounts.sessions", Account => SessionsOutput);

/// The active sessions on an account, most recently seen first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionsOutput {
    /// Unexpired sessions on the account.
    pub sessions: Vec<SessionInfo>,
}

/// One signed-in device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// Its ID, for ending it with [`EndSession`].
    pub id: SessionId,
    /// What the client called itself when it signed in.
    pub device: String,
    /// When it signed in.
    pub created_at: Timestamp,
    /// Roughly when it was last used, to about a minute.
    pub last_seen_at: Timestamp,
    /// Whether this is the session making the call.
    pub current: bool,
}

/// Ends one session on the caller's account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EndSession {
    /// The session to end.
    pub session: SessionId,
}
method!(EndSession, "accounts.endSession", Account => Empty);

/// Ends every session on the caller's account except the current one.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EndOtherSessions {}
method!(EndOtherSessions, "accounts.endOtherSessions", Account => Empty);

/// Changes the caller's password and ends every other session on the account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangePassword {
    /// The current password.
    pub current_password: Secret,
    /// The new password, at least [`MIN_PASSWORD`] characters.
    pub new_password: Secret,
}
method!(ChangePassword, "accounts.changePassword", Account => Empty);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_never_shows_in_debug_output() {
        let sign_in = SignIn { email: "ada@example.com".into(), password: Secret::new("correct horse") };
        assert!(!format!("{sign_in:?}").contains("correct horse"));
        let setup = TwoFactorSetup {
            secret: Secret::new("JBSWY3DPEHPK3PXP"),
            otpauth_url: Secret::new("otpauth://totp/Rivet:ada@example.com?secret=JBSWY3DPEHPK3PXP"),
        };
        assert!(!format!("{setup:?}").contains("JBSWY3DPEHPK3PXP"));
    }
}

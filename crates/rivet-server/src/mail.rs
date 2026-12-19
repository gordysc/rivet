//! Outgoing mail over SMTP, or saved as one file per message in a local folder.
//!
//! Neither recipient addresses nor message bodies ever reach logs. Delivery always runs after the
//! database transaction has committed, with a brief retry on transient failure.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use lettre::message::Mailbox;
use lettre::message::header::ContentType;
use lettre::transport::smtp::AsyncSmtpTransport;
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{AsyncTransport as _, Message, Tokio1Executor};
use tokio::fs;
use tokio::time;
use uuid::Uuid;

use crate::config::{Config, SmtpTls};

/// How many times to attempt delivery before giving up.
const ATTEMPTS: usize = 3;
/// Wait before the first retry; doubles each time.
const RETRY_BASE: Duration = Duration::from_millis(250);
/// Timeout for one SMTP delivery attempt.
const SMTP_TIMEOUT: Duration = Duration::from_secs(15);

/// An outgoing plain-text email. `Debug` omits the recipient and body so they never reach logs.
#[derive(Clone)]
pub struct Outgoing {
    /// Who receives the message.
    pub to: String,
    /// A short label for logs, such as `"password_reset"`. Never holds secrets.
    pub kind: &'static str,
    /// The subject line.
    pub subject: String,
    /// The plain-text body.
    pub body: String,
}

impl fmt::Debug for Outgoing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Outgoing").field("kind", &self.kind).finish_non_exhaustive()
    }
}

/// Sends plain-text mail via SMTP or writes it into a folder. Clones are cheap and share the transport.
#[derive(Clone)]
pub struct Mailer {
    /// Shared transport behind `Arc` so `send_later` can move a clone into `tokio::spawn` (`Send + 'static`).
    transport: Arc<Transport>,
}

/// Concrete delivery backend selected at startup.
enum Transport {
    /// Remote SMTP relay with pooled connections over Tokio and rustls.
    Smtp {
        /// Configured `From` mailbox header.
        from: Mailbox,
        /// Pooled async SMTP client.
        smtp: AsyncSmtpTransport<Tokio1Executor>,
    },
    /// Development fallback writing one `.eml` file per message into `dir`.
    Folder {
        /// Configured `From` mailbox header.
        from: Mailbox,
        /// Target folder where finalized `.eml` files are placed.
        dir: PathBuf,
    },
    /// Drops outgoing mail silently; used by tests that do not read a mail folder.
    Discard,
}

impl fmt::Debug for Mailer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.transport.as_ref() {
            Transport::Smtp { .. } => "smtp",
            Transport::Folder { .. } => "folder",
            Transport::Discard => "discard",
        };
        f.debug_struct("Mailer").field("transport", &kind).finish_non_exhaustive()
    }
}

impl Mailer {
    /// Builds a mailer from server configuration: SMTP when `RIVET_SMTP_HOST` is set, otherwise
    /// the folder at `RIVET_MAIL_DIR`.
    ///
    /// # Errors
    ///
    /// When `RIVET_SMTP_FROM` is not a valid email address, SMTP credentials are incomplete, or
    /// the SMTP transport cannot be configured.
    pub fn from_config(config: &Config) -> anyhow::Result<Self> {
        let from: Mailbox = config.smtp_from.parse().context("RIVET_SMTP_FROM must be a valid email address")?;
        let Some(host) = config.smtp_host.as_deref() else {
            return Ok(Self { transport: Arc::new(Transport::Folder { from, dir: config.mail_dir.clone() }) });
        };

        let mut builder = match config.smtp_tls {
            SmtpTls::Starttls => {
                let tls = TlsParameters::new(host.to_owned()).context("couldn't set up SMTP TLS")?;
                AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host)
                    .context("invalid RIVET_SMTP_HOST")?
                    .port(config.smtp_port)
                    .tls(Tls::Required(tls))
            }
            SmtpTls::Tls => {
                let tls = TlsParameters::new(host.to_owned()).context("couldn't set up SMTP TLS")?;
                AsyncSmtpTransport::<Tokio1Executor>::relay(host)
                    .context("invalid RIVET_SMTP_HOST")?
                    .port(config.smtp_port)
                    .tls(Tls::Wrapper(tls))
            }
            SmtpTls::None => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(host).port(config.smtp_port),
        }
        .timeout(Some(SMTP_TIMEOUT));

        match (&config.smtp_username, &config.smtp_password) {
            (Some(username), Some(password)) => {
                builder = builder.credentials(Credentials::new(username.clone(), password.expose().to_owned()));
            }
            (None, None) => {}
            _ => bail!("set both RIVET_SMTP_USERNAME and RIVET_SMTP_PASSWORD, or neither"),
        }

        Ok(Self { transport: Arc::new(Transport::Smtp { from, smtp: builder.build() }) })
    }

    /// Writes each outgoing message as one `.eml` file inside `dir`.
    ///
    /// # Errors
    ///
    /// When the default sender address cannot be parsed, which should not happen.
    pub fn folder(dir: PathBuf) -> anyhow::Result<Self> {
        let from: Mailbox = "Rivet <noreply@localhost>".parse().context("invalid default sender")?;
        Ok(Self { transport: Arc::new(Transport::Folder { from, dir }) })
    }

    /// Drops outgoing mail without writing to disk. Used by tests that do not inspect email.
    #[must_use]
    pub fn discard() -> Self {
        Self { transport: Arc::new(Transport::Discard) }
    }

    /// Schedules delivery on a background task so requests never wait on SMTP or hold database
    /// connections while sending.
    pub fn send_later(&self, mail: Outgoing) {
        if matches!(self.transport.as_ref(), Transport::Discard) {
            return;
        }
        let mailer = self.clone();
        tokio::spawn(async move {
            mailer.deliver_with_retry(mail).await;
        });
    }

    /// Builds the RFC 5322 message and retries transient delivery failures with exponential backoff.
    async fn deliver_with_retry(&self, mail: Outgoing) {
        let kind = mail.kind;
        let from = match self.transport.as_ref() {
            Transport::Smtp { from, .. } | Transport::Folder { from, .. } => from.clone(),
            Transport::Discard => return,
        };
        let message = match build_message(from, &mail) {
            Ok(message) => message,
            Err(reason) => {
                tracing::warn!(kind, reason, "couldn't build outgoing mail");
                return;
            }
        };

        let mut delay = RETRY_BASE;
        for attempt in 1..=ATTEMPTS {
            match self.deliver_once(&message).await {
                Ok(()) => return,
                Err(reason) if attempt < ATTEMPTS => {
                    tracing::debug!(kind, attempt, reason, "mail delivery failed; retrying");
                    time::sleep(delay).await;
                    delay *= 2;
                }
                Err(reason) => {
                    // Never log recipient, subject, body, or raw remote SMTP text (which may echo the address).
                    tracing::warn!(kind, attempts = ATTEMPTS, reason, "couldn't send mail");
                }
            }
        }
    }

    /// Performs one delivery attempt against SMTP or writes one `.eml` file atomically via rename.
    async fn deliver_once(&self, message: &Message) -> Result<(), &'static str> {
        match self.transport.as_ref() {
            Transport::Smtp { smtp, .. } => smtp.send(message.clone()).await.map(|_| ()).map_err(classify_smtp_error),
            Transport::Folder { dir, .. } => {
                fs::create_dir_all(dir).await.map_err(|_| "couldn't create mail folder")?;
                let id = Uuid::now_v7();
                let tmp = dir.join(format!(".{id}.tmp"));
                let dest = dir.join(format!("{id}.eml"));
                let raw = message.formatted();
                fs::write(&tmp, raw).await.map_err(|_| "couldn't write mail file")?;
                fs::rename(&tmp, &dest).await.map_err(|_| "couldn't finalize mail file")?;
                Ok(())
            }
            Transport::Discard => Ok(()),
        }
    }
}

/// Formats `mail` into a plain-text RFC 5322 [`Message`], returning a safe static reason on error.
fn build_message(from: Mailbox, mail: &Outgoing) -> Result<Message, &'static str> {
    let to: Mailbox = mail.to.parse().map_err(|_| "invalid recipient address")?;
    Message::builder()
        .from(from)
        .to(to)
        .subject(mail.subject.clone())
        .header(ContentType::TEXT_PLAIN)
        .body(mail.body.clone())
        .map_err(|_| "couldn't format message")
}

/// Describes an SMTP failure without including the server's response text, which often echoes the
/// recipient's address.
fn classify_smtp_error(error: lettre::transport::smtp::Error) -> &'static str {
    if error.is_timeout() {
        "smtp timeout"
    } else if error.is_transient() {
        "transient smtp error"
    } else if error.is_permanent() {
        "permanent smtp error"
    } else if error.is_client() {
        "smtp client error"
    } else if error.is_response() {
        "unexpected smtp response"
    } else {
        "smtp connection error"
    }
}

/// Email verification message with a plain-text single-use code.
#[must_use]
pub fn email_verification(to: &str, name: &str, code: &str, minutes: u64) -> Outgoing {
    let name = one_line(name);
    Outgoing {
        to: to.to_owned(),
        kind: "email_verification",
        subject: "Verify your email for Rivet".into(),
        body: format!(
            "Hi {name},\n\nEnter this code in Rivet to verify your email address:\n\n{code}\n\n\
             The code expires in {minutes} minutes. If you didn't ask for this, you can ignore this message.\n"
        ),
    }
}

/// Password reset message with a plain-text single-use code.
#[must_use]
pub fn password_reset(to: &str, name: &str, code: &str, minutes: u64) -> Outgoing {
    let name = one_line(name);
    Outgoing {
        to: to.to_owned(),
        kind: "password_reset",
        subject: "Reset your Rivet password".into(),
        body: format!(
            "Hi {name},\n\nEnter this code in Rivet to choose a new password:\n\n{code}\n\n\
             The code expires in {minutes} minutes. If you didn't ask to reset your password, you can ignore this message.\n"
        ),
    }
}

/// Strips line breaks from display names so greetings stay on one line.
fn one_line(text: &str) -> String {
    text.chars().map(|c| if c == '\r' || c == '\n' { ' ' } else { c }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outgoing_debug_hides_recipient_and_body() {
        let mail = password_reset("ada@example.com", "Ada", "ABCD-EFGH", 15);
        let debug = format!("{mail:?}");
        assert!(!debug.contains("ada@example.com"));
        assert!(!debug.contains("ABCD-EFGH"));
        assert!(debug.contains("password_reset"));
    }
}

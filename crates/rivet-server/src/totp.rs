//! Two-factor authentication (RFC 6238 TOTP), encrypted secret storage, and single-use codes.

use std::fmt;

use anyhow::{Context as _, anyhow, bail};
use chacha20poly1305::aead::{Aead as _, KeyInit as _, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use jiff::Timestamp;
use rivet_core::account::Secret;
use rivet_core::{AccountId, BotAppId, ImportId, OrgId};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use totp_rs::{Algorithm, Builder, Totp};

/// How many single-use recovery codes are issued when turning on two-factor sign-in.
pub const RECOVERY_CODE_COUNT: usize = 10;
/// Shortest allowed `RIVET_SECRET_KEY`, in bytes.
pub const MIN_SECRET_KEY_BYTES: usize = 32;

/// Current ciphertext format version for TOTP secrets stored in Postgres.
const CIPHERTEXT_VERSION: u8 = 1;
/// Nonce size for XChaCha20-Poly1305, in bytes.
const NONCE_LEN: usize = 24;
/// Authentication tag size for Poly1305, in bytes.
const TAG_LEN: usize = 16;
/// Raw TOTP secret size (160 bits, RFC 4226/6238 recommendation for SHA-1).
const TOTP_SECRET_LEN: usize = 20;
/// Unambiguous 32-character alphabet (no 0/O or 1/I/L) for human-typed codes: 5 bits per char.
const CODE_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

/// Keys derived from `RIVET_SECRET_KEY` for encrypting authentication secrets at rest.
///
/// Each feature gets its own HKDF-derived subkey so ciphertexts from one subsystem cannot be
/// decrypted as another.
#[derive(Clone)]
pub struct SecretKey {
    /// Subkey used to encrypt two-factor TOTP secrets bound to an [`AccountId`].
    totp: [u8; 32],
    /// Subkey used to encrypt OpenID Connect secrets bound to an [`OrgId`] and purpose label.
    sso: [u8; 32],
    /// Subkey used to encrypt outgoing app event signing secrets bound to a [`BotAppId`] and slot.
    app_events: [u8; 32],
    /// Subkey used to encrypt optional Slack import file-download tokens bound to an [`ImportId`].
    imports: [u8; 32],
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretKey(…)")
    }
}

impl SecretKey {
    /// Derives domain-separated 256-bit encryption keys from `RIVET_SECRET_KEY` using HKDF-SHA256.
    ///
    /// # Errors
    ///
    /// When `raw` is shorter than [`MIN_SECRET_KEY_BYTES`].
    pub fn from_secret(raw: &Secret) -> anyhow::Result<Self> {
        let bytes = raw.expose().as_bytes();
        if bytes.len() < MIN_SECRET_KEY_BYTES {
            bail!("RIVET_SECRET_KEY must be at least {MIN_SECRET_KEY_BYTES} bytes long");
        }
        let hkdf = Hkdf::<Sha256>::new(Some(b"rivet:auth:v1"), bytes);
        let mut totp = [0u8; 32];
        hkdf.expand(b"totp-secret-encryption", &mut totp).map_err(|_| anyhow!("couldn't derive encryption key"))?;
        let mut sso = [0u8; 32];
        hkdf.expand(b"sso-secret-encryption", &mut sso).map_err(|_| anyhow!("couldn't derive SSO encryption key"))?;
        let mut app_events = [0u8; 32];
        hkdf.expand(b"app-events-signing-secret", &mut app_events).map_err(|_| anyhow!("couldn't derive app events encryption key"))?;
        let mut imports = [0u8; 32];
        hkdf.expand(b"slack-import-token", &mut imports).map_err(|_| anyhow!("couldn't derive import token encryption key"))?;
        Ok(Self { totp, sso, app_events, imports })
    }

    /// Encrypts a raw TOTP secret, binding the ciphertext to `account` so it cannot be moved to
    /// another account row.
    ///
    /// # Errors
    ///
    /// When encryption fails, which should not happen.
    pub fn encrypt_totp(&self, account: AccountId, secret: &[u8]) -> anyhow::Result<Vec<u8>> {
        encrypt_with_aad(&self.totp, account.0.as_bytes(), secret, "two-factor secret")
    }

    /// Decrypts a stored TOTP secret and verifies it belongs to `account`.
    ///
    /// # Errors
    ///
    /// When the ciphertext is corrupt, uses an unknown version, or was encrypted with a different
    /// key or account ID.
    pub fn decrypt_totp(&self, account: AccountId, blob: &[u8]) -> anyhow::Result<Vec<u8>> {
        decrypt_with_aad(&self.totp, account.0.as_bytes(), blob, "two-factor secret")
    }

    /// Encrypts an OpenID Connect secret, binding the ciphertext to `org` and `purpose` so it
    /// cannot be moved across organisations or swapped between fields.
    ///
    /// # Errors
    ///
    /// When encryption fails, which should not happen.
    pub fn encrypt_sso(&self, org: OrgId, purpose: &[u8], secret: &[u8]) -> anyhow::Result<Vec<u8>> {
        let aad = sso_aad(org, purpose);
        encrypt_with_aad(&self.sso, &aad, secret, "SSO secret")
    }

    /// Decrypts a stored OpenID Connect secret and verifies it belongs to `org` and `purpose`.
    ///
    /// # Errors
    ///
    /// When the ciphertext is corrupt, uses an unknown version, or was encrypted with a different
    /// key, organisation ID, or purpose.
    pub fn decrypt_sso(&self, org: OrgId, purpose: &[u8], blob: &[u8]) -> anyhow::Result<Vec<u8>> {
        let aad = sso_aad(org, purpose);
        decrypt_with_aad(&self.sso, &aad, blob, "SSO secret")
    }

    /// Encrypts an outgoing app event signing secret, binding the ciphertext to `app` and `slot`
    /// so it cannot be moved across apps or swapped between current and previous secret columns.
    ///
    /// # Errors
    ///
    /// When encryption fails, which should not happen.
    pub fn encrypt_app_event_secret(&self, app: BotAppId, slot: &[u8], secret: &[u8]) -> anyhow::Result<Vec<u8>> {
        let aad = app_event_aad(app, slot);
        encrypt_with_aad(&self.app_events, &aad, secret, "app event signing secret")
    }

    /// Decrypts an outgoing app event signing secret and verifies it belongs to `app` and `slot`.
    ///
    /// # Errors
    ///
    /// When the ciphertext is corrupt, uses an unknown version, or was encrypted with a different
    /// key, app ID, or slot.
    pub fn decrypt_app_event_secret(&self, app: BotAppId, slot: &[u8], blob: &[u8]) -> anyhow::Result<Vec<u8>> {
        let aad = app_event_aad(app, slot);
        decrypt_with_aad(&self.app_events, &aad, blob, "app event signing secret")
    }

    /// Encrypts an optional Slack download token for `import`, binding the ciphertext to `import`
    /// so it cannot be moved to another import row.
    ///
    /// # Errors
    ///
    /// When encryption fails, which should not happen.
    pub fn encrypt_import_token(&self, import: ImportId, token: &[u8]) -> anyhow::Result<Vec<u8>> {
        encrypt_with_aad(&self.imports, import.0.as_bytes(), token, "Slack import token")
    }

    /// Decrypts a stored Slack download token and verifies it belongs to `import`.
    ///
    /// # Errors
    ///
    /// When the ciphertext is corrupt, uses an unknown version, or was encrypted with a different
    /// key or import ID.
    pub fn decrypt_import_token(&self, import: ImportId, blob: &[u8]) -> anyhow::Result<Vec<u8>> {
        decrypt_with_aad(&self.imports, import.0.as_bytes(), blob, "Slack import token")
    }
}

/// Builds associated authenticated data binding an app event secret to one app and secret slot.
fn app_event_aad(app: BotAppId, slot: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(16 + 1 + slot.len());
    aad.extend_from_slice(app.0.as_bytes());
    aad.push(b':');
    aad.extend_from_slice(slot);
    aad
}

/// Builds associated authenticated data binding an SSO ciphertext to one organisation and purpose.
fn sso_aad(org: OrgId, purpose: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(16 + 1 + purpose.len());
    aad.extend_from_slice(org.0.as_bytes());
    aad.push(b':');
    aad.extend_from_slice(purpose);
    aad
}

/// Encrypts `plaintext` with versioned XChaCha20-Poly1305 and associated data `aad`.
fn encrypt_with_aad(key: &[u8; 32], aad: &[u8], plaintext: &[u8], label: &str) -> anyhow::Result<Vec<u8>> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let nonce_bytes: [u8; NONCE_LEN] = rand::random();
    let nonce = XNonce::from(nonce_bytes);
    let ciphertext = cipher.encrypt(&nonce, Payload { msg: plaintext, aad }).map_err(|_| anyhow!("couldn't encrypt {label}"))?;
    let mut out = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
    out.push(CIPHERTEXT_VERSION);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Decrypts a versioned XChaCha20-Poly1305 blob and verifies its associated data `aad`.
fn decrypt_with_aad(key: &[u8; 32], aad: &[u8], blob: &[u8], label: &str) -> anyhow::Result<Vec<u8>> {
    if blob.len() < 1 + NONCE_LEN + TAG_LEN || blob[0] != CIPHERTEXT_VERSION {
        bail!("stored {label} is corrupt or uses an unknown version");
    }
    let nonce_bytes: [u8; NONCE_LEN] = blob[1..=NONCE_LEN].try_into().context("invalid nonce length")?;
    let ciphertext = &blob[1 + NONCE_LEN..];
    let cipher = XChaCha20Poly1305::new(key.into());
    cipher
        .decrypt(&XNonce::from(nonce_bytes), Payload { msg: ciphertext, aad })
        .map_err(|_| anyhow!("couldn't decrypt {label}; check RIVET_SECRET_KEY"))
}

/// Generates a fresh 160-bit random TOTP secret.
#[must_use]
pub fn new_secret() -> [u8; TOTP_SECRET_LEN] {
    rand::random()
}

/// Builds an RFC 6238 TOTP configuration (SHA-1, 6 digits, 30-second step, 1 step of drift).
///
/// # Errors
///
/// When the secret is invalid.
pub fn build(secret: &[u8], email: &str) -> anyhow::Result<Totp> {
    // otpauth labels forbid colons because `issuer:account` uses one as the separator.
    let label = email.replace(':', "_");
    Builder::new()
        .with_algorithm(Algorithm::SHA1)
        .with_digits(6)
        .with_skew(1)
        .with_step_duration(30)
        .with_secret(secret.to_vec())
        .with_issuer(Some("Rivet"))
        .with_account_name(label)
        .build()
        .map_err(|e| anyhow!("couldn't build TOTP configuration: {e}"))
}

/// Returns the base32 secret and `otpauth://` URL for an authenticator app.
///
/// # Errors
///
/// When the `otpauth://` URL cannot be built.
pub fn setup_details(totp: &Totp) -> anyhow::Result<(Secret, Secret)> {
    let base32 = Secret::new(totp.secret().to_base32());
    let url = Secret::new(totp.to_url().map_err(|e| anyhow!("couldn't build otpauth URL: {e}"))?);
    Ok((base32, url))
}

/// Checks whether `submitted` looks like a 6-digit TOTP code (ignoring spaces and hyphens).
#[must_use]
pub fn is_totp_code(submitted: &str) -> bool {
    let mut digits = 0usize;
    for ch in submitted.chars() {
        if ch.is_ascii_whitespace() || ch == '-' {
            continue;
        }
        if !ch.is_ascii_digit() {
            return false;
        }
        digits += 1;
    }
    digits == 6
}

/// Checks a 6-digit TOTP code at `now` with one step of drift, refusing any step at or before
/// `last_step` so a code cannot be replayed. Returns the matched step on success.
#[must_use]
pub fn verify_code(totp: &Totp, submitted: &str, now: Timestamp, last_step: Option<i64>) -> Option<i64> {
    if !is_totp_code(submitted) {
        return None;
    }
    let cleaned: String = submitted.chars().filter(char::is_ascii_digit).collect();
    let unix = u64::try_from(now.as_second()).ok()?;
    let matched = totp.check(&cleaned, unix)?;
    let step = i64::try_from(matched).ok()?;
    if last_step.is_some_and(|prev| step <= prev) {
        return None;
    }
    Some(step)
}

/// Generates a human-typable single-use verification or password-reset code (`XXXX-XXXX`, 40 bits
/// of entropy) and its SHA-256 hash.
#[must_use]
pub fn new_email_code() -> (Secret, [u8; 32]) {
    let raw = random_chars(8);
    let formatted = format!("{}-{}", &raw[..4], &raw[4..]);
    let hash = hash_code(&raw);
    (Secret::new(formatted), hash)
}

/// Generates [`RECOVERY_CODE_COUNT`] single-use recovery codes (`XXXX-XXXX-XXXX`, 60 bits of
/// entropy each) and their SHA-256 hashes.
#[must_use]
pub fn new_recovery_codes() -> Vec<(Secret, [u8; 32])> {
    (0..RECOVERY_CODE_COUNT)
        .map(|_| {
            let raw = random_chars(12);
            let formatted = format!("{}-{}-{}", &raw[..4], &raw[4..8], &raw[8..]);
            let hash = hash_code(&raw);
            (Secret::new(formatted), hash)
        })
        .collect()
}

/// Normalises a human-typed verification, reset or recovery code and returns its SHA-256 hash.
///
/// Ignores case, spaces and hyphens so people can type codes comfortably.
#[must_use]
pub fn hash_code(submitted: &str) -> [u8; 32] {
    let normalized: String = submitted.chars().filter(|c| !c.is_ascii_whitespace() && *c != '-').map(|c| c.to_ascii_uppercase()).collect();
    Sha256::digest(normalized.as_bytes()).into()
}

/// Constant-time comparison for two 32-byte code hashes.
#[must_use]
pub fn hashes_match(stored: &[u8], candidate: &[u8; 32]) -> bool {
    stored.len() == candidate.len() && bool::from(stored.ct_eq(candidate))
}

/// Draws `count` uniformly random characters from [`CODE_ALPHABET`] (32 symbols = 5 bits each).
fn random_chars(count: usize) -> String {
    let mut out = String::with_capacity(count);
    for _ in 0..count {
        let byte: u8 = rand::random();
        out.push(CODE_ALPHABET[usize::from(byte & 0x1f)] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_key_round_trips_and_binds_to_account() {
        let key = SecretKey::from_secret(&Secret::new("0123456789abcdef0123456789abcdef")).unwrap();
        let ada = AccountId::new();
        let bob = AccountId::new();
        let raw = new_secret();
        let encrypted = key.encrypt_totp(ada, &raw).unwrap();
        assert_ne!(encrypted.as_slice(), &raw[..]);
        assert_eq!(key.decrypt_totp(ada, &encrypted).unwrap(), raw);
        assert!(key.decrypt_totp(bob, &encrypted).is_err());

        let mut tampered = encrypted.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(key.decrypt_totp(ada, &tampered).is_err());
    }

    #[test]
    fn short_secret_key_is_refused() {
        assert!(SecretKey::from_secret(&Secret::new("too-short")).is_err());
    }

    #[test]
    fn totp_accepts_one_step_drift_and_refuses_replay() {
        let raw = new_secret();
        let totp = build(&raw, "ada@example.com").unwrap();
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        let code_now = totp.generate(1_800_000_000).to_string();
        let code_prev = totp.generate(1_800_000_000 - 30).to_string();
        let code_old = totp.generate(1_800_000_000 - 60).to_string();

        assert!(verify_code(&totp, &code_old, now, None).is_none());
        let step_prev = verify_code(&totp, &code_prev, now, None).unwrap();
        assert!(verify_code(&totp, &code_prev, now, Some(step_prev)).is_none(), "replayed code must be refused");
        let step_now = verify_code(&totp, &code_now, now, Some(step_prev)).unwrap();
        assert!(step_now > step_prev);
    }

    #[test]
    fn codes_normalize_case_spaces_and_hyphens() {
        let (code, hash) = new_email_code();
        let messy = format!("  {}  ", code.expose().to_lowercase().replace('-', " "));
        assert!(hashes_match(&hash, &hash_code(&messy)));
    }
}

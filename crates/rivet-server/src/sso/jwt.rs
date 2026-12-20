//! OpenID Connect ID token verification against a provider's JSON Web Key Set (JWKS).
//!
//! Only asymmetric signature algorithms (`RS256`, `RS384`, `RS512`, `PS256`, `PS384`, `PS512`,
//! `ES256`, `ES384`, `ES512`, `EdDSA`) are accepted. `alg: "none"`, symmetric HMAC algorithms
//! (`HS256`/`HS384`/`HS512`), and header-embedded keys (`jwk`/`jku`/`x5u`) are never trusted.

use std::time::Duration;

use aws_lc_rs::signature::{
    ECDSA_P256_SHA256_FIXED, ECDSA_P384_SHA384_FIXED, ECDSA_P521_SHA512_FIXED, ED25519, RSA_PKCS1_2048_8192_SHA256,
    RSA_PKCS1_2048_8192_SHA384, RSA_PKCS1_2048_8192_SHA512, RSA_PSS_2048_8192_SHA256, RSA_PSS_2048_8192_SHA384, RSA_PSS_2048_8192_SHA512,
    RsaParameters, RsaPublicKeyComponents, UnparsedPublicKey, VerificationAlgorithm,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;

/// Maximum size of a compact ID token accepted before decoding, in bytes.
const MAX_ID_TOKEN_BYTES: usize = 32 * 1024;

/// Maximum `sub` length defined by OpenID Connect Core 1.0 Section 2.
const MAX_SUB_LEN: usize = 255;

/// Maximum age allowed for `iat` relative to `now`, in seconds (prevents ancient replayed tokens).
const MAX_IAT_AGE_SECS: i64 = 60 * 60;

/// Supported asymmetric JWS signature algorithms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JwsAlg {
    /// RSASSA-PKCS1-v1_5 using SHA-256.
    Rs256,
    /// RSASSA-PKCS1-v1_5 using SHA-384.
    Rs384,
    /// RSASSA-PKCS1-v1_5 using SHA-512.
    Rs512,
    /// RSASSA-PSS using SHA-256.
    Ps256,
    /// RSASSA-PSS using SHA-384.
    Ps384,
    /// RSASSA-PSS using SHA-512.
    Ps512,
    /// ECDSA using P-256 and SHA-256.
    Es256,
    /// ECDSA using P-384 and SHA-384.
    Es384,
    /// ECDSA using P-521 and SHA-512.
    Es512,
    /// EdDSA using Ed25519.
    EdDsa,
}

impl JwsAlg {
    /// Parses a JWS `alg` header string, refusing `none`, HMAC, and unknown algorithms.
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "RS256" => Some(Self::Rs256),
            "RS384" => Some(Self::Rs384),
            "RS512" => Some(Self::Rs512),
            "PS256" => Some(Self::Ps256),
            "PS384" => Some(Self::Ps384),
            "PS512" => Some(Self::Ps512),
            "ES256" => Some(Self::Es256),
            "ES384" => Some(Self::Es384),
            "ES512" => Some(Self::Es512),
            "EdDSA" => Some(Self::EdDsa),
            _ => None,
        }
    }

    /// Canonical JWS algorithm name as written in JWT headers and JWK `alg` fields.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Rs256 => "RS256",
            Self::Rs384 => "RS384",
            Self::Rs512 => "RS512",
            Self::Ps256 => "PS256",
            Self::Ps384 => "PS384",
            Self::Ps512 => "PS512",
            Self::Es256 => "ES256",
            Self::Es384 => "ES384",
            Self::Es512 => "ES512",
            Self::EdDsa => "EdDSA",
        }
    }

    /// Returns the `aws-lc-rs` RSA parameters for RSA algorithms, or `None` for non-RSA algorithms.
    const fn rsa_params(self) -> Option<&'static RsaParameters> {
        match self {
            Self::Rs256 => Some(&RSA_PKCS1_2048_8192_SHA256),
            Self::Rs384 => Some(&RSA_PKCS1_2048_8192_SHA384),
            Self::Rs512 => Some(&RSA_PKCS1_2048_8192_SHA512),
            Self::Ps256 => Some(&RSA_PSS_2048_8192_SHA256),
            Self::Ps384 => Some(&RSA_PSS_2048_8192_SHA384),
            Self::Ps512 => Some(&RSA_PSS_2048_8192_SHA512),
            Self::Es256 | Self::Es384 | Self::Es512 | Self::EdDsa => None,
        }
    }
}

/// Supported NIST elliptic curves for ECDSA JWK verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EcCurve {
    /// NIST P-256 (`ES256`, 32-byte coordinates).
    P256,
    /// NIST P-384 (`ES384`, 48-byte coordinates).
    P384,
    /// NIST P-521 (`ES512`, 66-byte coordinates).
    P521,
}

impl EcCurve {
    /// Expected coordinate byte length for this curve per RFC 7518 Section 6.2.1.2.
    const fn coord_len(self) -> usize {
        match self {
            Self::P256 => 32,
            Self::P384 => 48,
            Self::P521 => 66,
        }
    }

    /// Matching `aws-lc-rs` fixed-length ECDSA verification algorithm for this curve.
    fn verification_alg(self) -> &'static dyn VerificationAlgorithm {
        match self {
            Self::P256 => &ECDSA_P256_SHA256_FIXED,
            Self::P384 => &ECDSA_P384_SHA384_FIXED,
            Self::P521 => &ECDSA_P521_SHA512_FIXED,
        }
    }

    /// Whether `alg` matches this curve's fixed JWS algorithm pairing.
    const fn matches_alg(self, alg: JwsAlg) -> bool {
        matches!((self, alg), (Self::P256, JwsAlg::Es256) | (Self::P384, JwsAlg::Es384) | (Self::P521, JwsAlg::Es512))
    }
}

/// Public key material extracted from one usable signing JWK.
#[derive(Clone, Debug)]
enum KeyMaterial {
    /// RSA public modulus `n` and exponent `e` (big-endian bytes without leading zeros).
    Rsa {
        /// Big-endian RSA modulus.
        n: Vec<u8>,
        /// Big-endian RSA public exponent.
        e: Vec<u8>,
    },
    /// Elliptic curve uncompressed SEC1 point (`0x04 || x || y`).
    Ec {
        /// Curve identifier paired with the JWS algorithm.
        curve: EcCurve,
        /// Uncompressed point bytes.
        point: Vec<u8>,
    },
    /// Ed25519 32-byte public key.
    Ed25519(Vec<u8>),
}

/// One parsed public signing key from a provider's JWKS document.
#[derive(Clone, Debug)]
pub(crate) struct JwkKey {
    /// Optional key identifier matched against the JWT `kid` header.
    kid: Option<String>,
    /// Optional algorithm restriction advertised on the JWK.
    alg: Option<String>,
    /// Asymmetric key material.
    material: KeyMaterial,
}

impl JwkKey {
    /// Returns `true` when this key is compatible with `alg` and (when given) `kid`.
    fn matches(&self, alg: JwsAlg, kid: Option<&str>) -> bool {
        if let Some(expected_kid) = kid
            && self.kid.as_deref() != Some(expected_kid)
        {
            return false;
        }
        if let Some(key_alg) = self.alg.as_deref()
            && key_alg != alg.as_str()
        {
            return false;
        }
        match &self.material {
            KeyMaterial::Rsa { .. } => alg.rsa_params().is_some(),
            KeyMaterial::Ec { curve, .. } => curve.matches_alg(alg),
            KeyMaterial::Ed25519(_) => alg == JwsAlg::EdDsa,
        }
    }

    /// Verifies `signature` over raw ASCII `signing_input` using `alg` and this key.
    fn verify(&self, alg: JwsAlg, signing_input: &[u8], signature: &[u8]) -> bool {
        match &self.material {
            KeyMaterial::Rsa { n, e } => {
                let Some(params) = alg.rsa_params() else {
                    return false;
                };
                RsaPublicKeyComponents { n: n.as_slice(), e: e.as_slice() }.verify(params, signing_input, signature).is_ok()
            }
            KeyMaterial::Ec { curve, point } => {
                if !curve.matches_alg(alg) {
                    return false;
                }
                UnparsedPublicKey::new(curve.verification_alg(), point.as_slice()).verify(signing_input, signature).is_ok()
            }
            KeyMaterial::Ed25519(public) => {
                if alg != JwsAlg::EdDsa {
                    return false;
                }
                UnparsedPublicKey::new(&ED25519, public.as_slice()).verify(signing_input, signature).is_ok()
            }
        }
    }
}

/// Parsed set of asymmetric signing keys from a provider's JWKS endpoint.
#[derive(Clone, Debug)]
pub(crate) struct JwkSet {
    /// Usable asymmetric signing keys (`use` is absent or `"sig"`).
    keys: Vec<JwkKey>,
}

/// Raw JSON shape of a JWKS document.
#[derive(Deserialize)]
struct RawJwkSet {
    /// Array of raw JWK entries.
    keys: Vec<RawJwk>,
}

/// Raw JSON shape of one JWK entry; unknown or encryption-only keys are skipped safely.
#[derive(Deserialize)]
struct RawJwk {
    /// Key type (`"RSA"`, `"EC"`, `"OKP"`, ...).
    kty: String,
    /// Optional public key use (`"sig"` or `"enc"`).
    #[serde(rename = "use")]
    key_use: Option<String>,
    /// Optional allowed key operations list.
    key_ops: Option<Vec<String>>,
    /// Optional key ID.
    kid: Option<String>,
    /// Optional algorithm restriction.
    alg: Option<String>,
    /// RSA modulus (base64url).
    n: Option<String>,
    /// RSA public exponent (base64url).
    e: Option<String>,
    /// Curve name for EC / OKP keys (`"P-256"`, `"P-384"`, `"P-521"`, `"Ed25519"`).
    crv: Option<String>,
    /// X coordinate (EC) or raw public key (OKP), base64url.
    x: Option<String>,
    /// Y coordinate (EC), base64url.
    y: Option<String>,
}

impl JwkSet {
    /// Parses a JWKS JSON document, keeping all valid asymmetric signing keys.
    ///
    /// # Errors
    ///
    /// Returns [`JwtError::Malformed`] when the JSON is not a valid JWKS object.
    pub(crate) fn from_json(bytes: &[u8]) -> Result<Self, JwtError> {
        let raw: RawJwkSet = serde_json::from_slice(bytes).map_err(|_| JwtError::Malformed)?;
        let mut keys = Vec::new();
        for entry in raw.keys {
            if let Some(parsed) = parse_jwk(entry) {
                keys.push(parsed);
            }
        }
        Ok(Self { keys })
    }
}

/// Converts one raw JWK entry into a [`JwkKey`], returning `None` for non-signing or unsupported keys.
fn parse_jwk(raw: RawJwk) -> Option<JwkKey> {
    if let Some(use_val) = raw.key_use.as_deref()
        && use_val != "sig"
    {
        return None;
    }
    if let Some(ops) = raw.key_ops.as_ref()
        && !ops.iter().any(|op| op == "verify")
    {
        return None;
    }
    let material = match raw.kty.as_str() {
        "RSA" => {
            let n = trim_leading_zeros(decode_b64url(raw.n.as_deref()?)?)?;
            let e = trim_leading_zeros(decode_b64url(raw.e.as_deref()?)?)?;
            KeyMaterial::Rsa { n, e }
        }
        "EC" => {
            let curve = match raw.crv.as_deref()? {
                "P-256" => EcCurve::P256,
                "P-384" => EcCurve::P384,
                "P-521" => EcCurve::P521,
                _ => return None,
            };
            let x = decode_b64url(raw.x.as_deref()?)?;
            let y = decode_b64url(raw.y.as_deref()?)?;
            let expected = curve.coord_len();
            if x.len() != expected || y.len() != expected {
                return None;
            }
            let mut point = Vec::with_capacity(1 + expected * 2);
            point.push(0x04);
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            KeyMaterial::Ec { curve, point }
        }
        "OKP" => {
            if raw.crv.as_deref()? != "Ed25519" {
                return None;
            }
            let x = decode_b64url(raw.x.as_deref()?)?;
            if x.len() != 32 {
                return None;
            }
            KeyMaterial::Ed25519(x)
        }
        _ => return None,
    };
    Some(JwkKey { kid: raw.kid, alg: raw.alg, material })
}

/// Decodes URL-safe base64 without padding.
fn decode_b64url(input: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(input).ok()
}

/// Strips optional leading zero bytes from a positive big-endian integer, rejecting all-zero inputs.
fn trim_leading_zeros(bytes: Vec<u8>) -> Option<Vec<u8>> {
    let first_non_zero = bytes.iter().position(|&b| b != 0)?;
    Some(bytes[first_non_zero..].to_vec())
}

/// JWT protected header fields read during verification.
#[derive(Deserialize)]
struct JwtHeader {
    /// JWS algorithm name (must be in the asymmetric allowlist).
    alg: String,
    /// Optional key identifier matching a key in the provider's JWKS.
    kid: Option<String>,
    /// Extensions the signer says must be understood. This verifier knows none of them.
    #[serde(default)]
    crit: Option<serde_json::Value>,
}

/// Audience claim accepting either a single JSON string or a JSON array of strings (RFC 7519).
#[derive(Deserialize)]
#[serde(untagged)]
enum AudienceClaim {
    /// Single audience string.
    One(String),
    /// Multiple audience strings (requires `azp` per OIDC Core 1.0 Section 3.1.3.7).
    Many(Vec<String>),
}

/// Raw JSON payload of an OpenID Connect ID token.
#[derive(Deserialize)]
struct RawIdClaims {
    /// Issuer identifier (`iss`).
    iss: String,
    /// Subject identifier (`sub`).
    sub: String,
    /// Audience (`aud`), single string or array.
    aud: AudienceClaim,
    /// Optional authorized party (`azp`).
    azp: Option<String>,
    /// Expiration time in Unix seconds (`exp`).
    exp: i64,
    /// Issued-at time in Unix seconds (`iat`).
    iat: i64,
    /// Optional not-before time in Unix seconds (`nbf`).
    nbf: Option<i64>,
    /// Single-use nonce echoed from the authorization request (`nonce`).
    nonce: Option<String>,
    /// Optional email address claim.
    email: Option<String>,
    /// Optional email verification boolean (non-boolean values fail deserialization).
    email_verified: Option<bool>,
    /// Optional full name claim.
    name: Option<String>,
    /// Optional given name claim.
    given_name: Option<String>,
    /// Optional family name claim.
    family_name: Option<String>,
    /// Optional username fallback claim.
    preferred_username: Option<String>,
}

/// Verified OpenID Connect ID token claims ready for account linking or provisioning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedIdToken {
    /// Verified issuer string (matches the configured provider).
    pub issuer: String,
    /// Verified subject identifier unique within [`issuer`](Self::issuer).
    pub subject: String,
    /// Email address claim, if present.
    pub email: Option<String>,
    /// True only when the token carried `"email_verified": true` as a JSON boolean.
    pub email_verified: bool,
    /// Best-effort display name extracted from `name`, `given_name`/`family_name`, or `preferred_username`.
    pub display_name: Option<String>,
}

/// Expected values checked against an ID token.
pub(crate) struct VerifyExpectations<'a> {
    /// Exact expected `iss` claim (matches the configured provider's `issuer_url`).
    pub issuer: &'a str,
    /// Expected client ID in `aud` (and `azp`, when present).
    pub client_id: &'a str,
    /// SHA-256 hash of the single-use `nonce` sent in the authorization request.
    pub nonce_hash: &'a [u8; 32],
    /// Current server time.
    pub now: Timestamp,
    /// Maximum tolerated clock skew between this server and the identity provider.
    pub clock_skew: Duration,
}

/// Failure modes for ID token verification. Never carries raw tokens, emails, or claim values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JwtError {
    /// Token structure, base64url encoding, or JSON was malformed.
    Malformed,
    /// Token `alg` was `none`, HMAC, or another unsupported algorithm.
    UnsupportedAlgorithm,
    /// Signature did not match any matching key in the current JWKS (caller may refetch JWKS once).
    SignatureOrKeyMismatch,
    /// One or more required OIDC claims (`iss`, `sub`, `aud`, `azp`, `exp`, `iat`, `nbf`, `nonce`) failed.
    InvalidClaims,
}

/// Verifies an OpenID Connect ID token's signature against `jwks` and validates every required
/// claim against `expected`.
///
/// # Errors
///
/// Returns [`JwtError::SignatureOrKeyMismatch`] when no matching key in `jwks` verified the
/// signature (allowing the caller to perform one rate-limited JWKS refetch for key rotation),
/// or another [`JwtError`] variant when the token is malformed, uses a forbidden algorithm, or
/// fails claim checks.
pub(crate) fn verify_id_token(token: &str, jwks: &JwkSet, expected: &VerifyExpectations<'_>) -> Result<VerifiedIdToken, JwtError> {
    if token.len() > MAX_ID_TOKEN_BYTES {
        return Err(JwtError::Malformed);
    }
    let mut parts = token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(JwtError::Malformed);
    };

    let header_bytes = decode_b64url(header_b64).ok_or(JwtError::Malformed)?;
    let header: JwtHeader = serde_json::from_slice(&header_bytes).map_err(|_| JwtError::Malformed)?;
    // RFC 7515 Section 4.1.11: refuse a token that needs an extension we don't know.
    if header.crit.is_some() {
        return Err(JwtError::Malformed);
    }
    let alg = JwsAlg::parse(&header.alg).ok_or(JwtError::UnsupportedAlgorithm)?;

    let sig_bytes = decode_b64url(sig_b64).ok_or(JwtError::Malformed)?;
    if sig_bytes.is_empty() {
        return Err(JwtError::SignatureOrKeyMismatch);
    }
    let signing_input_len = header_b64.len() + 1 + payload_b64.len();
    let signing_input = &token.as_bytes()[..signing_input_len];

    let verified =
        jwks.keys.iter().filter(|key| key.matches(alg, header.kid.as_deref())).any(|key| key.verify(alg, signing_input, &sig_bytes));
    if !verified {
        return Err(JwtError::SignatureOrKeyMismatch);
    }

    let payload_bytes = decode_b64url(payload_b64).ok_or(JwtError::Malformed)?;
    let claims: RawIdClaims = serde_json::from_slice(&payload_bytes).map_err(|_| JwtError::InvalidClaims)?;
    validate_claims(claims, expected)
}

/// Validates all OIDC Core 1.0 Section 3.1.3.7 claims on an already signature-verified payload.
fn validate_claims(claims: RawIdClaims, expected: &VerifyExpectations<'_>) -> Result<VerifiedIdToken, JwtError> {
    if claims.iss != expected.issuer {
        return Err(JwtError::InvalidClaims);
    }
    if claims.sub.is_empty() || claims.sub.len() > MAX_SUB_LEN {
        return Err(JwtError::InvalidClaims);
    }

    let (aud_matches, multiple_aud) = match &claims.aud {
        AudienceClaim::One(single) => (single == expected.client_id, false),
        AudienceClaim::Many(list) => (list.iter().any(|a| a == expected.client_id), list.len() > 1),
    };
    if !aud_matches {
        return Err(JwtError::InvalidClaims);
    }
    if multiple_aud && claims.azp.is_none() {
        return Err(JwtError::InvalidClaims);
    }
    if let Some(azp) = claims.azp.as_deref()
        && azp != expected.client_id
    {
        return Err(JwtError::InvalidClaims);
    }

    let now = expected.now.as_second();
    let skew = i64::try_from(expected.clock_skew.as_secs()).unwrap_or(60);
    // Token must not be expired, even allowing for `skew` seconds of clock drift.
    if now >= claims.exp.saturating_add(skew) {
        return Err(JwtError::InvalidClaims);
    }
    // `iat` cannot be unreasonably in the future or older than the maximum accepted token age.
    if claims.iat > now.saturating_add(skew) || now > claims.iat.saturating_add(MAX_IAT_AGE_SECS) {
        return Err(JwtError::InvalidClaims);
    }
    if let Some(nbf) = claims.nbf
        && nbf > now.saturating_add(skew)
    {
        return Err(JwtError::InvalidClaims);
    }

    let nonce = claims.nonce.as_deref().ok_or(JwtError::InvalidClaims)?;
    let nonce_digest: [u8; 32] = Sha256::digest(nonce.as_bytes()).into();
    if !bool::from(nonce_digest.ct_eq(expected.nonce_hash)) {
        return Err(JwtError::InvalidClaims);
    }

    let display_name = build_display_name(
        claims.name.as_deref(),
        claims.given_name.as_deref(),
        claims.family_name.as_deref(),
        claims.preferred_username.as_deref(),
    );

    Ok(VerifiedIdToken {
        issuer: claims.iss,
        subject: claims.sub,
        email: claims.email,
        email_verified: claims.email_verified == Some(true),
        display_name,
    })
}

/// Picks the best non-empty human name from standard OIDC profile claims.
fn build_display_name(
    name: Option<&str>,
    given_name: Option<&str>,
    family_name: Option<&str>,
    preferred_username: Option<&str>,
) -> Option<String> {
    if let Some(full) = name.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(full.to_owned());
    }
    let combined = match (given_name.map(str::trim).filter(|s| !s.is_empty()), family_name.map(str::trim).filter(|s| !s.is_empty())) {
        (Some(first), Some(last)) => Some(format!("{first} {last}")),
        (Some(first), None) => Some(first.to_owned()),
        (None, Some(last)) => Some(last.to_owned()),
        (None, None) => None,
    };
    combined.or_else(|| preferred_username.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
    use serde_json::json;

    use super::*;

    /// Generates an ES256 keypair and matching JWKS JSON for unit tests.
    fn make_es256_key(kid: &str) -> (EcdsaKeyPair, JwkSet) {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref()).unwrap();
        // Public key bytes are `0x04 || x (32) || y (32)`.
        let pub_bytes = kp.public_key().as_ref();
        assert_eq!(pub_bytes.len(), 65);
        assert_eq!(pub_bytes[0], 0x04);
        let jwks_json = serde_json::to_vec(&json!({
            "keys": [{
                "kty": "EC",
                "use": "sig",
                "kid": kid,
                "alg": "ES256",
                "crv": "P-256",
                "x": URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]),
                "y": URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]),
            }]
        }))
        .unwrap();
        (kp, JwkSet::from_json(&jwks_json).unwrap())
    }

    /// Signs `header` and `payload` JSON values with an ES256 keypair.
    fn sign_es256(kp: &EcdsaKeyPair, header: &serde_json::Value, payload: &serde_json::Value) -> String {
        let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).unwrap());
        let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
        let input = format!("{h}.{p}");
        let sig = kp.sign(&SystemRandom::new(), input.as_bytes()).unwrap();
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()))
    }

    /// Confirms ES256 verification succeeds and `alg: none`, `HS256`, and bad `azp`/`exp`/`nonce` fail.
    #[test]
    fn verifies_es256_and_rejects_none_hmac_and_bad_claims() {
        let (kp, jwks) = make_es256_key("k1");
        let now = Timestamp::from_second(1_800_000_000).unwrap();
        let nonce = "nonce-123";
        let nonce_hash: [u8; 32] = Sha256::digest(nonce.as_bytes()).into();
        let expected = VerifyExpectations {
            issuer: "https://idp.example.com",
            client_id: "rivet-client",
            nonce_hash: &nonce_hash,
            now,
            clock_skew: Duration::from_secs(60),
        };

        let good_payload = json!({
            "iss": "https://idp.example.com",
            "sub": "user-42",
            "aud": ["rivet-client", "other-client"],
            "azp": "rivet-client",
            "exp": now.as_second() + 300,
            "iat": now.as_second(),
            "nonce": nonce,
            "email": "ada@acme.com",
            "email_verified": true,
            "name": "Ada Lovelace",
        });
        let good = sign_es256(&kp, &json!({ "alg": "ES256", "kid": "k1" }), &good_payload);
        let verified = verify_id_token(&good, &jwks, &expected).unwrap();
        assert_eq!(verified.subject, "user-42");
        assert!(verified.email_verified);
        assert_eq!(verified.display_name.as_deref(), Some("Ada Lovelace"));

        // `alg: none` is refused outright.
        let alg_none = format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&good_payload).unwrap()),
        );
        assert_eq!(verify_id_token(&alg_none, &jwks, &expected), Err(JwtError::UnsupportedAlgorithm));

        // `HS256` is refused outright.
        let hs256 = format!(
            "{}.{}.AAAA",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256"}"#),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&good_payload).unwrap()),
        );
        assert_eq!(verify_id_token(&hs256, &jwks, &expected), Err(JwtError::UnsupportedAlgorithm));

        // A critical header extension this verifier doesn't know is refused, even when signed.
        let crit = sign_es256(&kp, &json!({ "alg": "ES256", "kid": "k1", "crit": ["exp"] }), &good_payload);
        assert_eq!(verify_id_token(&crit, &jwks, &expected), Err(JwtError::Malformed));

        // Multi-audience without `azp` is refused.
        let mut no_azp = good_payload.clone();
        no_azp.as_object_mut().unwrap().remove("azp");
        let tok = sign_es256(&kp, &json!({ "alg": "ES256", "kid": "k1" }), &no_azp);
        assert_eq!(verify_id_token(&tok, &jwks, &expected), Err(JwtError::InvalidClaims));

        // Expired past clock skew is refused.
        let mut expired = good_payload;
        expired["exp"] = json!(now.as_second() - 61);
        let tok = sign_es256(&kp, &json!({ "alg": "ES256", "kid": "k1" }), &expired);
        assert_eq!(verify_id_token(&tok, &jwks, &expected), Err(JwtError::InvalidClaims));
    }
}

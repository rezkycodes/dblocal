//! SCRAM-SHA-256 client authentication for the MongoDB wire protocol (RFC 5802
//! / RFC 7677).
//!
//! MongoDB authenticates every connection with `saslStart` / `saslContinue`
//! commands carrying SCRAM-SHA-256. This module is the pure, side-effect-free
//! half: it computes the client-first message, the client proof, and verifies
//! the server signature. It never performs I/O, so every step is unit-tested
//! against the RFC 7677 test vector and MongoDB's documented algorithm.
//!
//! Secrets (`pwd`) live in [`SecretString`] until the moment `salted_password`
//! derives the key; nothing here formats or logs a password.

use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

use crate::secret::SecretString;

type HmacSha256 = Hmac<Sha256>;

/// Base64 alphabet used on the wire (`SaltedPassword`/`ClientProof`/nonces).
const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

/// Client-first message prefix: the GS2 header `n,,`.
///
/// We never negotiate channel binding (`p=` is empty), matching the driver
/// ecosystem for a loopback, unencrypted connection.
pub const GS2_HEADER: &str = "n,,";

/// A failure while running SCRAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScramError {
    /// The server's `saslStart`/`saslContinue` reply was missing a field or
    /// malformed.
    MalformedServerMessage,
    /// The server signature did not match the one we computed: the peer is not
    /// who it claims, or the exchange was tampered with.
    ServerSignatureMismatch,
    /// A nonce we generated was echoed back incorrectly.
    NonceMismatch,
    /// HMAC key construction failed. HMAC-SHA-256 accepts any key length, so
    /// this is unreachable in practice; it exists so no key-derivation path can
    /// `expect` or `panic` on external input.
    InternalHmac,
}

impl std::fmt::Display for ScramError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::MalformedServerMessage => "the server sent a malformed SCRAM message",
            Self::ServerSignatureMismatch => "the server SCRAM signature did not verify",
            Self::NonceMismatch => "the server SCRAM nonce did not extend ours",
            Self::InternalHmac => "the SCRAM key derivation failed",
        };
        f.write_str(text)
    }
}

/// One full client SCRAM conversation, advanced one server reply at a time.
///
/// Construct with [`ScramClient::new`], then:
/// 1. send [`ScramClient::client_first_message`],
/// 2. feed the reply to [`ScramClient::handle_server_first`] to obtain the
///    client-final message,
/// 3. feed the reply to [`ScramClient::handle_server_final`] to verify the
///    server signature.
#[derive(Debug)]
pub struct ScramClient {
    password: SecretString,
    /// The client nonce, kept to build the final message and to verify the
    /// server nonce extends it.
    client_nonce: String,
    /// `client-first-message-bare` (`n=<user>,r=<nonce>`), hashed unescaped.
    client_first_bare: String,
    /// `client-final-without-proof` (`c=biws,r=<combined nonce>`).
    client_final_without_proof: String,
    /// The unescaped username, used in the client-first message.
    username: String,
    /// The server signature computed in [`ScramClient::handle_server_first`],
    /// verified in [`ScramClient::handle_server_final`].
    server_signature: Option<[u8; 32]>,
}

impl ScramClient {
    /// Starts a conversation for `username` with a fresh random nonce.
    ///
    /// The username is escaped per RFC 5802 §5.1 (`=`, `,`), so a hostile name
    /// cannot inject SCRAM attributes.
    pub fn new(username: &str, password: &SecretString) -> Self {
        let client_nonce = generate_nonce();
        let username = escape_username(username);
        let client_first_bare =
            format!("n={username},r={client_nonce}");
        Self {
            password: password.clone(),
            client_nonce,
            client_first_bare,
            client_final_without_proof: String::new(),
            username,
            server_signature: None,
        }
    }

    /// The escaped username placed in `n=`.
    pub fn username(&self) -> &str {
        &self.username
    }

    /// The client-first message to send as `payload` in `saslStart`.
    pub fn client_first_message(&self) -> String {
        format!("{GS2_HEADER}{}", self.client_first_bare)
    }

    /// Consumes the server-first message and returns the client-final message.
    ///
    /// The server-first message is `r=<combined nonce>,s=<salt b64>,i=<iters>`.
    /// It must start with our nonce, and the iteration count must be a positive
    /// integer.
    pub fn handle_server_first(&mut self, server_first: &str) -> Result<String, ScramError> {
        let attrs = ParsedScram::parse(server_first)?;
        let combined_nonce = attrs
            .get("r")
            .ok_or(ScramError::MalformedServerMessage)?;
        if !combined_nonce.starts_with(&self.client_nonce) {
            return Err(ScramError::NonceMismatch);
        }
        let salt_b64 = attrs.get("s").ok_or(ScramError::MalformedServerMessage)?;
        let iterations: u32 = attrs
            .get("i")
            .ok_or(ScramError::MalformedServerMessage)?
            .parse()
            .map_err(|_| ScramError::MalformedServerMessage)?;
        if iterations == 0 {
            return Err(ScramError::MalformedServerMessage);
        }
        let salt = B64
            .decode(salt_b64)
            .map_err(|_| ScramError::MalformedServerMessage)?;

        let salted_password = salted_password(self.password.expose(), &salt, iterations);
        let client_key = hmac(&salted_password, b"Client Key")?;
        let stored_key = Sha256::digest(&client_key);
        let auth_message = format!(
            "{},{},c=biws,r={}",
            self.client_first_bare, server_first, combined_nonce
        );
        let client_signature = hmac(&stored_key, auth_message.as_bytes())?;
        let client_proof = xor(&client_key, &client_signature);
        let server_key = hmac(&salted_password, b"Server Key")?;

        // Keep the server signature for `handle_server_final`.
        self.server_signature = Some(hmac(&server_key, auth_message.as_bytes())?);
        self.client_final_without_proof = format!("c=biws,r={combined_nonce}");
        Ok(format!(
            "{},p={}",
            self.client_final_without_proof,
            B64.encode(client_proof)
        ))
    }

    /// Verifies the server-final message (`v=<server signature b64>`).
    pub fn handle_server_final(&self, server_final: &str) -> Result<(), ScramError> {
        let attrs = ParsedScram::parse(server_final)?;
        let signature_b64 = attrs.get("v").ok_or(ScramError::MalformedServerMessage)?;
        let expected = self
            .server_signature
            .as_ref()
            .ok_or(ScramError::MalformedServerMessage)?;
        let got = B64
            .decode(signature_b64)
            .map_err(|_| ScramError::MalformedServerMessage)?;
        if constant_time_eq(&got, expected) {
            Ok(())
        } else {
            Err(ScramError::ServerSignatureMismatch)
        }
    }
}

/// A parsed `<attr>=<value>,...` SCRAM message.
struct ParsedScram<'a> {
    pairs: Vec<(&'a str, &'a str)>,
}

impl<'a> ParsedScram<'a> {
    fn parse(message: &'a str) -> Result<Self, ScramError> {
        let mut pairs = Vec::new();
        for part in message.split(',') {
            let (key, value) = part
                .split_once('=')
                .ok_or(ScramError::MalformedServerMessage)?;
            if key.is_empty() {
                return Err(ScramError::MalformedServerMessage);
            }
            pairs.push((key, value));
        }
        Ok(Self { pairs })
    }

    fn get(&self, key: &str) -> Option<&'a str> {
        self.pairs
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| *v)
    }
}

/// Derives `SaltedPassword = Hi(Normalize(password), salt, iterations)`.
fn salted_password(password: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    // `pbkdf2_hmac` writes exactly `out.len()` bytes for SHA-256.
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, iterations, &mut out);
    out
}

/// `HMAC-SHA-256(key, message)`.
fn hmac(key: &[u8], message: &[u8]) -> Result<[u8; 32], ScramError> {
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| ScramError::InternalHmac)?;
    mac.update(message);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// XORs two equal-length blocks (`ClientProof = ClientKey XOR ClientSignature`).
fn xor(a: &[u8], b: &[u8]) -> Vec<u8> {
    a.iter().zip(b.iter()).map(|(x, y)| x ^ y).collect()
}

/// Compares two byte slices without an early exit on the first difference.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Escapes `=` and `,` in a SCRAM username (RFC 5802 §5.1).
fn escape_username(username: &str) -> String {
    let mut out = String::with_capacity(username.len());
    for c in username.chars() {
        match c {
            '=' => out.push_str("=3D"),
            ',' => out.push_str("=2C"),
            other => out.push(other),
        }
    }
    out
}

/// Generates a 24-character URL-safe random client nonce.
///
/// SCRAM only requires printable ASCII excluding `,`; a base64url alphabet
/// satisfies that and is uniform from the OS CSPRNG via `rand`.
fn generate_nonce() -> String {
    use rand::RngExt as _;
    const ALPHABET: &[u8] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    let mut out = String::with_capacity(24);
    for _ in 0..24 {
        let idx = rng.random_range(0..ALPHABET.len());
        out.push(ALPHABET[idx] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// RFC 7677 §3 test vector (SCRAM-SHA-256), username `user`, password
    /// `pencil`, and the documented client/server messages. This proves the
    /// salted-password derivation, client proof and server-signature check all
    /// agree with the published values.
    #[test]
    fn rfc7677_vector_produces_expected_proof_and_signature() {
        let password = SecretString::from("pencil");
        let mut client = ScramClient {
            password: password.clone(),
            client_nonce: "rOprNGfwEbeRWgbNEkqO".to_owned(),
            client_first_bare: "n=user,r=rOprNGfwEbeRWgbNEkqO".to_owned(),
            client_final_without_proof: String::new(),
            username: "user".to_owned(),
            server_signature: None,
        };
        assert_eq!(
            client.client_first_message(),
            "n,,n=user,r=rOprNGfwEbeRWgbNEkqO"
        );

        let server_first = "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,\
                            s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
        let client_final = client.handle_server_first(server_first).expect("first");
        assert_eq!(
            client_final,
            "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,\
             p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );

        let server_final = "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=";
        client.handle_server_final(server_final).expect("server verifies");
    }

    #[test]
    fn escaping_handles_equals_and_comma() {
        assert_eq!(escape_username("a=b,c"), "a=3Db=2Cc");
        assert_eq!(escape_username("admin"), "admin");
    }

    #[test]
    fn a_server_signature_that_does_not_match_is_rejected() {
        let password = SecretString::from("pencil");
        let mut client = ScramClient {
            password,
            client_nonce: "rOprNGfwEbeRWgbNEkqO".to_owned(),
            client_first_bare: "n=user,r=rOprNGfwEbeRWgbNEkqO".to_owned(),
            client_final_without_proof: String::new(),
            username: "user".to_owned(),
            server_signature: None,
        };
        let server_first = "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,\
                            s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
        client.handle_server_first(server_first).expect("first");
        // Flip the signature: a tampered/mismatched server must fail.
        let err = client
            .handle_server_final("v=AAAATRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=")
            .unwrap_err();
        assert_eq!(err, ScramError::ServerSignatureMismatch);
    }

    #[test]
    fn a_server_nonce_that_does_not_extend_ours_is_rejected() {
        let password = SecretString::from("pencil");
        let mut client = ScramClient {
            password,
            client_nonce: "AAAA".to_owned(),
            client_first_bare: "n=user,r=AAAA".to_owned(),
            client_final_without_proof: String::new(),
            username: "user".to_owned(),
            server_signature: None,
        };
        let server_first = "r=ZZZZbbbb,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
        assert_eq!(
            client.handle_server_first(server_first).unwrap_err(),
            ScramError::NonceMismatch
        );
    }

    #[test]
    fn a_zero_iteration_count_is_rejected() {
        let password = SecretString::from("pencil");
        let mut client = ScramClient {
            password,
            client_nonce: "AAAA".to_owned(),
            client_first_bare: "n=user,r=AAAA".to_owned(),
            client_final_without_proof: String::new(),
            username: "user".to_owned(),
            server_signature: None,
        };
        let server_first = "r=AAAAbbbb,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=0";
        assert_eq!(
            client.handle_server_first(server_first).unwrap_err(),
            ScramError::MalformedServerMessage
        );
    }

    #[test]
    fn nonce_is_random_and_ascii() {
        let a = generate_nonce();
        let b = generate_nonce();
        assert_eq!(a.len(), 24);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| c.is_ascii_alphanumeric()));
        assert!(!a.contains(','));
    }
}

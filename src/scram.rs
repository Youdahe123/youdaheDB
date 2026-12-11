//! SCRAM-SHA-256 (RFC 5802, RFC 7677) as two pure state machines, one per
//! side, with no IO: the server feeds them frames and sends what they return
//! (#117).
//!
//! The subset spoken here, stricter than the RFC allows:
//! - no channel binding: the gs2 header is exactly `n,,`. `y,,` (client could
//!   bind but thinks the server can't) is refused too, a deliberate deviation;
//!   so is an authorization identity (`a=`) and any extension (`m=`).
//! - user names are `[A-Za-z0-9_.-]`, 1 to 64 bytes, not starting with `-`, so no saslname escaping
//!   (`=2C`, `=3D`) and no SASLprep is needed; passwords are printable ASCII.
//! - nonces are printable ASCII without `,`; the client's is 18 to 256 bytes.
//!
//! Every comparison of secrets is constant-time. The AuthMessage is built
//! from the exact bytes received, never re-encoded.

use crate::crypto::{
    base64_decode, base64_encode, ct_eq, hmac_sha256, pbkdf2_hmac_sha256, sha256, DIGEST_LEN,
};

pub const MECHANISM: &str = "SCRAM-SHA-256";
/// Fewest iterations a verifier or a server-first may carry (RFC 7677).
pub const MIN_ITERATIONS: u32 = 4096;
/// Most iterations a client will compute: a hostile server can't make it
/// spin for minutes.
pub const MAX_ITERATIONS: u32 = 10_000_000;
const MIN_CLIENT_NONCE: usize = 18;
const MAX_CLIENT_NONCE: usize = 256;
const MAX_NAME: usize = 64;
/// `c=` for gs2 header `n,,`: base64("n,,")
const CBIND_NONE: &str = "biws";

/// Why a handshake failed. Only for tests and logs: the server always
/// answers the client with the same message, whatever the reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthError(pub &'static str);

/// What the server stores for a user: never the password.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verifier {
    pub salt: Vec<u8>,
    pub iterations: u32,
    pub stored_key: [u8; DIGEST_LEN],
    pub server_key: [u8; DIGEST_LEN],
}

impl Verifier {
    /// Derives the verifier (SaltedPassword, then ClientKey's hash and
    /// ServerKey). Runs PBKDF2: as slow as `iterations` makes it.
    pub fn from_password(password: &str, salt: &[u8], iterations: u32) -> Verifier {
        let salted = pbkdf2_hmac_sha256(password.as_bytes(), salt, iterations);
        let client_key = hmac_sha256(&salted, b"Client Key");
        Verifier {
            salt: salt.to_vec(),
            iterations,
            stored_key: sha256(&client_key),
            server_key: hmac_sha256(&salted, b"Server Key"),
        }
    }
}

/// `[A-Za-z0-9_.-]{1,64}`, not starting with `-`
pub fn valid_name(name: &str) -> bool {
    // a leading '-' would read as a flag on the command line
    !name.is_empty()
        && name.len() <= MAX_NAME
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
}

/// Printable ASCII, 8 to 1024 bytes. Checked when a user is added; the
/// handshake itself accepts any password the client holds.
pub fn valid_password(password: &str) -> Result<(), &'static str> {
    if !(8..=1024).contains(&password.len()) {
        return Err("a password is 8 to 1024 characters");
    }
    if !password.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Err("a password is printable ASCII (no accents, emoji or control characters)");
    }
    Ok(())
}

fn valid_nonce(n: &str) -> bool {
    !n.is_empty() && n.bytes().all(|b| (0x21..=0x7e).contains(&b) && b != b',')
}

// `name=value` with the expected one-letter name
fn attr(part: Option<&str>, name: char) -> Result<&str, AuthError> {
    let part = part.ok_or(AuthError("message is missing an attribute"))?;
    let mut chars = part.chars();
    if chars.next() != Some(name) || chars.next() != Some('=') {
        return Err(AuthError("attribute out of order or unknown"));
    }
    Ok(&part[2..])
}

fn xor(a: &[u8; DIGEST_LEN], b: &[u8; DIGEST_LEN]) -> [u8; DIGEST_LEN] {
    let mut out = [0u8; DIGEST_LEN];
    for i in 0..DIGEST_LEN {
        out[i] = a[i] ^ b[i];
    }
    out
}

/// The server's side after the client-first message.
pub struct ServerSession {
    verifier: Verifier,
    // false for an unknown user: finish always fails, after the same work
    known: bool,
    nonce: String,
    // client-first-bare + "," + server-first + ","
    auth_prefix: String,
    user: String,
}

impl ServerSession {
    /// Reads the client-first message. `lookup` gives the user's verifier
    /// and whether the user exists (an unknown user gets a stand-in that
    /// looks the same). `server_nonce` must be fresh and unpredictable.
    /// Returns the session and the server-first message.
    pub fn start(
        client_first: &str,
        lookup: impl FnOnce(&str) -> (Verifier, bool),
        server_nonce: &str,
    ) -> Result<(ServerSession, String), AuthError> {
        let bare = client_first.strip_prefix("n,,").ok_or(AuthError(
            "gs2 header must be \"n,,\" (no channel binding, no authzid)",
        ))?;
        let mut parts = bare.split(',');
        let user = attr(parts.next(), 'n')?;
        let cnonce = attr(parts.next(), 'r')?;
        if parts.next().is_some() {
            return Err(AuthError("extensions are not supported"));
        }
        if !valid_name(user) {
            return Err(AuthError("user name is not allowed"));
        }
        if !valid_nonce(cnonce) || !(MIN_CLIENT_NONCE..=MAX_CLIENT_NONCE).contains(&cnonce.len()) {
            return Err(AuthError("client nonce is malformed"));
        }
        if !valid_nonce(server_nonce) {
            return Err(AuthError("server nonce is malformed"));
        }
        let (verifier, known) = lookup(user);
        let nonce = format!("{cnonce}{server_nonce}");
        let server_first = format!(
            "r={nonce},s={},i={}",
            base64_encode(&verifier.salt),
            verifier.iterations
        );
        let auth_prefix = format!("{bare},{server_first},");
        Ok((
            ServerSession {
                verifier,
                known,
                nonce,
                auth_prefix,
                user: user.to_string(),
            },
            server_first,
        ))
    }

    /// The user the client claims to be.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// Checks the client-final message's proof. On success returns the
    /// server-final message, which proves the server knew the verifier.
    pub fn finish(self, client_final: &str) -> Result<String, AuthError> {
        let proof_at = client_final
            .rfind(",p=")
            .ok_or(AuthError("client-final has no proof"))?;
        let without_proof = &client_final[..proof_at];
        let mut parts = without_proof.split(',');
        let cbind = attr(parts.next(), 'c')?;
        let nonce = attr(parts.next(), 'r')?;
        if parts.next().is_some() {
            return Err(AuthError("extensions are not supported"));
        }
        let proof =
            base64_decode(&client_final[proof_at + 3..]).ok_or(AuthError("proof is not base64"))?;
        // checked together so a mismatch in one doesn't finish sooner
        let cbind_ok = ct_eq(cbind.as_bytes(), CBIND_NONE.as_bytes());
        let nonce_ok = ct_eq(nonce.as_bytes(), self.nonce.as_bytes());
        let proof: [u8; DIGEST_LEN] = proof
            .try_into()
            .map_err(|_| AuthError("proof is not 32 bytes"))?;
        let auth_message = format!("{}{without_proof}", self.auth_prefix);
        let client_signature = hmac_sha256(&self.verifier.stored_key, auth_message.as_bytes());
        let client_key = xor(&proof, &client_signature);
        let proof_ok = ct_eq(&sha256(&client_key), &self.verifier.stored_key);
        if !(cbind_ok & nonce_ok & proof_ok & self.known) {
            return Err(AuthError("authentication failed"));
        }
        let server_signature = hmac_sha256(&self.verifier.server_key, auth_message.as_bytes());
        Ok(format!("v={}", base64_encode(&server_signature)))
    }
}

/// The client's side.
pub struct ClientSession {
    password: String,
    cnonce: String,
    first_bare: String,
    // set by respond: what the server must sign
    expected_server_signature: Option<[u8; DIGEST_LEN]>,
}

impl ClientSession {
    /// `nonce` must be fresh and unpredictable: 18 to 256 printable ASCII
    /// bytes without `,` (24 random bytes in base64 is a good choice).
    pub fn new(user: &str, password: &str, nonce: &str) -> Result<ClientSession, AuthError> {
        if !valid_name(user) {
            return Err(AuthError("user name is not allowed"));
        }
        if !valid_nonce(nonce) || !(MIN_CLIENT_NONCE..=MAX_CLIENT_NONCE).contains(&nonce.len()) {
            return Err(AuthError("client nonce is malformed"));
        }
        Ok(ClientSession {
            password: password.to_string(),
            cnonce: nonce.to_string(),
            first_bare: format!("n={user},r={nonce}"),
            expected_server_signature: None,
        })
    }

    /// The client-first message.
    pub fn first(&self) -> String {
        format!("n,,{}", self.first_bare)
    }

    /// Reads the server-first message and returns the client-final one.
    /// Runs PBKDF2 with the server's iteration count.
    pub fn respond(&mut self, server_first: &str) -> Result<String, AuthError> {
        let password = self.password.clone();
        self.respond_with(server_first, |salt, iterations| {
            Ok(pbkdf2_hmac_sha256(password.as_bytes(), salt, iterations))
        })
    }

    /// [`respond`](Self::respond), with the salted password (PBKDF2 of the
    /// password over the server's salt and count) from `salted`, which
    /// may cache it or refuse the count. Called only for a well-formed
    /// server-first whose count is within 4096..=10,000,000.
    pub fn respond_with(
        &mut self,
        server_first: &str,
        salted: impl FnOnce(&[u8], u32) -> Result<[u8; DIGEST_LEN], AuthError>,
    ) -> Result<String, AuthError> {
        let mut parts = server_first.split(',');
        let nonce = attr(parts.next(), 'r')?;
        let salt = attr(parts.next(), 's')?;
        let iterations = attr(parts.next(), 'i')?;
        if parts.next().is_some() {
            return Err(AuthError("extensions are not supported"));
        }
        if !nonce.starts_with(&self.cnonce)
            || nonce.len() == self.cnonce.len()
            || !valid_nonce(nonce)
        {
            return Err(AuthError("server nonce doesn't extend ours"));
        }
        let salt = base64_decode(salt).ok_or(AuthError("salt is not base64"))?;
        let iterations: u32 = iterations
            .parse()
            .ok()
            .filter(|i| (MIN_ITERATIONS..=MAX_ITERATIONS).contains(i))
            .ok_or(AuthError("iteration count out of range"))?;
        let salted = salted(&salt, iterations)?;
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key = sha256(&client_key);
        let without_proof = format!("c={CBIND_NONE},r={nonce}");
        let auth_message = format!("{},{server_first},{without_proof}", self.first_bare);
        let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
        let proof = xor(&client_key, &client_signature);
        let server_key = hmac_sha256(&salted, b"Server Key");
        self.expected_server_signature = Some(hmac_sha256(&server_key, auth_message.as_bytes()));
        Ok(format!("{without_proof},p={}", base64_encode(&proof)))
    }

    /// Checks the server-final message. Until this returns Ok the server is
    /// not authenticated: a Welcome before it must be treated as an attack.
    pub fn verify(&self, server_final: &str) -> Result<(), AuthError> {
        let expected = self
            .expected_server_signature
            .ok_or(AuthError("server-final before server-first"))?;
        if server_final.starts_with("e=") {
            return Err(AuthError("server reported an error"));
        }
        let sig = server_final
            .strip_prefix("v=")
            .and_then(base64_decode)
            .ok_or(AuthError("server-final is malformed"))?;
        if !ct_eq(&sig, &expected) {
            return Err(AuthError("server signature is wrong: not the real server"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

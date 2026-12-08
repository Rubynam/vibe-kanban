//! Opaque `sst_` API tokens: only their SHA-256 is ever stored.

use std::fmt::Write;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::{TryRngCore, rngs::OsRng};
use secrecy::SecretString;
use sha2::{Digest, Sha256};

pub const SST_PREFIX: &str = "sst_";

/// `sst_` plus 32 bytes from the OS CSPRNG as base64url, 47 characters in all.
pub fn generate() -> SecretString {
    let mut bytes = [0u8; 32];
    OsRng
        .try_fill_bytes(&mut bytes)
        .expect("the OS random source must work");
    format!("{SST_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)).into()
}

/// Lowercase hex SHA-256, as in the config file and `shasum -a 256`.
pub fn sha256_hex(input: &str) -> String {
    hex(&Sha256::digest(input.as_bytes()))
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use secrecy::ExposeSecret;

    use super::*;

    /// CT-U-03
    #[test]
    fn generated_tokens_have_the_documented_shape() {
        let token = generate();
        let token = token.expose_secret();
        let body = token.strip_prefix(SST_PREFIX).unwrap();
        assert_eq!(token.len(), 47);
        assert!(
            body.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        );
        assert_ne!(token, generate().expose_secret());
        // From `printf '%s' sst_dev_local_server_token | shasum -a 256`.
        assert_eq!(
            sha256_hex("sst_dev_local_server_token"),
            "5a1e4fa273657d9b29ecdf986b0acfbdd2895ece08d5f6f255c2afee3903a224"
        );
    }
}

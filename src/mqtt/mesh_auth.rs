//! MeshCore uses an expanded orlp key and a hex signature, not a standard JWT.
use std::{fmt::Write, fs::File, io::Read, path::Path};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Sha512, VerifyingKey, hazmat};
use zeroize::Zeroizing;

pub(super) struct Identity {
    secret: hazmat::ExpandedSecretKey,
    verifying: VerifyingKey,
}

const READ_ERROR: &str = "cannot read MeshCore private key file";
const INVALID_KEY: &str = "expected a 64-byte expanded MeshCore private key in hex";

pub(super) fn load(public: &str, path: &Path) -> Result<Identity, &'static str> {
    // Reject special files (notably FIFOs) before opening; bound the actual read too.
    if !path.is_file() {
        return Err(READ_ERROR);
    }
    let file = File::open(path).map_err(|_| READ_ERROR)?;
    if !file.metadata().map_err(|_| READ_ERROR)?.is_file() {
        return Err(READ_ERROR);
    }
    let mut text = Zeroizing::new(Vec::with_capacity(131));
    file.take(131)
        .read_to_end(&mut text)
        .map_err(|_| READ_ERROR)?;
    parse(public, &text)
}

fn parse(public: &str, text: &[u8]) -> Result<Identity, &'static str> {
    let hex = text
        .strip_suffix(b"\r\n")
        .or_else(|| text.strip_suffix(b"\n"))
        .unwrap_or(text);
    if hex.len() != 128 || !hex.iter().all(u8::is_ascii_hexdigit) {
        return Err(INVALID_KEY);
    }
    let mut bytes = Zeroizing::new([0u8; 64]);
    for (byte, pair) in bytes.iter_mut().zip(hex.as_chunks::<2>().0) {
        let digits = str::from_utf8(pair).map_err(|_| INVALID_KEY)?;
        *byte = u8::from_str_radix(digits, 16).map_err(|_| INVALID_KEY)?;
    }
    // orlp stores a clamped scalar followed by a secret nonce prefix. Don't let
    // dalek silently clamp a malformed key. The prefix must come from a trusted
    // key export: the public key check alone cannot authenticate that half.
    if bytes[0] & 7 != 0 || bytes[31] & 0xc0 != 0x40 {
        return Err(INVALID_KEY);
    }
    let secret = hazmat::ExpandedSecretKey::from_bytes(&bytes);
    let verifying = VerifyingKey::from(&secret);
    if bytes[32..] == [0; 32] || bytes[32..] == verifying.to_bytes() {
        return Err(INVALID_KEY);
    }
    if !upper_hex(verifying.as_bytes()).eq_ignore_ascii_case(public) {
        return Err("MeshCore private key does not match public key");
    }
    Ok(Identity { secret, verifying })
}

fn upper_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(hex, "{byte:02X}").expect("writing to String is infallible");
    }
    hex
}

impl Identity {
    pub(super) fn token(&self, audience: &str, unix_seconds: u64) -> Result<String, &'static str> {
        let exp = unix_seconds
            .checked_add(86_400)
            .ok_or("invalid MeshCore expiration")?;
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"Ed25519","typ":"JWT"}"#);
        let key = upper_hex(self.verifying.as_bytes());
        let aud = serde_json::to_string(audience).map_err(|_| "invalid MeshCore audience")?;
        // Preserve the observer's JSON.stringify property order.
        let payload =
            format!(r#"{{"publicKey":"{key}","aud":{aud},"iat":{unix_seconds},"exp":{exp}}}"#);
        let input = format!("{header}.{}", URL_SAFE_NO_PAD.encode(payload));
        // raw_sign must only receive the verifying key derived from this same
        // expanded secret, never a caller-supplied public key.
        let signature = hazmat::raw_sign::<Sha512>(&self.secret, input.as_bytes(), &self.verifying);
        Ok(format!("{input}.{}", upper_hex(&signature.to_bytes())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Public test material only: RFC 8032 §7.1 TEST 1, expanded in orlp format.
    const KEY: &str = concat!(
        "307C83864F2833CB427A2EF1C00A013CFDFF2768D980C0A3A520F006904DE94F",
        "9B4F0AFE280B746A778684E75442502057B7473A03F08F96F5A38E9287E01F8F",
    );
    const PUBLIC: &str = "D75A980182B10AB7D54BFED3C964073A0EE172F3DAA62325AF021A68F707511A";

    #[test]
    fn matches_meshcore_decoder() {
        // @michaelhart/meshcore-decoder 0.4.0: Utils.derivePublicKey(KEY), then
        // createAuthToken({publicKey,aud:'observer.example',iat:1700000000,exp:1700086400}, KEY, publicKey).
        let identity = parse(PUBLIC, KEY.as_bytes()).unwrap();
        assert_eq!(
            identity.token("observer.example", 1_700_000_000).unwrap(),
            concat!(
                "eyJhbGciOiJFZDI1NTE5IiwidHlwIjoiSldUIn0.",
                "eyJwdWJsaWNLZXkiOiJENzVBOTgwMTgyQjEwQUI3RDU0QkZFRDNDOTY0MDczQTBFRTE3MkYz",
                "REFBNjIzMjVBRjAyMUE2OEY3MDc1MTFBIiwiYXVkIjoib2JzZXJ2ZXIuZXhhbXBsZSIsImlh",
                "dCI6MTcwMDAwMDAwMCwiZXhwIjoxNzAwMDg2NDAwfQ.",
                "55EF7BA775787859A2D2BB9ADBCF69ACFA2085BE67B167BB49189FD5FE4BCD7C",
                "7873E3DD66AFCC5A42E2D94F71530E59114ACC4D302F081FAEC5648319E3920B",
            )
        );
        assert!(identity.token("observer.example", u64::MAX).is_err());
    }

    #[test]
    fn rejects_malformed_or_mismatched_keys() {
        for suffix in ["\n", "\r\n"] {
            assert!(parse(PUBLIC, format!("{KEY}{suffix}").as_bytes()).is_ok());
        }
        assert!(parse(&"0".repeat(64), KEY.as_bytes()).is_err());
        for invalid in [
            KEY[..126].to_string(),
            format!("{KEY}\n\n"),
            format!("+0{}", &KEY[2..]),
            "0".repeat(128),
            format!("{}{PUBLIC}", &KEY[..64]),
            format!("{}{}", &KEY[..64], "0".repeat(64)),
        ] {
            assert!(matches!(
                parse(PUBLIC, invalid.as_bytes()),
                Err(INVALID_KEY)
            ));
        }
        assert!(load(PUBLIC, Path::new(".")).is_err());
    }
}

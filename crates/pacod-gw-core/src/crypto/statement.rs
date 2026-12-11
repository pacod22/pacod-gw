//! Statements the gateway signs for tool servers: who a call is made for (`crate::people`).
//!
//! A statement is a JWT signed with Ed25519. The signing key is derived from the key-encryption
//! key (`PGW_KEK`), so every instance signs with the same one and none is configured. The public
//! keys are served as a key set: the current key's, and those of the previous key-encryption keys
//! that are still configured, so that a rotation refuses no statement on its way.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use ring::signature::{Ed25519KeyPair, KeyPair};
use ring::{digest, hkdf};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::envelope::Kek;

/// What the keys are derived for. Raised with the kind of key.
const SALT: &[u8] = b"pacod-gw user statements v1";
/// The type in a statement's header: a token of another kind is no statement.
const TYP: &str = "pacod-gw-user+jwt";
/// Bytes of the public key's hash that name it.
const KID_BYTES: usize = 12;

pub struct Signer {
    kid: String,
    pair: Ed25519KeyPair,
}

impl Signer {
    pub fn new(kek: &Kek) -> Self {
        let mut seed = Zeroizing::new([0u8; 32]);
        kek.prk(SALT)
            .expand(&[b"ed25519"], hkdf::HKDF_SHA256)
            .and_then(|okm| okm.fill(seed.as_mut_slice()))
            .expect("32 bytes are within what HKDF-SHA256 gives");
        let pair = Ed25519KeyPair::from_seed_unchecked(seed.as_slice()).expect("a seed is 32 bytes");
        let kid = B64.encode(&digest::digest(&digest::SHA256, pair.public_key().as_ref()).as_ref()[..KID_BYTES]);
        Self { kid, pair }
    }

    /// The public key, as a JSON Web Key.
    fn jwk(&self) -> Value {
        json!({ "kty": "OKP", "crv": "Ed25519", "use": "sig", "alg": "EdDSA", "kid": self.kid,
                "x": B64.encode(self.pair.public_key().as_ref()) })
    }

    pub fn sign(&self, claims: &Value) -> String {
        let header = json!({ "alg": "EdDSA", "typ": TYP, "kid": self.kid });
        let signed = format!("{}.{}", B64.encode(header.to_string()), B64.encode(claims.to_string()));
        let signature = B64.encode(self.pair.sign(signed.as_bytes()).as_ref());
        format!("{signed}.{signature}")
    }
}

/// The public keys of statements, for who checks them.
pub fn key_set(keks: &[Kek]) -> Value {
    json!({ "keys": keks.iter().map(|k| Signer::new(k).jwk()).collect::<Vec<_>>() })
}

#[cfg(test)]
mod tests {
    use ring::signature::{ED25519, UnparsedPublicKey};

    use super::*;

    fn part(token: &str, n: usize) -> Vec<u8> {
        B64.decode(token.split('.').nth(n).unwrap()).unwrap()
    }

    #[test]
    fn a_statement_is_signed_with_the_key_the_set_names() {
        let (new, old) = (Kek::new("k2", [8; 32]), Kek::new("k1", [7; 32]));
        let set = key_set(&[new.clone(), old.clone()]);
        assert_eq!(set["keys"].as_array().unwrap().len(), 2);
        for kek in [&new, &old] {
            let token = Signer::new(kek).sign(&json!({ "sub": "usr_1" }));
            let header: Value = serde_json::from_slice(&part(&token, 0)).unwrap();
            assert_eq!((header["typ"].as_str(), header["alg"].as_str()), (Some(TYP), Some("EdDSA")));
            let jwk = set["keys"].as_array().unwrap().iter().find(|k| k["kid"] == header["kid"]).unwrap();
            let key = UnparsedPublicKey::new(&ED25519, B64.decode(jwk["x"].as_str().unwrap()).unwrap());
            let signed = token.rsplit_once('.').unwrap().0;
            key.verify(signed.as_bytes(), &part(&token, 2)).unwrap();
            assert!(key.verify(b"another", &part(&token, 2)).is_err());
            assert_eq!(serde_json::from_slice::<Value>(&part(&token, 1)).unwrap(), json!({ "sub": "usr_1" }));
        }
        // The same on every instance.
        assert_eq!(key_set(std::slice::from_ref(&new)), json!({ "keys": [set["keys"][0]] }));
    }
}

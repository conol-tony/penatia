//! Common wire operations for the gateway and native devices. See docs/device-*.md.
pub mod release;

pub use hmac::Mac;
use hmac::{Hmac, KeyInit};
pub use p256::{PublicKey, SecretKey};
use p256::{ecdh::diffie_hellman, elliptic_curve::sec1::ToEncodedPoint};
use sha2::Sha256;

pub const MAX_LINE: usize = 1024;

pub fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn ephemeral() -> SecretKey {
    loop {
        if let Ok(secret) = SecretKey::from_slice(&rand::random::<[u8; 32]>()) {
            return secret;
        }
    }
}

pub fn point(private: &SecretKey) -> String {
    hex::encode(&private.public_key().to_encoded_point(false).as_bytes()[1..])
}

pub fn public_key(point: &str) -> Option<PublicKey> {
    if !is_hex(point, 128) {
        return None;
    }
    let mut encoded = [4u8; 65];
    hex::decode_to_slice(point, &mut encoded[1..]).ok()?;
    PublicKey::from_sec1_bytes(&encoded).ok()
}

pub fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 64
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
}

fn mac(key: &[u8], data: &[u8]) -> Hmac<Sha256> {
    let mut h = Hmac::new_from_slice(key).expect("HMAC accepts any key size");
    h.update(data);
    h
}

/// HKDF-SHA256, one output block with the complete unsigned offer as info.
pub fn credential(private: &SecretKey, peer: &PublicKey, id: &str, offer: &str) -> String {
    let secret = diffie_hellman(private.to_nonzero_scalar(), peer.as_affine());
    let prk = mac(id.as_bytes(), secret.raw_secret_bytes())
        .finalize()
        .into_bytes();
    let mut expand = mac(&prk, offer.as_bytes());
    expand.update(&[1]);
    hex::encode(expand.finalize().into_bytes())
}

pub fn tag(key: &str, data: &str) -> String {
    hex::encode(mac(key.as_bytes(), data.as_bytes()).finalize().into_bytes())
}

pub fn verified(key: &str, data: &str, tag: &str) -> bool {
    is_hex(tag, 64)
        && hex::decode(tag).is_ok_and(|bytes| {
            mac(key.as_bytes(), data.as_bytes())
                .verify_slice(&bytes)
                .is_ok()
        })
}

pub fn record(key: &str, nonces: &str, dir: char, seq: u32, data: &[u8]) -> Hmac<Sha256> {
    let mut h = Hmac::new_from_slice(key.as_bytes()).expect("HMAC accepts any key size");
    h.update(format!("P1{dir}{nonces}{seq:08x}").as_bytes());
    h.update(data);
    h
}

//! Encryption between the browser and this server, on top of HTTPS.
//!
//! A tunnel such as cloudflared ends TLS at the provider's edge, so without
//! this layer the provider sees every keystroke, all terminal output, file
//! contents and the login password in plain text.
//!
//! Both sides turn the password into two unrelated 32 byte values with HKDF:
//! - "auth" is sent to /api/login instead of the password,
//! - "enc" never leaves either side and is the root of all encryption keys.
//! Knowing "auth" does not reveal "enc". This only holds if the password is
//! hard to guess, as the generated one is: HKDF is fast, so a weak password
//! could be brute forced from "auth".
//!
//! Every WebSocket connection starts with a 32 byte random nonce from each
//! side (server first, both in plain text). Session keys are
//! HKDF(enc, salt = client nonce || server nonce), one per direction, so each
//! connection has fresh keys and a recorded connection cannot be replayed into
//! a new one. After that every message is AES-256-GCM with a per direction
//! counter as the nonce. WebSocket delivers in order, so the counter is
//! implicit, and a dropped, reordered or replayed message fails to decrypt.

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use hkdf::Hkdf;
use sha2::Sha256;

const SALT: &[u8] = b"livetty v1";
pub const NONCE_LEN: usize = 32;

fn hkdf(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    Hkdf::<Sha256>::new(Some(salt), ikm)
        .expand(info, &mut out)
        .expect("32 bytes is a valid HKDF length");
    out
}

/// What the browser sends to /api/login, as lowercase hex.
pub fn auth_token(password: &str) -> String {
    hkdf(password.as_bytes(), SALT, b"auth")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Root key for all session keys.
pub fn master_key(password: &str) -> [u8; 32] {
    hkdf(password.as_bytes(), SALT, b"enc")
}

/// One direction of an encrypted connection.
pub struct Channel {
    cipher: Aes256Gcm,
    counter: u64,
}

impl Channel {
    fn new(key: [u8; 32]) -> Self {
        Channel {
            cipher: Aes256Gcm::new(&Key::<Aes256Gcm>::from(key)),
            counter: 0,
        }
    }

    fn next_nonce(&mut self) -> Nonce<aes_gcm::aead::consts::U12> {
        let mut n = [0u8; 12];
        n[4..].copy_from_slice(&self.counter.to_be_bytes());
        self.counter += 1;
        Nonce::from(n)
    }

    pub fn seal(&mut self, plain: &[u8]) -> Vec<u8> {
        let nonce = self.next_nonce();
        self.cipher.encrypt(&nonce, plain).expect("AES-GCM encryption cannot fail")
    }

    /// None if the message was not sealed with the matching key and counter.
    pub fn open(&mut self, sealed: &[u8]) -> Option<Vec<u8>> {
        let nonce = self.next_nonce();
        self.cipher.decrypt(&nonce, sealed).ok()
    }
}

/// (server to client, client to server) channels for one connection.
pub fn session(master: &[u8; 32], client_nonce: &[u8], server_nonce: &[u8]) -> (Channel, Channel) {
    let salt = [client_nonce, server_nonce].concat();
    (
        Channel::new(hkdf(master, &salt, b"s2c")),
        Channel::new(hkdf(master, &salt, b"c2s")),
    )
}

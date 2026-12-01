//! Chiffrement symétrique des secrets stockés (mots de passe root des services...).
//! Format : base64(nonce(12) || ciphertext). Clé = SHA-256(APP_KEY).
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use rand::RngCore;
use sha2::{Digest, Sha256};

fn cipher(app_key: &str) -> ChaCha20Poly1305 {
    let key = Sha256::digest(app_key.as_bytes());
    ChaCha20Poly1305::new_from_slice(&key).expect("clé 32 octets")
}

pub fn encrypt(app_key: &str, plain: &str) -> String {
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = cipher(app_key).encrypt(Nonce::from_slice(&nonce), plain.as_bytes()).expect("chiffrement");
    let mut out = nonce.to_vec();
    out.extend(ct);
    base64::engine::general_purpose::STANDARD.encode(out)
}

pub fn decrypt(app_key: &str, enc: &str) -> Option<String> {
    let raw = base64::engine::general_purpose::STANDARD.decode(enc).ok()?;
    if raw.len() < 13 {
        return None;
    }
    let (n, ct) = raw.split_at(12);
    let pt = cipher(app_key).decrypt(Nonce::from_slice(n), ct).ok()?;
    String::from_utf8(pt).ok()
}

/// Mot de passe aléatoire robuste (lettres, chiffres, quelques symboles sûrs pour shell/cloud-init).
pub fn random_password(len: usize) -> String {
    const CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789@%+=_";
    let mut rng = rand::thread_rng();
    let mut s: String = (0..len).map(|_| CHARS[(rng.next_u32() as usize) % CHARS.len()] as char).collect();
    // garantit au moins un chiffre et une majuscule
    s.replace_range(0..1, "K");
    s.push('7');
    s
}

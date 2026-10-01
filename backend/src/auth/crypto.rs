use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit},
};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone)]
pub(crate) struct EncryptionKey(pub(super) [u8; 32]);

impl Drop for EncryptionKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

pub(super) fn random_bytes<const N: usize>() -> [u8; N] {
    rand::random()
}

pub(crate) fn is_encrypted(value: &Value) -> bool {
    value.is_object()
        && (value.get("_enc").and_then(Value::as_bool) == Some(true)
            || value.get("iv").is_some()
            || value.get("ct").is_some())
}

pub(super) fn validate_envelope(value: &Value) -> Result<(Vec<u8>, Vec<u8>)> {
    let iv = hex::decode(
        value
            .get("iv")
            .and_then(Value::as_str)
            .context("Encrypted payload has no nonce")?,
    )
    .context("Invalid encrypted nonce")?;
    let ciphertext = hex::decode(
        value
            .get("ct")
            .and_then(Value::as_str)
            .context("Encrypted payload has no ciphertext")?,
    )
    .context("Invalid encrypted ciphertext")?;
    if iv.len() != 12 || ciphertext.len() < 16 {
        bail!("Invalid AES-GCM payload length");
    }
    Ok((iv, ciphertext))
}

pub(super) fn encrypt_bytes(plaintext: &[u8], key: &EncryptionKey) -> Result<Value> {
    let iv = random_bytes::<12>();
    let cipher =
        Aes256Gcm::new_from_slice(&key.0).map_err(|_| anyhow!("Invalid encryption key"))?;
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&iv), plaintext)
        .map_err(|_| anyhow!("AES-GCM encryption failed"))?;
    Ok(json!({"_enc":true,"iv":hex::encode(iv),"ct":hex::encode(ciphertext)}))
}

pub(super) fn decrypt_bytes(value: &Value, key: &EncryptionKey) -> Result<Zeroizing<Vec<u8>>> {
    let (iv, ciphertext) = validate_envelope(value)?;
    let cipher =
        Aes256Gcm::new_from_slice(&key.0).map_err(|_| anyhow!("Invalid encryption key"))?;
    cipher
        .decrypt(Nonce::from_slice(&iv), ciphertext.as_slice())
        .map(Zeroizing::new)
        .map_err(|_| anyhow!("Encrypted data is corrupted or the key is incorrect"))
}

pub(crate) fn encrypt_value(value: &Value, key: &EncryptionKey) -> Result<Value> {
    let bytes = Zeroizing::new(serde_json::to_vec(value)?);
    encrypt_bytes(&bytes, key)
}

pub(crate) fn decrypt_value(value: Value, key: &EncryptionKey) -> Result<Value> {
    if !is_encrypted(&value) {
        return Ok(value);
    }
    serde_json::from_slice(&decrypt_bytes(&value, key)?).context("Invalid JSON in encrypted data")
}

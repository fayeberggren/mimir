use super::crypto::{EncryptionKey, encrypt_bytes, is_encrypted, random_bytes, validate_envelope};
use anyhow::{Context, Result, bail};
use pbkdf2::pbkdf2_hmac;
use serde_json::{Value, json};
use sha2::Sha256;
use std::{fs, path::Path};

// Existing credentials use this marker, including files from before the rename.
pub(super) const SENTINEL: &str = "ctrlpanel-v1-auth-ok";
pub(super) const LEGACY_ITERATIONS: u32 = 310_000;
pub(super) const DEFAULT_ITERATIONS: u32 = 600_000;

#[derive(Clone)]
pub(super) struct Kdf {
    pub(super) salt: Vec<u8>,
    pub(super) iterations: u32,
}

impl Kdf {
    pub(super) fn fresh() -> Self {
        Self {
            salt: random_bytes::<32>().to_vec(),
            iterations: DEFAULT_ITERATIONS,
        }
    }

    pub(super) fn parse(root: &Value) -> Result<Self> {
        let metadata = root.get("kdf").filter(|v| v.is_object());
        let (salt, iterations) = if let Some(kdf) = metadata {
            if kdf.get("type").and_then(Value::as_str).unwrap_or("pbkdf2") != "pbkdf2"
                || kdf.get("hash").and_then(Value::as_str).unwrap_or("sha256") != "sha256"
            {
                bail!("Unsupported password key derivation algorithm");
            }
            (
                kdf.get("salt")
                    .and_then(Value::as_str)
                    .or_else(|| root.get("salt").and_then(Value::as_str)),
                kdf.get("iterations")
                    .and_then(Value::as_u64)
                    .unwrap_or(LEGACY_ITERATIONS as u64),
            )
        } else {
            (
                root.get("salt").and_then(Value::as_str),
                LEGACY_ITERATIONS as u64,
            )
        };
        // Reject malformed metadata rather than permitting a credential reset.
        if !(1..=10_000_000).contains(&iterations) {
            bail!("Invalid password key derivation iteration count");
        }
        let salt = hex::decode(salt.context("Password salt is missing")?)
            .context("Invalid password salt")?;
        if salt.is_empty() || salt.len() > 1024 {
            bail!("Invalid password salt length");
        }
        Ok(Self {
            salt,
            iterations: iterations as u32,
        })
    }

    pub(super) fn metadata(&self) -> Value {
        json!({"type":"pbkdf2", "hash":"sha256", "iterations":self.iterations,
            "salt":hex::encode(&self.salt)})
    }

    pub(super) fn derive(&self, password: &str) -> EncryptionKey {
        let mut key = EncryptionKey([0; 32]);
        pbkdf2_hmac::<Sha256>(password.as_bytes(), &self.salt, self.iterations, &mut key.0);
        key
    }
}

#[derive(Clone)]
pub(super) struct Credentials {
    pub(super) kdf: Kdf,
    pub(super) sentinel: Value,
    pub(super) needs_cleanup: bool,
}

pub(super) fn read_credentials(path: &Path) -> Result<Option<Credentials>> {
    let credentials = match fs::read(path) {
        Ok(bytes) => {
            let root: Value = serde_json::from_slice(&bytes)
                .with_context(|| format!("Invalid authentication file {}", path.display()))?;
            if !root.is_object() || !root.get("sentinel").is_some_and(is_encrypted) {
                bail!("Authentication file is missing its encrypted password marker");
            }
            validate_envelope(&root["sentinel"])?;
            Some(Credentials {
                kdf: Kdf::parse(&root)?,
                sentinel: root["sentinel"].clone(),
                needs_cleanup: root.get("version").and_then(Value::as_u64) != Some(2)
                    || root.get("aesKey").is_some()
                    || root.get("salt").is_some(),
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).context("Cannot read authentication file"),
    };
    Ok(credentials)
}

pub(super) fn credential_record(kdf: &Kdf, key: &EncryptionKey) -> Result<Value> {
    Ok(
        json!({"version":2,"kdf":kdf.metadata(),"sentinel":encrypt_bytes(SENTINEL.as_bytes(), key)?}),
    )
}

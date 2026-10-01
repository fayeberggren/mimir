mod credentials;
mod crypto;
mod http;
mod persistence;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use crypto::is_encrypted;
pub(crate) use crypto::{EncryptionKey, decrypt_value, encrypt_value};
pub use http::routes;

use crate::{http::ApiError, storage};
use anyhow::{Context, Result, bail};
use axum::http::HeaderMap;
use credentials::{
    Credentials, DEFAULT_ITERATIONS, Kdf, SENTINEL, credential_record, read_credentials,
};
use crypto::{decrypt_bytes, random_bytes};
use persistence::{commit_rotation, recover_rotation, rotation_path};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

const SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const REAUTH_TTL: Duration = Duration::from_secs(5 * 60);
const FAILURE_WINDOW: Duration = Duration::from_secs(60);

struct Reauth {
    session: String,
    expires: Instant,
}

#[derive(Default)]
struct AuthState {
    credentials: Option<Credentials>,
    key: Option<EncryptionKey>,
    sessions: HashMap<String, Instant>,
    reauth: HashMap<String, Reauth>,
    failures: VecDeque<Instant>,
    unavailable: bool,
}

pub struct AuthStore {
    path: PathBuf,
    inner: Mutex<AuthState>,
}

pub(crate) struct VerifiedPassword {
    pub key: EncryptionKey,
    upgrade: Option<(Kdf, EncryptionKey)>,
    needs_cleanup: bool,
}

impl AuthStore {
    pub fn new(path: PathBuf) -> Result<Self> {
        // Complete an interrupted rotation before deciding which password unlocks it.
        recover_rotation(&rotation_path(&path))?;
        let credentials = read_credentials(&path)?;
        Ok(Self {
            path,
            inner: Mutex::new(AuthState {
                credentials,
                ..AuthState::default()
            }),
        })
    }

    pub fn is_setup(&self) -> bool {
        self.inner.lock().unwrap().credentials.is_some()
    }

    pub fn kdf_metadata(&self) -> Value {
        self.inner.lock().unwrap().credentials.as_ref().map_or_else(
            || json!({"type":"pbkdf2", "hash":"sha256", "iterations":DEFAULT_ITERATIONS,"salt":""}),
            |credentials| credentials.kdf.metadata(),
        )
    }

    pub fn setup_password(&self, password: &str) -> Result<()> {
        if password.is_empty() {
            bail!("Password is required");
        }
        if self.is_setup() {
            bail!("Password already set");
        }
        let kdf = Kdf::fresh();
        let key = kdf.derive(password);
        let record = credential_record(&kdf, &key)?;
        let mut state = self.inner.lock().unwrap();
        if state.credentials.is_some() {
            bail!("Password already set");
        }
        storage::write_json(&self.path, &record)?;
        state.credentials = Some(Credentials {
            kdf,
            sentinel: record["sentinel"].clone(),
            needs_cleanup: false,
        });
        state.key = Some(key);
        Ok(())
    }

    pub(crate) fn verify_password(
        &self,
        password: &str,
        upgrade: bool,
    ) -> Result<Option<VerifiedPassword>> {
        let credentials = {
            let state = self.inner.lock().unwrap();
            if state.unavailable {
                bail!("Authentication storage needs recovery; restart Mimir");
            }
            state.credentials.clone()
        };
        let Some(credentials) = credentials else {
            return Ok(None);
        };
        let key = credentials.kdf.derive(password);
        let Ok(marker) = decrypt_bytes(&credentials.sentinel, &key) else {
            return Ok(None);
        };
        if !bool::from(marker.as_slice().ct_eq(SENTINEL.as_bytes())) {
            return Ok(None);
        }
        // Preserve stronger existing KDF settings rather than downgrading them.
        let next = if upgrade && credentials.kdf.iterations < DEFAULT_ITERATIONS {
            let kdf = Kdf::fresh();
            let key = kdf.derive(password);
            Some((kdf, key))
        } else {
            None
        };
        Ok(Some(VerifiedPassword {
            key,
            upgrade: next,
            needs_cleanup: credentials.needs_cleanup,
        }))
    }

    pub(crate) fn complete_login(
        &self,
        verified: VerifiedPassword,
        files: Vec<(PathBuf, Value)>,
    ) -> Result<()> {
        if let Some((kdf, key)) = verified.upgrade {
            let record = credential_record(&kdf, &key)?;
            let mut replacements = files
                .into_iter()
                .map(|(path, plaintext)| {
                    encrypt_value(&plaintext, &key).map(|envelope| (path, envelope))
                })
                .collect::<Result<Vec<_>>>()?;
            // The authentication marker changes last. The journal makes partial renames recoverable.
            replacements.push((self.path.clone(), record.clone()));
            if let Err(error) = commit_rotation(&rotation_path(&self.path), replacements) {
                let mut state = self.inner.lock().unwrap();
                state.unavailable = true;
                state.key = None;
                return Err(error);
            }
            let mut state = self.inner.lock().unwrap();
            state.credentials = Some(Credentials {
                kdf,
                sentinel: record["sentinel"].clone(),
                needs_cleanup: false,
            });
            state.key = Some(key);
        } else {
            if verified.needs_cleanup {
                let kdf = self
                    .inner
                    .lock()
                    .unwrap()
                    .credentials
                    .as_ref()
                    .context("Password is not set")?
                    .kdf
                    .clone();
                let record = credential_record(&kdf, &verified.key)?;
                storage::write_json(&self.path, &record)?;
                let mut state = self.inner.lock().unwrap();
                let credentials = state.credentials.as_mut().context("Password is not set")?;
                credentials.sentinel = record["sentinel"].clone();
                credentials.needs_cleanup = false;
            }
            self.inner.lock().unwrap().key = Some(verified.key);
        }
        Ok(())
    }

    pub(crate) fn needs_upgrade(verified: &VerifiedPassword) -> bool {
        verified.upgrade.is_some()
    }

    pub(crate) fn unlocked_key(&self) -> Result<EncryptionKey> {
        let state = self.inner.lock().unwrap();
        if state.unavailable {
            bail!("Authentication storage needs recovery; restart Mimir");
        }
        state.key.clone().context("No encryption key loaded")
    }

    pub fn create_session(&self) -> Result<String> {
        let mut state = self.inner.lock().unwrap();
        if state.key.is_none() || state.unavailable {
            bail!("Not authenticated");
        }
        prune_sessions(&mut state);
        let token = hex::encode(random_bytes::<32>());
        state.sessions.insert(token.clone(), Instant::now());
        Ok(token)
    }

    pub fn validate_session(&self, token: &str) -> bool {
        let mut state = self.inner.lock().unwrap();
        prune_sessions(&mut state);
        !state.unavailable && state.key.is_some() && state.sessions.contains_key(token)
    }

    pub fn require_session(&self, headers: &HeaderMap) -> Result<String, ApiError> {
        let token = extract_session_token(headers);
        if !self.validate_session(&token) {
            return Err(ApiError::unauthorized("Not authenticated"));
        }
        Ok(token)
    }

    pub fn logout(&self, token: &str) {
        let mut state = self.inner.lock().unwrap();
        state.sessions.remove(token);
        state.reauth.retain(|_, reauth| reauth.session != token);
    }

    pub fn issue_reauth(&self, session: &str) -> Result<String> {
        let mut state = self.inner.lock().unwrap();
        prune_sessions(&mut state);
        if !state.sessions.contains_key(session) || state.unavailable {
            bail!("Not authenticated");
        }
        let token = hex::encode(random_bytes::<32>());
        state.reauth.insert(
            token.clone(),
            Reauth {
                session: session.to_owned(),
                expires: Instant::now() + REAUTH_TTL,
            },
        );
        Ok(token)
    }

    pub fn consume_reauth(&self, session: &str, token: &str) -> bool {
        let mut state = self.inner.lock().unwrap();
        prune_sessions(&mut state);
        if !state.sessions.contains_key(session) || state.unavailable {
            return false;
        }
        let matches = state
            .reauth
            .get(token)
            .is_some_and(|reauth| reauth.session == session);
        if matches {
            state.reauth.remove(token);
        }
        matches
    }

    pub(crate) fn check_login_limit(&self, limit: i64) -> bool {
        let mut state = self.inner.lock().unwrap();
        prune_failures(&mut state.failures);
        state.failures.len() >= limit.max(1) as usize
    }

    pub(crate) fn record_failure(&self) {
        let mut state = self.inner.lock().unwrap();
        prune_failures(&mut state.failures);
        state.failures.push_back(Instant::now());
    }

    pub(crate) fn clear_failures(&self) {
        self.inner.lock().unwrap().failures.clear();
    }

    #[cfg(test)]
    pub(crate) fn password_fixture(path: PathBuf, password: &str, iterations: u32) -> Self {
        let kdf = Kdf {
            salt: vec![0x31; 32],
            iterations,
        };
        let key = kdf.derive(password);
        storage::write_json(&path, &credential_record(&kdf, &key).unwrap()).unwrap();
        let store = Self::new(path).unwrap();
        store.inner.lock().unwrap().key = Some(key);
        store
    }
}

fn prune_failures(failures: &mut VecDeque<Instant>) {
    let now = Instant::now();
    while failures
        .front()
        .is_some_and(|attempt| now.duration_since(*attempt) >= FAILURE_WINDOW)
    {
        failures.pop_front();
    }
}

fn prune_sessions(state: &mut AuthState) {
    let now = Instant::now();
    state
        .sessions
        .retain(|_, created| now.duration_since(*created) < SESSION_TTL);
    state
        .reauth
        .retain(|_, reauth| reauth.expires > now && state.sessions.contains_key(&reauth.session));
}

pub fn extract_session_token(headers: &HeaderMap) -> String {
    if let Some(value) = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        && let Some((scheme, token)) = value.split_once(char::is_whitespace)
        && scheme.eq_ignore_ascii_case("bearer")
        && !token.trim().is_empty()
    {
        return token.trim().to_owned();
    }
    headers
        .get("x-session-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_owned()
}

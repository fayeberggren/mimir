use super::credentials::LEGACY_ITERATIONS;
use super::crypto::{decrypt_bytes, encrypt_bytes};
use super::persistence::{RotationEntry, RotationJournal};
use super::*;
use std::fs;

#[test]
fn openssl_compatible_pbkdf2_and_gcm_vectors() {
    let key = Kdf {
        salt: b"salt".to_vec(),
        iterations: 1,
    }
    .derive("password");
    assert_eq!(
        hex::encode(key.0),
        "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
    );
    let envelope = json!({"_enc":true,"iv":"000000000000000000000000",
            "ct":"cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919"});
    assert_eq!(
        *decrypt_bytes(&envelope, &EncryptionKey([0; 32])).unwrap(),
        vec![0; 16]
    );
    let mut invalid_nonce = envelope.clone();
    invalid_nonce["iv"] = json!("00");
    assert!(decrypt_bytes(&invalid_nonce, &EncryptionKey([0; 32])).is_err());
    assert!(decrypt_bytes(&envelope, &EncryptionKey([1; 32])).is_err());
    let empty = encrypt_bytes(&[], &key).unwrap();
    assert!(decrypt_bytes(&empty, &key).unwrap().is_empty());
}

#[test]
fn malformed_credentials_cannot_be_reset() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("auth.json");
    fs::write(&path, b"{broken").unwrap();
    assert!(AuthStore::new(path.clone()).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"{broken");
    storage::write_json(
        &path,
        &json!({"salt":"gg","sentinel":{"iv":"00","ct":"00"}}),
    )
    .unwrap();
    assert!(AuthStore::new(path).is_err());
}

#[test]
fn legacy_top_level_salt_authenticates_and_scrubs_embedded_key() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("auth.json");
    let kdf = Kdf {
        salt: vec![0x19; 32],
        iterations: LEGACY_ITERATIONS,
    };
    let key = kdf.derive("legacy-password");
    storage::write_json(
        &path,
        &json!({
            "salt": hex::encode(&kdf.salt),
            "aesKey": hex::encode(key.0),
            "sentinel": encrypt_bytes(SENTINEL.as_bytes(), &key).unwrap(),
        }),
    )
    .unwrap();
    let auth = AuthStore::new(path.clone()).unwrap();
    let verified = auth
        .verify_password("legacy-password", false)
        .unwrap()
        .unwrap();
    auth.complete_login(verified, Vec::new()).unwrap();
    let cleaned: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(cleaned["version"], 2);
    assert_eq!(cleaned["kdf"]["iterations"], LEGACY_ITERATIONS);
    assert!(cleaned.get("aesKey").is_none());
    assert!(cleaned.get("salt").is_none());
}

#[test]
fn sessions_expire_and_reauth_is_bound_to_one_session_and_use() {
    let directory = tempfile::tempdir().unwrap();
    let auth = AuthStore::password_fixture(directory.path().join("auth.json"), "secret", 1);
    let first = auth.create_session().unwrap();
    let second = auth.create_session().unwrap();
    let reauth = auth.issue_reauth(&first).unwrap();
    assert!(!auth.consume_reauth(&second, &reauth));
    assert!(auth.consume_reauth(&first, &reauth));
    assert!(!auth.consume_reauth(&first, &reauth));
    let revoked_reauth = auth.issue_reauth(&second).unwrap();
    auth.logout(&second);
    assert!(!auth.validate_session(&second));
    assert!(!auth.consume_reauth(&second, &revoked_reauth));
    auth.inner
        .lock()
        .unwrap()
        .sessions
        .insert(first.clone(), Instant::now() - SESSION_TTL);
    assert!(!auth.validate_session(&first));
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "bEaReR   abc123  ".parse().unwrap());
    assert_eq!(extract_session_token(&headers), "abc123");
}

#[test]
fn interrupted_rotation_finishes_before_authentication_loads() {
    let directory = tempfile::tempdir().unwrap();
    let auth_path = directory.path().join("auth.json");
    let old = AuthStore::password_fixture(auth_path.clone(), "old", 1);
    let old_key = old.unlocked_key().unwrap();
    let kdf = Kdf {
        salt: vec![0x45; 32],
        iterations: 1,
    };
    let next_key = kdf.derive("new");
    let mut journal = RotationJournal {
        entries: Vec::new(),
    };
    for index in 0..2 {
        let destination = directory.path().join(format!("chat{index}.json"));
        let staged = directory.path().join(format!(".mimir-rotate-test-{index}"));
        storage::write_json(
            &destination,
            &encrypt_value(&json!({"id":index,"content":"preserved"}), &old_key).unwrap(),
        )
        .unwrap();
        storage::write_json(
            &staged,
            &encrypt_value(&json!({"id":index,"content":"preserved"}), &next_key).unwrap(),
        )
        .unwrap();
        journal.entries.push(RotationEntry {
            destination,
            staged,
        });
    }
    let staged_auth = directory.path().join(".mimir-rotate-test-auth");
    storage::write_json(&staged_auth, &credential_record(&kdf, &next_key).unwrap()).unwrap();
    journal.entries.push(RotationEntry {
        destination: auth_path.clone(),
        staged: staged_auth,
    });
    storage::write_json(
        &rotation_path(&auth_path),
        &serde_json::to_value(&journal).unwrap(),
    )
    .unwrap();
    fs::rename(&journal.entries[0].staged, &journal.entries[0].destination).unwrap();
    let recovered = AuthStore::new(auth_path.clone()).unwrap();
    assert!(recovered.verify_password("new", false).unwrap().is_some());
    assert!(recovered.verify_password("old", false).unwrap().is_none());
    for entry in &journal.entries[..2] {
        let raw = serde_json::from_slice(&fs::read(&entry.destination).unwrap()).unwrap();
        assert_eq!(
            decrypt_value(raw, &next_key).unwrap()["content"],
            "preserved"
        );
        assert!(!entry.staged.exists());
    }
    assert!(!rotation_path(&auth_path).exists());
}

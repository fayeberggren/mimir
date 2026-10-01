use super::graph::{default_graph, root_node};
use super::persistence::read_json;
use super::*;
use crate::auth;
use std::path::Path as FsPath;

fn store(directory: &FsPath) -> ChatStore {
    let auth = Arc::new(AuthStore::password_fixture(
        directory.join("auth.json"),
        "secret",
        1,
    ));
    ChatStore::new(directory.join("chats"), auth, directory.join("legacy.json")).unwrap()
}

#[test]
fn stale_saves_keep_generated_nodes_and_explicit_replacement_removes_them() {
    let directory = tempfile::tempdir().unwrap();
    let store = store(directory.path());
    let chat = json!({"id":"chat","title":"Conversation","createdAt":1000,"updatedAt":1000,
            "model":"model","toolScope":{"packs":["pack"]},"researchEnabled":true,
            "graph":{"version":1,"rootId":"root","leafId":"user","selections":{"root":"user"},
                "nodes":{"root":root_node("root"),"user":{"id":"user","role":"user","content":"Question","parentId":"root","children":[]}}}});
    store.save_chat_merged(&chat).unwrap();
    assert!(
        store
            .append_assistant_message(
                "chat",
                "user",
                &json!({"content":"Answer","research":{"done":true}})
            )
            .unwrap()
    );
    let generated = store.load_chat("chat").unwrap().unwrap();
    let leaf = text(&generated["graph"], "leafId").to_owned();
    let mut stale = chat.clone();
    stale["title"] = json!("New Chat");
    stale.as_object_mut().unwrap().remove("model");
    stale.as_object_mut().unwrap().remove("toolScope");
    stale.as_object_mut().unwrap().remove("researchEnabled");
    let merged = store.save_chat_merged(&stale).unwrap();
    assert_eq!(merged["title"], "Conversation");
    assert_eq!(merged["model"], "model");
    assert_eq!(merged["researchEnabled"], true);
    assert_eq!(merged["graph"]["leafId"], leaf);
    assert_eq!(merged["graph"]["nodes"][&leaf]["content"], "Answer");
    assert_eq!(
        merged["graph"]["nodes"]["user"]["children"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    stale["graph"]["_replace"] = json!(true);
    let replaced = store.save_chat_merged(&stale).unwrap();
    assert!(replaced["graph"]["nodes"].get(&leaf).is_none());
    assert!(replaced["graph"].get("_replace").is_none());
    assert!(
        !store
            .append_assistant_message("chat", "missing-parent", &json!({"content":"wrong branch"}))
            .unwrap()
    );
}

#[test]
fn timestamp_collisions_and_client_filenames_cannot_overwrite_chats() {
    let directory = tempfile::tempdir().unwrap();
    let store = store(directory.path());
    store
        .save_summaries_merged(&json!({"chats":[
            {"id":"a","createdAt":1000,"title":"A","_storageKey":"../../escape"},
            {"id":"b","createdAt":1000,"title":"B"}],"currentChatId":"a","pins":["a","a","b"]}))
        .unwrap();
    store
        .save_chat_merged(&json!({"id":"a","content":"first"}))
        .unwrap();
    store
        .save_chat_merged(&json!({"id":"b","content":"second"}))
        .unwrap();
    assert_eq!(store.load_chat("a").unwrap().unwrap()["content"], "first");
    assert_eq!(store.load_chat("b").unwrap().unwrap()["content"], "second");
    let root = store.load_summaries().unwrap();
    assert_eq!(root["pins"].as_array().unwrap().len(), 2);
    assert!(root["chats"][0].get(STORAGE_KEY).is_none());
    for entry in fs::read_dir(&store.directory).unwrap() {
        let raw: Value = serde_json::from_slice(&fs::read(entry.unwrap().path()).unwrap()).unwrap();
        assert!(auth::is_encrypted(&raw));
    }
    assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 3);
    assert!(store.delete_chat("a").unwrap());
    let remaining = store.load_summaries().unwrap();
    assert_eq!(remaining["chats"].as_array().unwrap().len(), 1);
    assert_eq!(remaining["currentChatId"], "b");
    assert_eq!(remaining["pins"], json!(["b"]));
}

#[test]
fn corrupt_encrypted_data_is_reported_and_preserved() {
    let directory = tempfile::tempdir().unwrap();
    let store = store(directory.path());
    store
        .save_chat_merged(&json!({"id":"chat","title":"Preserve me"}))
        .unwrap();
    let key = store.auth.unlocked_key().unwrap();
    let root = read_json(&store.index, &key).unwrap().unwrap();
    let path = store.chat_path(&root["chats"][0]).unwrap();
    let original = fs::read(&path).unwrap();
    let mut envelope: Value = serde_json::from_slice(&original).unwrap();
    envelope["ct"] = json!("00".repeat(16));
    storage::write_json(&path, &envelope).unwrap();
    let corrupted = fs::read(&path).unwrap();
    assert!(store.load_chat("chat").is_err());
    assert!(
        store
            .save_chat_merged(&json!({"id":"chat","title":"Overwrite"}))
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), corrupted);
    storage::write_json(
        &path,
        &auth::encrypt_value(&json!({"id":"chat","graph":{"nodes":[]}}), &key).unwrap(),
    )
    .unwrap();
    let malformed_graph = fs::read(&path).unwrap();
    assert!(
        store
            .save_chat_merged(&json!({"id":"chat","title":"Overwrite"}))
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), malformed_graph);
}

#[test]
fn locked_store_never_writes_plaintext() {
    let directory = tempfile::tempdir().unwrap();
    let auth = Arc::new(AuthStore::new(directory.path().join("auth.json")).unwrap());
    let store = ChatStore::new(
        directory.path().join("chats"),
        auth,
        directory.path().join("legacy.json"),
    )
    .unwrap();
    assert!(
        store
            .save_chat_merged(&json!({"id":"chat","title":"Private"}))
            .is_err()
    );
    assert!(store.load_summaries().is_err());
    assert!(!store.index.exists());
    assert_eq!(fs::read_dir(&store.directory).unwrap().count(), 0);
}

#[test]
fn legacy_login_rotates_unmigrated_chats_without_persisting_keys() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("auth.json");
    let auth = Arc::new(AuthStore::password_fixture(path.clone(), "secret", 1));
    let key = auth.unlocked_key().unwrap();
    let mut legacy_auth: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    legacy_auth["aesKey"] = json!("obsolete-key");
    storage::write_json(&path, &legacy_auth).unwrap();
    let legacy_path = directory.path().join("legacy.json");
    storage::write_json(
        &legacy_path,
        &auth::encrypt_value(
            &json!({"chats":[
            {"id":"legacy","title":"Saved title","createdAt":1000,"graph":default_graph()}],
            "currentChatId":"legacy","pins":["legacy"]}),
            &key,
        )
        .unwrap(),
    )
    .unwrap();
    let auth = Arc::new(AuthStore::new(path.clone()).unwrap());
    let store = ChatStore::new(
        directory.path().join("chats"),
        auth.clone(),
        legacy_path.clone(),
    )
    .unwrap();
    assert_eq!(
        store.login("wrong", 2).unwrap_err().status,
        StatusCode::UNAUTHORIZED
    );
    let session = store.login("secret", 2).unwrap();
    assert!(auth.validate_session(&session));
    let metadata: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(metadata["version"], 2);
    assert_eq!(metadata["kdf"]["iterations"], 600000);
    assert!(metadata.get("aesKey").is_none());
    assert_eq!(
        store.load_chat("legacy").unwrap().unwrap()["title"],
        "Saved title"
    );
    let next_key = auth.unlocked_key().unwrap();
    assert_eq!(
        read_json(&legacy_path, &next_key).unwrap().unwrap()["chats"][0]["id"],
        "legacy"
    );
    assert!(read_json(&legacy_path, &key).is_err());
    let reopened = Arc::new(AuthStore::new(path).unwrap());
    let store = ChatStore::new(directory.path().join("chats"), reopened, legacy_path).unwrap();
    store.login("secret", 2).unwrap();
    assert_eq!(
        store.load_chat("legacy").unwrap().unwrap()["title"],
        "Saved title"
    );
}

use super::download::select_files;
use super::tokenizer::{publish_tokenizers, tokenizer_repositories, tokenizer_set};
use super::*;

fn file(path: &str) -> ModelFile {
    ModelFile {
        path: RelativePath::parse(path).unwrap(),
        size: None,
        sha256: None,
    }
}

#[test]
fn selected_split_gguf_includes_every_shard_and_rejects_missing_shards() {
    let mut files = vec![
        file("Q4/model-Q4_K_M-00001-of-00003.gguf"),
        file("Q4/model-Q4_K_M-00002-of-00003.gguf"),
        file("Q4/model-Q4_K_M-00003-of-00003.gguf"),
    ];
    let request = DownloadRequest {
        gguf_path: files[1].path.0.clone(),
        ..Default::default()
    };
    assert_eq!(select_files(&files, &request).unwrap().len(), 3);
    files.pop();
    assert!(
        select_files(&files, &request)
            .unwrap_err()
            .to_string()
            .contains("Missing GGUF split")
    );
}

#[test]
fn paths_cannot_escape_the_models_directory() {
    for value in [
        "",
        "../escape",
        "a/../escape",
        "/tmp/escape",
        "a//b",
        "a/./b",
        "a\\b",
        "a\n",
    ] {
        assert!(RelativePath::parse(value).is_err(), "{value:?}");
    }
    assert!(RelativePath::parse("owner/model-Q4_K_M").is_ok());
    assert!(repo_id("owner/model?redirect=elsewhere").is_err());
    assert!(repo_id("owner/model/extra").is_err());
}

#[test]
fn tokenizer_repository_names_strip_local_prefix_and_quant_suffix() {
    let repo = repo_id("llamacpp::owner/model-GGUF-Q4_K_M").unwrap();
    assert_eq!(
        tokenizer_repositories(&repo),
        ["owner/model-GGUF-Q4_K_M", "owner/model-GGUF", "owner/model"]
    );
}

#[test]
fn tokenizer_selection_keeps_one_complete_directory_set() {
    let files = [
        file("tokenizer_config.json"),
        file("base/tokenizer.json"),
        file("base/tokenizer_config.json"),
        file("other/vocab.json"),
    ];
    let set = tokenizer_set(&files).unwrap();
    assert_eq!(set.len(), 2);
    assert!(set.iter().all(|file| file.path.0.starts_with("base/")));
    assert!(tokenizer_set(&[file("tokenizer_config.json"), file("vocab.json")]).is_none());
}

#[tokio::test]
async fn tokenizer_replacement_rolls_back_if_any_new_file_cannot_be_installed() {
    let directory = tempfile::tempdir().unwrap();
    let staging = directory.path().join(".tokenizer-staging.part");
    fs::create_dir(&staging).await.unwrap();
    fs::write(directory.path().join("tokenizer.json"), b"old tokenizer")
        .await
        .unwrap();
    fs::write(
        directory.path().join("tokenizer_config.json"),
        b"old config",
    )
    .await
    .unwrap();
    fs::write(staging.join("tokenizer.json"), b"new tokenizer")
        .await
        .unwrap();
    let result = publish_tokenizers(
        staging,
        directory.path().to_owned(),
        vec![
            "tokenizer.json".to_owned(),
            "tokenizer_config.json".to_owned(),
        ],
    )
    .await;
    assert!(result.is_err());
    assert_eq!(
        fs::read(directory.path().join("tokenizer.json"))
            .await
            .unwrap(),
        b"old tokenizer"
    );
    assert_eq!(
        fs::read(directory.path().join("tokenizer_config.json"))
            .await
            .unwrap(),
        b"old config"
    );
}

#[tokio::test]
async fn model_directory_rejects_symlink_ancestors() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), root.path().join("owner")).unwrap();
        assert!(
            model_directory(
                root.path(),
                &RelativePath::parse("owner/model").unwrap(),
                true
            )
            .await
            .is_err()
        );
        assert!(!outside.path().join("model").exists());
    }
}

async fn server(routes: Router) -> (Url, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    (url, task)
}

#[tokio::test]
async fn nested_tokenizer_files_use_their_original_urls_and_publish_as_one_flat_set() {
    let (url, server) = server(
        Router::new()
            .route(
                "/base/tokenizer.json",
                get(|| async { r#"{"model":{"type":"BPE"}}"# }),
            )
            .route(
                "/base/tokenizer_config.json",
                get(|| async { r#"{"tokenizer_class":"FixtureTokenizer"}"# }),
            ),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let staging = directory.path().join(".tokenizer-staging.part");
    fs::create_dir(&staging).await.unwrap();
    fs::write(directory.path().join("vocab.json"), b"old tokenizer family")
        .await
        .unwrap();
    let files = tokenizer_set(&[
        file("tokenizer_config.json"),
        file("base/tokenizer.json"),
        file("base/tokenizer_config.json"),
    ])
    .unwrap();
    for file in &files {
        download_file(
            &Client::new(),
            url.join(&file.path.0).unwrap(),
            &staging,
            file,
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert!(staging.join(file.path.name()).is_file());
    }
    assert!(!staging.join("base").exists());
    publish_tokenizers(
        staging.clone(),
        directory.path().to_owned(),
        files
            .iter()
            .map(|file| file.path.name().to_owned())
            .collect(),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read(directory.path().join("tokenizer.json"))
            .await
            .unwrap(),
        br#"{"model":{"type":"BPE"}}"#,
    );
    assert_eq!(
        fs::read(directory.path().join("tokenizer_config.json"))
            .await
            .unwrap(),
        br#"{"tokenizer_class":"FixtureTokenizer"}"#,
    );
    assert!(!directory.path().join("vocab.json").exists());
    assert!(!directory.path().join("base").exists());
    fs::remove_dir_all(staging).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn verified_download_replaces_existing_file_and_leaves_no_partial_file() {
    let bytes = b"GGUFverified download";
    let (url, server) =
        server(Router::new().route("/", get(|| async { "GGUFverified download" }))).await;
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("model.gguf");
    fs::write(&destination, b"existing model").await.unwrap();
    let mut spec = file("model.gguf");
    spec.size = Some(bytes.len() as u64);
    spec.sha256 = Some(hex::encode(Sha256::digest(bytes)));
    assert_eq!(
        download_file(
            &Client::new(),
            url,
            directory.path(),
            &spec,
            &CancellationToken::new(),
            |_| {}
        )
        .await
        .unwrap(),
        bytes.len() as u64
    );
    assert_eq!(fs::read(destination).await.unwrap(), bytes);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    server.abort();
}

#[tokio::test]
async fn http_error_or_checksum_mismatch_preserves_existing_model() {
    let (url, server) = server(
        Router::new()
            .route(
                "/missing",
                get(|| async { (StatusCode::NOT_FOUND, "missing file") }),
            )
            .route("/corrupt", get(|| async { "GGUFcorrupt file" })),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("model.gguf");
    fs::write(&destination, b"existing model").await.unwrap();
    let mut spec = file("model.gguf");
    spec.sha256 = Some("00".repeat(32));
    for endpoint in ["missing", "corrupt"] {
        assert!(
            download_file(
                &Client::new(),
                url.join(endpoint).unwrap(),
                directory.path(),
                &spec,
                &CancellationToken::new(),
                |_| {}
            )
            .await
            .is_err()
        );
        assert_eq!(fs::read(&destination).await.unwrap(), b"existing model");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
    server.abort();
}

#[tokio::test]
async fn cancelling_a_partial_download_cleans_it_up_and_other_downloads_still_complete() {
    use axum::body::{Body, Bytes};
    let (url, server) = server(
        Router::new()
            .route(
                "/partial",
                get(|| async {
                    let stream = futures_util::stream::once(async {
                        Ok::<_, std::io::Error>(Bytes::from_static(b"GGUF"))
                    })
                    .chain(futures_util::stream::pending());
                    Body::from_stream(stream)
                }),
            )
            .route("/complete", get(|| async { "GGUFcomplete" })),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let shutdown = CancellationToken::new();
    let first = shutdown.child_token();
    let second = shutdown.child_token();
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        download_file(
            &Client::new(),
            url.join("partial").unwrap(),
            directory.path(),
            &file("first.gguf"),
            &first,
            |_| first.cancel(),
        ),
    )
    .await
    .unwrap();
    assert!(outcome.unwrap_err().to_string().contains("cancelled"));
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    download_file(
        &Client::new(),
        url.join("complete").unwrap(),
        directory.path(),
        &file("second.gguf"),
        &second,
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read(directory.path().join("second.gguf"))
            .await
            .unwrap(),
        b"GGUFcomplete"
    );
    server.abort();
}

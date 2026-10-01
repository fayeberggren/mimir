use super::query::QueryPlan;
use super::*;
use axum::{
    Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
};
use std::sync::atomic::{AtomicUsize, Ordering};

fn options(directory: &std::path::Path) -> Options {
    Options {
        storage_root: directory.to_owned(),
        live_provider: LIVE_PROVIDER.to_owned(),
        max_body: 2 * 1024 * 1024,
        http_timeout: Duration::from_secs(2),
        robots_timeout: Duration::from_secs(1),
        background: false,
        live_fallback: false,
        bootstrap: 1,
        allow_private: true,
    }
}

async fn server(routes: Router) -> (String, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    (origin, task)
}

async fn clear_host_delay(engine: &SearchEngine) {
    engine
        .db(|database| {
            database.execute("UPDATE host_state SET next_allowed_fetch_at=0", [])?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn fetch(engine: &SearchEngine, url: &str) -> Value {
    clear_host_delay(engine).await;
    engine
        .execute(
            "websearch_fetch_url",
            json!({"url":url,"queue_discovered":false}),
            CancellationToken::new(),
        )
        .await
        .unwrap()
}

#[test]
fn robots_merge_matching_groups_and_allow_wins_specific_ties() {
    let rules = parse_robots(
        "User-agent: *\nDisallow: /\nUser-agent: mimir-websearch\nDisallow: /private\nUser-agent: mimir-websearch\nAllow: /private/public\nDisallow: /private/public\nDisallow: /*.pdf$\n",
    );
    assert!(robots_allows(&rules, "/article"));
    assert!(!robots_allows(&rules, "/private/secret"));
    assert!(robots_allows(&rules, "/private/public"));
    assert!(!robots_allows(&rules, "/%70rivate/secret"));
    assert!(!robots_allows(&rules, "/guide.pdf"));
    assert!(robots_allows(&rules, "/guide.pdf?view=1"));
}

#[test]
fn query_phrases_filters_and_utf8_are_safe() {
    let query = QueryPlan::parse(&json!({"query":"\"Rust mémoire\" site:example.org -site:bad.example.org retrieval","site_allow":["https://example.org/path"]})).unwrap();
    assert!(query.expression.contains("\"rust mémoire\""));
    assert_eq!(query.allow, ["example.org"]);
    assert!(!query.allows("bad.example.org", "retrieval", now()));
    assert!(query.allows("docs.example.org", "retrieval", now()));
    assert!(QueryPlan::parse(&json!({"query":"site:example.org"})).is_err());
    assert_eq!(truncate("é漢字", 2), "é漢");
    assert!(!public_address("127.0.0.1".parse().unwrap()));
    assert!(!public_address("::ffff:192.168.1.1".parse().unwrap()));
    assert!(!public_address("100.64.0.1".parse().unwrap()));
}

#[tokio::test]
async fn fetch_search_open_related_dedup_revalidation_and_persistence() {
    let etag_count = Arc::new(AtomicUsize::new(0));
    let count = etag_count.clone();
    let article = "<html lang='en'><head><title>Crawler Article</title></head><body><main><h1>Crawler Article</h1><p>Unique zebraquantum retrieval article with useful engineering details.</p></main><nav>unwantednavigation</nav><script>unwantedscript</script></body></html>";
    let routes = Router::new()
        .route("/robots.txt",get(||async { "User-agent: *\nDisallow: /blocked\nSitemap: /sitemap.xml\n" }))
        .route("/root",get(||async { axum::response::Html("<html><head><title>Root overview</title></head><body>Root content with discovery links <a href='/article'>Article</a><a href='/etag'>ETag</a></body></html>") }))
        .route("/article",get(move ||async move { axum::response::Html(article) }))
        .route("/duplicate",get(move ||async move { axum::response::Html(article) }))
        .route("/etag",get(move |headers:HeaderMap| { let count = count.clone(); async move {
            if headers.get(IF_NONE_MATCH).and_then(|header|header.to_str().ok()) == Some("\"v1\"") { return (StatusCode::NOT_MODIFIED,[("etag","\"v1\"")],"").into_response(); }
            count.fetch_add(1,Ordering::SeqCst);
            (StatusCode::OK,[("etag","\"v1\""),("content-type","text/html")],"<html><head><title>ETag content</title></head><body>independent conditional persistence data <a href='/article'>Article</a></body></html>").into_response()
        }}))
        .route("/noindex",get(||async { axum::response::Html("<html><head><meta name='robots' content='noindex'></head><body>noindexprivatekeyword</body></html>") }))
        .route("/sitemap.xml",get(||async { ([("content-type","application/xml")],"<urlset><url><loc>/article</loc></url><url><loc>/etag</loc></url></urlset>") }));
    let (origin, server) = server(routes).await;
    let directory = tempfile::tempdir().unwrap();
    let config = options(directory.path());
    let engine = SearchEngine::with_options(config.clone(), CancellationToken::new()).unwrap();
    let root = fetch(&engine, &format!("{origin}/root")).await;
    assert_eq!(root["status"], "indexed");
    let result = fetch(&engine, &format!("{origin}/article")).await;
    assert_eq!(result["status"], "indexed");
    let id = result["doc_id"].as_i64().unwrap();
    let search = engine
        .execute(
            "websearch_search",
            json!({"query":"zebraquantum","language":"en"}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(search["results"][0]["doc_id"], id);
    let open = engine
        .execute(
            "websearch_open_result",
            json!({"doc_id":id}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(open["text"].as_str().unwrap().contains("zebraquantum"));
    assert!(!open["text"].as_str().unwrap().contains("unwanted"));
    let related = engine
        .execute(
            "websearch_related_results",
            json!({"doc_id":root["doc_id"],"strategy":"linked"}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(related["results"][0]["doc_id"], id);
    let duplicate = fetch(&engine, &format!("{origin}/duplicate")).await;
    assert_eq!(duplicate["duplicate_of"], id);
    assert_eq!(
        fetch(&engine, &format!("{origin}/blocked")).await["status"],
        "blocked"
    );
    assert_eq!(
        fetch(&engine, &format!("{origin}/noindex")).await["status"],
        "indexed_blocked"
    );
    let etag = fetch(&engine, &format!("{origin}/etag")).await;
    assert_eq!(etag["status"], "indexed");
    assert_eq!(
        fetch(&engine, &format!("{origin}/etag")).await["status"],
        "not_modified"
    );
    assert_eq!(etag_count.load(Ordering::SeqCst), 1);
    let opened = engine
        .execute(
            "websearch_open_result",
            json!({"doc_id":etag["doc_id"]}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(opened["links"].as_array().unwrap().len(), 1);
    assert_eq!(
        fetch(&engine, &format!("{origin}/sitemap.xml")).await["queued"],
        0
    );
    clear_host_delay(&engine).await;
    let sitemap = engine
        .execute(
            "websearch_fetch_url",
            json!({ "url":format!("{origin}/sitemap.xml"), "queue_discovered":true }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(sitemap["queued"], 2);
    let stats = engine.statistics().await.unwrap();
    assert_eq!(stats["documents"]["duplicates"], 1);
    assert_eq!(stats["queue"]["pending"], 2);
    engine.shutdown().await;
    drop(engine);
    let reopened = SearchEngine::with_options(config, CancellationToken::new()).unwrap();
    let persisted = reopened
        .execute(
            "websearch_search",
            json!({"query":"zebraquantum"}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(persisted["results"][0]["doc_id"], id);
    reopened.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn redirect_checks_robots_before_requesting_the_target() {
    let blocked_count = Arc::new(AtomicUsize::new(0));
    let count = blocked_count.clone();
    let (origin, server) = server(
        Router::new()
            .route(
                "/robots.txt",
                get(|| async { "User-agent: *\nDisallow: /blocked\n" }),
            )
            .route(
                "/redirect",
                get(|| async { (StatusCode::FOUND, [("location", "/blocked")]) }),
            )
            .route(
                "/blocked",
                get(move || {
                    let count = count.clone();
                    async move {
                        count.fetch_add(1, Ordering::SeqCst);
                        "private content"
                    }
                }),
            ),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let engine =
        SearchEngine::with_options(options(directory.path()), CancellationToken::new()).unwrap();
    assert_eq!(
        fetch(&engine, &format!("{origin}/redirect")).await["status"],
        "blocked"
    );
    assert_eq!(blocked_count.load(Ordering::SeqCst), 0);
    engine.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn live_rss_and_html_search_bootstrap_real_pages() {
    for html_provider in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let target = format!("{origin}/article");
        let body = if html_provider {
            let mut redirect = Url::parse("https://duckduckgo.com/l/").unwrap();
            redirect.query_pairs_mut().append_pair("uddg", &target);
            format!(
                "<div class='result'><a class='result__a' href='{redirect}'>Live alpha article</a><a class='result__snippet'>livebootstrapalpha discovery</a></div>"
            )
        } else {
            format!(
                "<rss><channel><item><title>Live alpha article</title><link>{target}</link><description>livebootstrapalpha discovery</description></item></channel></rss>"
            )
        };
        let routes = Router::new()
            .route("/robots.txt",get(||async { "User-agent: *\nAllow: /\n" }))
            .route("/search",get(move || { let body = body.clone(); async move { body } }))
            .route("/article",get(||async { axum::response::Html("<html><head><title>Live alpha article</title></head><body>livebootstrapalpha discovery and reliable external retrieval</body></html>") }));
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let mut config = options(directory.path());
        config.live_fallback = true;
        config.live_provider = format!("{origin}/search");
        let engine = SearchEngine::with_options(config, CancellationToken::new()).unwrap();
        let result = engine
            .execute(
                "websearch_search",
                json!({"query":"livebootstrapalpha"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            result["provider"],
            if html_provider {
                "duckduckgo_html"
            } else {
                "bing_rss"
            }
        );
        assert!(result["results"][0]["doc_id"].as_i64().unwrap() > 0);
        let indexed = engine
            .execute(
                "websearch_search",
                json!({"query":"livebootstrapalpha"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            indexed["results"][0]["doc_id"],
            result["results"][0]["doc_id"]
        );
        engine.shutdown().await;
        server.abort();
    }
}

#[tokio::test]
async fn timeout_is_reported_and_worker_shutdown_preserves_the_queue() {
    let started = Arc::new(Notify::new());
    let notify = started.clone();
    let (origin, server) = server(
        Router::new()
            .route("/robots.txt", get(|| async { "User-agent: *\nAllow: /\n" }))
            .route(
                "/slow",
                get(move || {
                    let notify = notify.clone();
                    async move {
                        notify.notify_one();
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        "slow response"
                    }
                }),
            ),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let mut config = options(directory.path());
    config.http_timeout = Duration::from_millis(100);
    let engine = SearchEngine::with_options(config.clone(), CancellationToken::new()).unwrap();
    let timeout = fetch(&engine, &format!("{origin}/slow")).await;
    assert_eq!(timeout["status"], "error");
    assert_eq!(timeout["timed_out"], true);
    engine.shutdown().await;
    drop(engine);
    config.background = true;
    config.http_timeout = Duration::from_secs(20);
    let engine = Arc::new(SearchEngine::with_options(config, CancellationToken::new()).unwrap());
    clear_host_delay(&engine).await;
    engine
        .enqueue(&format!("{origin}/slow"), "test", 1, 0, 0, 0)
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_millis(1), started.notified()).await;
    engine.initialize().await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), engine.shutdown())
        .await
        .unwrap();
    assert_eq!(engine.statistics().await.unwrap()["queue"]["pending"], 1);
    assert_eq!(engine.statistics().await.unwrap()["documents"]["total"], 0);
    server.abort();
}

#[tokio::test]
async fn body_limit_marks_truncation_and_public_policy_rejects_local_hosts() {
    let body = format!(
        "<html><head><title>Large body</title></head><body>{}</body></html>",
        "largebodyword ".repeat(500)
    );
    let (origin, server) = server(
        Router::new()
            .route("/robots.txt", get(|| async { "User-agent: *\nAllow: /\n" }))
            .route(
                "/large",
                get(move || {
                    let body = body.clone();
                    async move { axum::response::Html(body) }
                }),
            ),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let mut config = options(directory.path());
    config.max_body = 512;
    let engine = SearchEngine::with_options(config.clone(), CancellationToken::new()).unwrap();
    let result = fetch(&engine, &format!("{origin}/large")).await;
    assert_eq!(result["status"], "indexed");
    assert_eq!(result["body_truncated"], true);
    engine.shutdown().await;
    config.allow_private = false;
    let engine = SearchEngine::with_options(config, CancellationToken::new()).unwrap();
    let result = fetch(&engine, &format!("{origin}/large")).await;
    assert_eq!(result["status"], "error");
    assert!(result["error"].as_str().unwrap().contains("public hosts"));
    engine.shutdown().await;
    server.abort();
}

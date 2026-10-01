use super::*;

pub(super) struct QueryPlan {
    pub(super) original: String,
    pub(super) expression: String,
    pub(super) terms: Vec<String>,
    pub(super) allow: Vec<String>,
    pub(super) block: Vec<String>,
    pub(super) language: String,
    pub(super) freshness: i64,
    pub(super) safe: bool,
    pub(super) limit: usize,
}

pub(super) fn domain(value: &str) -> Result<String> {
    let url = canonicalize(value, None)?;
    Ok(url
        .host_str()
        .context("Invalid site filter")?
        .trim_start_matches("www.")
        .to_ascii_lowercase())
}

impl QueryPlan {
    pub(super) fn parse(arguments: &Value) -> Result<Self> {
        let original = arguments["query"]
            .as_str()
            .context("query is required")?
            .trim()
            .to_owned();
        ensure!(original.len() <= 4096, "Search query is too long");
        let tokens = Regex::new(r#""([^"\n]*)"|(\S+)"#)?;
        let mut expressions = Vec::new();
        let mut terms = Vec::new();
        let mut allow = Vec::new();
        let mut block = Vec::new();
        for capture in tokens.captures_iter(&original) {
            if let Some(phrase) = capture.get(1) {
                let parts = words(phrase.as_str());
                if !parts.is_empty() {
                    expressions.push(format!("\"{}\"", parts.join(" ")));
                    terms.extend(parts);
                }
            } else if let Some(token) = capture.get(2) {
                let token = token.as_str();
                let lower = token.to_ascii_lowercase();
                if lower.starts_with("site:") {
                    allow.push(domain(&token[5..])?);
                } else if lower.starts_with("-site:") {
                    block.push(domain(&token[6..])?);
                } else {
                    for term in words(token) {
                        expressions.push(if term.chars().count() >= 4 {
                            format!("\"{term}\"*")
                        } else {
                            format!("\"{term}\"")
                        });
                        terms.push(term);
                    }
                }
            }
        }
        for (key, destination) in [("site_allow", &mut allow), ("site_block", &mut block)] {
            if let Some(values) = arguments[key].as_array() {
                ensure!(values.len() <= 16, "Too many site filters");
                for value in values {
                    destination.push(domain(
                        value.as_str().context("Site filter must be a string")?,
                    )?);
                }
            }
            destination.sort();
            destination.dedup();
        }
        ensure!(
            !expressions.is_empty(),
            "query did not contain searchable terms"
        );
        Ok(Self {
            original,
            expression: expressions.join(" AND "),
            terms,
            allow,
            block,
            language: arguments["language"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_lowercase(),
            freshness: arguments["freshness_days"]
                .as_i64()
                .unwrap_or(0)
                .clamp(0, 3650),
            safe: arguments["safe_mode"].as_bool().unwrap_or(false),
            limit: arguments["top_k"].as_u64().unwrap_or(8).clamp(1, 20) as usize,
        })
    }
    pub(super) fn allows(&self, host: &str, content: &str, timestamp: i64) -> bool {
        (self.allow.is_empty() || self.allow.iter().any(|domain| matches_domain(host, domain)))
            && !self.block.iter().any(|domain| matches_domain(host, domain))
            && !(self.freshness > 0 && timestamp > 0 && timestamp < now() - self.freshness * DAY)
            && (!self.safe || !explicit(content))
    }
    pub(super) fn response(&self) -> Value {
        json!({ "query":self.original,"match_expression":self.expression,"results":[],"filters":{ "site_allow":self.allow,"site_block":self.block,"freshness_days":self.freshness,"language":self.language,"safe_mode":self.safe } })
    }
}

pub(super) fn explicit(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "porn",
        "xxx",
        "sex video",
        "escort",
        "incest",
        "bestiality",
        "nude teen",
        "adult cam",
        "hentai",
        "hardcore",
        "fetish porn",
        "nsfw",
    ]
    .iter()
    .any(|term| lower.contains(term))
}

pub(super) struct SearchHit {
    pub(super) id: i64,
    pub(super) title: String,
    pub(super) url: String,
    pub(super) host: String,
    pub(super) language: String,
    pub(super) fetched: i64,
    pub(super) indexed: i64,
    pub(super) quality: f64,
    pub(super) bm25: f64,
    pub(super) snippet: String,
    pub(super) score: f64,
}

#[derive(Default)]
pub(super) struct LiveHit {
    pub(super) title: String,
    pub(super) url: String,
    pub(super) snippet: String,
    pub(super) published: i64,
}

pub(super) fn html_hits(source: &str) -> Vec<LiveHit> {
    let html = Html::parse_document(source);
    let mut hits = Vec::new();
    for element in html.select(&selector(".result")) {
        let Some(link) = element.select(&selector("a.result__a")).next() else {
            continue;
        };
        let href = link.value().attr("href").unwrap_or("");
        let url = if href.starts_with("//") {
            format!("https:{href}")
        } else {
            href.to_owned()
        };
        let url = Url::parse(&url)
            .ok()
            .and_then(|url| {
                url.query_pairs()
                    .find(|(key, _)| key == "uddg")
                    .map(|(_, value)| value.into_owned())
            })
            .unwrap_or(url);
        let snippet = element
            .select(&selector(".result__snippet"))
            .next()
            .map(text)
            .unwrap_or_default();
        hits.push(LiveHit {
            title: text(link),
            url,
            snippet,
            ..Default::default()
        });
    }
    hits
}

pub(super) fn rss_hits(source: &str) -> Result<Vec<LiveHit>> {
    let mut reader = quick_xml::Reader::from_str(source);
    let mut hit = None::<LiveHit>;
    let mut field = String::new();
    let mut hits = Vec::new();
    loop {
        match reader.read_event()? {
            quick_xml::events::Event::Start(tag) => {
                let name = String::from_utf8_lossy(tag.local_name().as_ref()).into_owned();
                if ["item", "entry"].contains(&name.as_str()) {
                    hit = Some(LiveHit::default());
                }
                field = name;
                if field == "link"
                    && let Some(hit) = &mut hit
                {
                    for attribute in tag.attributes().flatten() {
                        if attribute.key.as_ref() == b"href" {
                            hit.url = attribute
                                .decode_and_unescape_value(reader.decoder())?
                                .into_owned();
                        }
                    }
                }
            }
            quick_xml::events::Event::Text(value) => {
                if let Some(hit) = &mut hit {
                    assign_feed(hit, &field, &quick_xml::escape::unescape(&value.decode()?)?);
                }
            }
            quick_xml::events::Event::CData(value) => {
                if let Some(hit) = &mut hit {
                    assign_feed(hit, &field, &value.decode()?);
                }
            }
            quick_xml::events::Event::Empty(tag) if tag.local_name().as_ref() == b"link" => {
                if let Some(hit) = &mut hit {
                    for attribute in tag.attributes().flatten() {
                        if attribute.key.as_ref() == b"href" {
                            hit.url = attribute
                                .decode_and_unescape_value(reader.decoder())?
                                .into_owned();
                        }
                    }
                }
            }
            quick_xml::events::Event::End(tag) => {
                if [b"item".as_slice(), b"entry".as_slice()].contains(&tag.local_name().as_ref())
                    && let Some(hit) = hit.take()
                    && !hit.url.is_empty()
                {
                    hits.push(hit);
                }
                field.clear();
            }
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }
    Ok(hits)
}

pub(super) fn assign_feed(hit: &mut LiveHit, field: &str, value: &str) {
    match field {
        "title" => hit
            .title
            .push_str(&text(Html::parse_fragment(value).root_element())),
        "link" => hit.url.push_str(value.trim()),
        "description" | "summary" => hit
            .snippet
            .push_str(&text(Html::parse_fragment(value).root_element())),
        "pubDate" | "published" | "updated" => {
            hit.published = chrono::DateTime::parse_from_rfc2822(value)
                .or_else(|_| chrono::DateTime::parse_from_rfc3339(value))
                .map(|date| date.timestamp_millis())
                .unwrap_or(0)
        }
        _ => {}
    }
}

impl SearchEngine {
    pub(super) async fn search(
        &self,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let query = QueryPlan::parse(&arguments)?;
        let expression = query.expression.clone();
        let mut hits = self.db(move |database| {
            let mut statement = database.prepare("SELECT d.doc_id,d.title,d.canonical_url,d.host,d.lang,d.fetched_at,d.indexed_at,d.quality_score,bm25(documents_fts,8.0,3.0,1.0),snippet(documents_fts,2,'[[',']]',' ... ',28) FROM documents_fts JOIN documents d ON d.doc_id=documents_fts.rowid WHERE documents_fts MATCH ?1 AND d.blocked=0 AND d.duplicate_of=0 AND d.near_duplicate_of=0 AND d.meta_robots NOT LIKE '%noindex%' ORDER BY bm25(documents_fts,8.0,3.0,1.0) LIMIT 96")?;
            Ok(statement.query_map([expression],|row| Ok(SearchHit { id:row.get(0)?,title:row.get(1)?,url:row.get(2)?,host:row.get(3)?,language:row.get(4)?,fetched:row.get(5)?,indexed:row.get(6)?,quality:row.get(7)?,bm25:row.get(8)?,snippet:row.get(9)?,score:0.0 }))?.collect::<rusqlite::Result<Vec<_>>>()?)
        }).await?;
        hits.retain(|hit| {
            query.allows(
                &hit.host,
                &format!("{} {} {}", hit.title, hit.snippet, hit.url),
                hit.fetched,
            ) && (query.language.is_empty()
                || hit.language.to_lowercase().starts_with(&query.language))
        });
        for hit in &mut hits {
            hit.score = if hit.bm25 < 0.0 {
                -hit.bm25
            } else {
                1.0 / (1.0 + hit.bm25.abs())
            };
            hit.score *= 1.0 + hit.quality / 120.0;
            if hit
                .title
                .to_lowercase()
                .contains(&query.original.to_lowercase())
            {
                hit.score *= 1.35;
            }
            let age = ((now() - hit.fetched).max(0) as f64) / DAY as f64;
            hit.score *= 0.75 + 0.5 * (-age / 30.0).exp();
        }
        hits.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then(left.id.cmp(&right.id))
        });
        let mut result = query.response();
        let mut host_counts = HashMap::new();
        let mut results = Vec::new();
        for hit in hits {
            let count = host_counts.entry(hit.host.clone()).or_insert(0);
            if query.allow.is_empty() && *count >= 2 {
                continue;
            }
            *count += 1;
            results.push(json!({ "doc_id":hit.id,"title":hit.title,"url":hit.url,"host":hit.host,"snippet":hit.snippet,"score":hit.score,"bm25":hit.bm25,"quality_score":hit.quality,"fetched_at":hit.fetched,"indexed_at":hit.indexed }));
            if results.len() == query.limit {
                break;
            }
        }
        if results.is_empty() && self.options.live_fallback {
            match self.live_search(&query, cancel).await {
                Ok(live)
                    if live["results"]
                        .as_array()
                        .is_some_and(|results| !results.is_empty()) =>
                {
                    return Ok(live);
                }
                Ok(live) => {
                    if !live["live_search_error"].is_null() {
                        result["live_search_error"] = live["live_search_error"].clone();
                    }
                }
                Err(error) if cancel.is_cancelled() || self.shutdown.is_cancelled() => {
                    return Err(error);
                }
                Err(error) => result["live_search_error"] = json!(error.to_string()),
            }
        }
        if results.is_empty() {
            result["hint"] = json!(
                "No indexed pages or live results matched. Fetch a URL or sitemap to populate the index."
            );
        }
        result["results"] = json!(results);
        Ok(result)
    }

    pub(super) async fn live_search(
        &self,
        query: &QueryPlan,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let mut url = canonicalize(&self.options.live_provider, None)?;
        let html_provider = url.host_str().unwrap_or("").contains("duckduckgo")
            || url.path().contains("html")
            || url.path().contains("lite");
        let mut provider_query = query.original.clone();
        for domain in &query.allow {
            provider_query.push_str(&format!(" site:{domain}"));
        }
        for domain in &query.block {
            provider_query.push_str(&format!(" -site:{domain}"));
        }
        {
            let mut params = url.query_pairs_mut();
            params.append_pair("q", &provider_query);
            if html_provider {
                params.append_pair("kp", if query.safe { "1" } else { "-1" });
                let freshness = match query.freshness {
                    1 => "d",
                    2..=7 => "w",
                    8..=31 => "m",
                    32..=366 => "y",
                    _ => "",
                };
                if !freshness.is_empty() {
                    params.append_pair("df", freshness);
                }
            } else {
                params.append_pair("format", "rss");
                if query.safe {
                    params.append_pair("adlt", "strict");
                }
            }
        }
        let response = self
            .http_get(
                url,
                HeaderMap::new(),
                cancel,
                self.options.http_timeout,
                self.options.max_body,
            )
            .await?;
        ensure!(
            (200..300).contains(&response.status),
            "Live search returned HTTP {}",
            response.status
        );
        let rss = response.body.contains("<rss")
            || response.body.contains("<feed")
            || response.body.contains("<item");
        let mut hits = if rss {
            rss_hits(&response.body)?
        } else {
            html_hits(&response.body)
        };
        let ignored = [
            "latest", "recent", "news", "article", "articles", "story", "stories", "update",
            "updates", "current",
        ];
        let terms: Vec<_> = query
            .terms
            .iter()
            .filter(|term| !ignored.contains(&term.as_str()))
            .collect();
        let score = |hit: &LiveHit| -> f64 {
            if terms.is_empty() {
                return 1.0;
            }
            let title = hit.title.to_lowercase();
            let snippet = hit.snippet.to_lowercase();
            let url = hit.url.to_lowercase();
            let mut score = 0.0;
            let mut matched = 0;
            for term in &terms {
                let mut matches = false;
                if title.contains(term.as_str()) {
                    score += 2.0;
                    matches = true;
                }
                if snippet.contains(term.as_str()) {
                    score += 1.0;
                    matches = true;
                }
                if url.contains(term.as_str()) {
                    score += 0.5;
                    matches = true;
                }
                if matches {
                    matched += 1;
                }
            }
            if matched == 0 {
                0.0
            } else {
                score + matched as f64 / terms.len() as f64
            }
        };
        hits.sort_by(|left, right| score(right).total_cmp(&score(left)));
        let mut results = Vec::new();
        let mut bootstrapped = 0;
        let mut queued = 0;
        let mut hosts = HashSet::new();
        let mut urls = HashSet::new();
        for hit in hits {
            let Ok(url) = canonicalize(&hit.url, None) else {
                continue;
            };
            let host = url.host_str().unwrap_or("");
            if !query.allows(
                host,
                &format!("{} {} {}", hit.title, hit.snippet, hit.url),
                hit.published,
            ) || score(&hit) <= 0.0
                || !urls.insert(url.to_string())
            {
                continue;
            }
            if !self.options.allow_private
                && (host == "localhost"
                    || host.ends_with(".local")
                    || host
                        .parse::<IpAddr>()
                        .is_ok_and(|address| !public_address(address)))
            {
                continue;
            }
            let mut value = json!({ "title":hit.title,"url":url.as_str(),"host":host,"snippet":hit.snippet,"source":"live_fallback" });
            if hit.published > 0 {
                value["published_at"] = json!(hit.published);
            }
            if queued + bootstrapped < self.options.bootstrap.min(query.limit)
                && hosts.insert(host.to_owned())
            {
                if self.options.background {
                    self.enqueue(url.as_str(), "live_search", 3, 0, 0, 0)
                        .await?;
                    value["bootstrap_status"] = json!("queued");
                    queued += 1;
                } else {
                    let fetched = self
                        .fetch(
                            &json!({ "url":url.as_str(),"queue_discovered":false }),
                            0,
                            "live_search",
                            cancel,
                        )
                        .await;
                    match fetched {
                        Ok(fetched) => {
                            value["bootstrap_status"] = fetched["status"].clone();
                            if fetched["doc_id"].as_i64().unwrap_or(0) > 0 {
                                value["doc_id"] = fetched["doc_id"].clone();
                                bootstrapped += 1;
                            }
                        }
                        Err(error) => value["bootstrap_error"] = json!(error.to_string()),
                    }
                }
            }
            results.push(value);
            if results.len() == query.limit {
                break;
            }
        }
        let mut result = query.response();
        let provider = if rss { "bing_rss" } else { "duckduckgo_html" };
        result["results"] = json!(results);
        result["source"] = json!("live_fallback");
        result["provider"] = json!(provider);
        result["live_search"] = json!({ "enabled":true,"provider":provider,"base_url":self.options.live_provider,"bootstrap_mode":if self.options.background { "queued" } else { "inline" },"bootstrapped_results":bootstrapped,"queued_results":queued });
        Ok(result)
    }
}

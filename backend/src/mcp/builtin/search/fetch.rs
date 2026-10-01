use super::*;

#[derive(Debug)]
pub(super) struct FetchTimeout;

impl std::fmt::Display for FetchTimeout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Fetch timed out")
    }
}

impl std::error::Error for FetchTimeout {}

#[derive(Default)]
pub(super) struct Extracted {
    pub(super) title: String,
    pub(super) headings: String,
    pub(super) description: String,
    pub(super) language: String,
    pub(super) canonical: String,
    pub(super) robots: String,
    pub(super) text: String,
    pub(super) links: Vec<(String, String)>,
}

pub(super) fn selector(value: &str) -> Selector {
    Selector::parse(value).expect("Static HTML selector")
}

pub(super) fn text(element: scraper::ElementRef<'_>) -> String {
    clean(&element.text().collect::<Vec<_>>().join(" "))
}

pub(super) fn extract_html(source: &str, base: &Url) -> Extracted {
    let html = Html::parse_document(source);
    let title = html
        .select(&selector("title"))
        .next()
        .map(text)
        .unwrap_or_default();
    let headings = html
        .select(&selector("h1,h2,h3"))
        .map(text)
        .collect::<Vec<_>>()
        .join("\n");
    let language = html
        .select(&selector("html[lang]"))
        .next()
        .and_then(|element| element.value().attr("lang"))
        .unwrap_or("")
        .to_lowercase();
    let mut result = Extracted {
        title,
        headings,
        language,
        ..Extracted::default()
    };
    for meta in html.select(&selector("meta")) {
        let name = meta
            .value()
            .attr("name")
            .or_else(|| meta.value().attr("property"))
            .unwrap_or("")
            .to_lowercase();
        let content = meta.value().attr("content").unwrap_or("");
        if ["description", "og:description"].contains(&name.as_str())
            && result.description.is_empty()
        {
            result.description = clean(content);
        }
        if ["robots", "mimir-websearch"].contains(&name.as_str()) {
            result
                .robots
                .push_str(&format!(" {}", content.to_lowercase()));
        }
    }
    result.canonical = html
        .select(&selector("link[rel~='canonical']"))
        .next()
        .and_then(|element| element.value().attr("href"))
        .and_then(|href| canonicalize(href, Some(base)).ok())
        .map(|url| url.to_string())
        .unwrap_or_else(|| base.to_string());
    let content = html
        .select(&selector("body"))
        .next()
        .unwrap_or_else(|| html.root_element());
    let excluded = [
        "script", "style", "noscript", "svg", "canvas", "template", "nav", "header", "footer",
        "aside", "form", "head",
    ];
    let block_tags = [
        "article",
        "section",
        "div",
        "p",
        "li",
        "ul",
        "ol",
        "main",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "blockquote",
        "pre",
    ];
    let mut raw = String::new();
    let mut previous_block = None;
    for node in content.descendants() {
        if let Some(value) = node.value().as_text() {
            if node
                .ancestors()
                .filter_map(|ancestor| ancestor.value().as_element())
                .any(|element| excluded.contains(&element.name()))
            {
                continue;
            }
            let block = node
                .ancestors()
                .find(|ancestor| {
                    ancestor
                        .value()
                        .as_element()
                        .is_some_and(|element| block_tags.contains(&element.name()))
                })
                .map(|ancestor| ancestor.id());
            if block != previous_block && !raw.is_empty() && !raw.ends_with('\n') {
                raw.push('\n');
            }
            raw.push_str(value);
            previous_block = block;
        }
    }
    result.text = raw
        .lines()
        .map(clean)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let mut seen = HashSet::new();
    for anchor in html.select(&selector("a[href]")).take(MAX_LINKS * 4) {
        let Some(href) = anchor.value().attr("href") else {
            continue;
        };
        let Ok(url) = canonicalize(href, Some(base)) else {
            continue;
        };
        let anchor = text(anchor);
        if !anchor.is_empty() && !binary_asset(url.path()) && seen.insert(url.to_string()) {
            result.links.push((url.to_string(), truncate(&anchor, 200)));
            if result.links.len() == MAX_LINKS {
                break;
            }
        }
    }
    result
}

pub(super) fn canonicalize(value: &str, base: Option<&Url>) -> Result<Url> {
    let value = value.trim();
    ensure!(!value.is_empty(), "URL is required");
    let mut url = if let Some(base) = base {
        base.join(value)?
    } else {
        Url::parse(if value.contains("://") {
            value
        } else {
            return canonicalize(&format!("https://{value}"), None);
        })?
    };
    ensure!(
        ["https", "http"].contains(&url.scheme()),
        "Only HTTP and HTTPS URLs are allowed"
    );
    ensure!(
        url.host_str().is_some() && url.username().is_empty() && url.password().is_none(),
        "URL must name a host without credentials"
    );
    url.set_fragment(None);
    Ok(url)
}

pub(super) fn binary_asset(path: &str) -> bool {
    let extension = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    [
        "jpg", "jpeg", "png", "gif", "webp", "svg", "ico", "mp3", "mp4", "avi", "mov", "zip", "gz",
        "tar", "7z", "pdf", "woff", "woff2", "ttf", "css", "js", "exe", "dmg", "bin",
    ]
    .contains(&extension.as_str())
}

pub(super) fn public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            !address.is_unspecified()
                && !address.is_loopback()
                && !address.is_private()
                && !address.is_link_local()
                && !address.is_multicast()
                && !address.is_broadcast()
                && !address.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 192 && b == 0 && c == 0)
                && !(a == 198 && (18..=19).contains(&b))
        }
        IpAddr::V6(address) => {
            if let Some(v4) = address.to_ipv4_mapped() {
                return public_address(IpAddr::V4(v4));
            }
            let segments = address.segments();
            !address.is_unspecified()
                && !address.is_loopback()
                && !address.is_multicast()
                && (segments[0] & 0xfe00) != 0xfc00
                && (segments[0] & 0xffc0) != 0xfe80
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
        }
    }
}

pub(super) struct HttpResponse {
    pub(super) status: u16,
    pub(super) body: String,
    pub(super) headers: HeaderMap,
    pub(super) truncated: bool,
    pub(super) elapsed: f64,
    pub(super) first_byte: f64,
}

impl HttpResponse {
    pub(super) fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned()
    }
    pub(super) fn timing(&self) -> Value {
        json!({ "total": self.elapsed, "first_byte": self.first_byte })
    }
}

pub(super) fn sitemap_urls(source: &str) -> Result<Vec<String>> {
    let mut reader = quick_xml::Reader::from_str(source);
    let mut inside = false;
    let mut urls = Vec::new();
    loop {
        match reader.read_event()? {
            quick_xml::events::Event::Start(tag) if tag.local_name().as_ref() == b"loc" => {
                inside = true
            }
            quick_xml::events::Event::Text(value) if inside => {
                urls.push(quick_xml::escape::unescape(&value.decode()?)?.into_owned())
            }
            quick_xml::events::Event::CData(value) if inside => {
                urls.push(value.decode()?.into_owned())
            }
            quick_xml::events::Event::End(tag) if tag.local_name().as_ref() == b"loc" => {
                inside = false
            }
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
        if urls.len() >= 10_000 {
            break;
        }
    }
    Ok(urls)
}

impl SearchEngine {
    pub(super) async fn http_once(
        &self,
        url: Url,
        headers: HeaderMap,
        cancel: &CancellationToken,
        timeout: Duration,
        max_body: usize,
    ) -> Result<HttpResponse> {
        let start = Instant::now();
        let fetch = async {
            let host = url
                .host_str()
                .context("URL host is missing")?
                .trim_matches(['[', ']']);
            let port = url.port_or_known_default().context("URL port is missing")?;
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
            ensure!(!addresses.is_empty(), "Host has no IP addresses");
            if !self.options.allow_private {
                ensure!(
                    host != "localhost"
                        && !host.ends_with(".localhost")
                        && !host.ends_with(".local")
                        && addresses.iter().all(|address| public_address(address.ip())),
                    "Web search only fetches public hosts"
                );
            }
            // Pin validated addresses so a second DNS lookup cannot bypass the host policy.
            let client = Client::builder()
                .user_agent(AGENT)
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .resolve_to_addrs(host, &addresses)
                .timeout(timeout)
                .connect_timeout(timeout.min(Duration::from_secs(4)))
                .read_timeout(Duration::from_secs(5))
                .build()?;
            let response = client.get(url.clone()).headers(headers).send().await?;
            let first_byte = start.elapsed().as_secs_f64() * 1000.0;
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            let mut stream = response.bytes_stream();
            let mut body = Vec::new();
            let mut truncated = false;
            let mut speed_window = Instant::now();
            let mut window_bytes = 0_usize;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                window_bytes = window_bytes.saturating_add(chunk.len());
                if speed_window.elapsed() >= Duration::from_secs(5) {
                    ensure!(
                        window_bytes as f64 / speed_window.elapsed().as_secs_f64() >= 128.0,
                        FetchTimeout
                    );
                    speed_window = Instant::now();
                    window_bytes = 0;
                }
                let count = chunk.len().min(max_body.saturating_sub(body.len()));
                body.extend_from_slice(&chunk[..count]);
                if count < chunk.len() {
                    truncated = true;
                    break;
                }
            }
            Ok(HttpResponse {
                status,
                headers,
                body: String::from_utf8_lossy(&body).into_owned(),
                truncated,
                elapsed: start.elapsed().as_secs_f64() * 1000.0,
                first_byte,
            })
        };
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => bail!("Fetch cancelled"),
            _ = cancel.cancelled() => bail!("Fetch cancelled"),
            result = tokio::time::timeout(timeout, fetch) => match result { Ok(result) => result, Err(_) => bail!(FetchTimeout) },
        }
    }

    pub(super) async fn http_get(
        &self,
        mut url: Url,
        mut headers: HeaderMap,
        cancel: &CancellationToken,
        timeout: Duration,
        max_body: usize,
    ) -> Result<HttpResponse> {
        for redirects in 0..=5 {
            let response = self
                .http_once(url.clone(), headers.clone(), cancel, timeout, max_body)
                .await?;
            if !(300..400).contains(&response.status) || response.status == 304 {
                return Ok(response);
            }
            ensure!(redirects < 5, "Too many HTTP redirects");
            let destination = response
                .headers
                .get(LOCATION)
                .context("Redirect has no location")?
                .to_str()?;
            let next = canonicalize(destination, Some(&url))?;
            if next.origin() != url.origin() {
                headers = HeaderMap::new();
            }
            url = next;
        }
        unreachable!()
    }

    pub(super) async fn fetch(
        &self,
        arguments: &Value,
        depth: i64,
        source: &str,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let raw = arguments["url"].as_str().context("url is required")?;
        let mut url = canonicalize(raw, None)?;
        ensure!(
            !binary_asset(url.path()),
            "Binary assets are not indexed by web search"
        );
        let queue = arguments["queue_discovered"].as_bool().unwrap_or(true);
        let cross_host = arguments["allow_cross_host"].as_bool().unwrap_or(false);
        let limit = arguments["max_queue_links"].as_u64().unwrap_or(25).min(100) as usize;
        let mut diagnostics = json!({});
        let final_sitemaps;
        let mut redirects = 0;
        let mut existing = self.document_url(url.as_str()).await?;
        let response = loop {
            ensure!(
                !cancel.is_cancelled() && !self.shutdown.is_cancelled(),
                "Fetch cancelled"
            );
            let key = url.origin().ascii_serialization();
            let gate = {
                let mut gates = lock(&self.hosts);
                gates.retain(|_, gate| Arc::strong_count(gate) > 1);
                gates.entry(key.clone()).or_default().clone()
            };
            let _guard = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("Fetch cancelled"),
                _ = self.shutdown.cancelled() => bail!("Fetch cancelled"),
                guard = gate.lock() => guard,
            };
            let (mut host, robots_info) = self.ensure_robots(&url, cancel).await?;
            diagnostics[key.clone()] = robots_info;
            let rules = parse_robots(&host.body);
            let path = format!(
                "{}{}",
                url.path(),
                url.query()
                    .map(|query| format!("?{query}"))
                    .unwrap_or_default()
            );
            if !robots_allows(&rules, &path) {
                return Ok(
                    json!({ "status":"blocked","reason":"robots_txt_disallow","url":url.as_str(),"robots":diagnostics,"retryable":false }),
                );
            }
            if host.next > now() {
                let delay = host.next - now();
                if redirects > 0 && delay <= 5000 {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => bail!("Fetch cancelled"),
                        _ = self.shutdown.cancelled() => bail!("Fetch cancelled"),
                        _ = tokio::time::sleep(Duration::from_millis(delay as u64)) => {},
                    }
                } else {
                    self.enqueue(url.as_str(), source, 1, depth, 0, delay)
                        .await?;
                    return Ok(
                        json!({ "status":"delayed","url":url.as_str(),"robots":diagnostics,"retryable":true,"retry_after_ms":delay }),
                    );
                }
            }
            host.next = now() + (host.delay.max(0.5) * 1000.0) as i64;
            let sitemaps = host.sitemaps.clone();
            self.save_host(&key, host).await?;
            let mut headers = HeaderMap::new();
            if !arguments["force_refresh"].as_bool().unwrap_or(false)
                && let Some(existing) = &existing
            {
                if !existing.etag.is_empty() {
                    headers.insert(IF_NONE_MATCH, existing.etag.parse()?);
                }
                if !existing.last_modified.is_empty() {
                    headers.insert(IF_MODIFIED_SINCE, existing.last_modified.parse()?);
                }
            }
            let response = self
                .http_once(
                    url.clone(),
                    headers,
                    cancel,
                    self.options.http_timeout,
                    self.options.max_body,
                )
                .await?;
            if [301, 302, 303, 307, 308].contains(&response.status) {
                ensure!(redirects < 5, "Too many HTTP redirects");
                redirects += 1;
                let target = response
                    .headers
                    .get(LOCATION)
                    .context("Redirect has no location")?
                    .to_str()?;
                url = canonicalize(target, Some(&url))?;
                existing = self.document_url(url.as_str()).await?;
                continue;
            }
            final_sitemaps = sitemaps;
            break response;
        };
        if response.status == 304 {
            let Some(mut document) = existing else {
                bail!("Received 304 without an indexed document");
            };
            document.fetched_at = now();
            document.next_refresh_at = now() + 3 * DAY;
            document.status = 304;
            let id = document.id;
            self.db(move |database| { database.execute("UPDATE documents SET fetched_at=?2,next_refresh_at=?3,status_code=304,updated_at=?2 WHERE doc_id=?1",params![id,document.fetched_at,document.next_refresh_at])?; Ok(()) }).await?;
            return Ok(
                json!({ "status":"not_modified","doc_id":id,"url":url.as_str(),"body_truncated":response.truncated,"timing_ms":response.timing(),"robots":diagnostics,"retryable":false }),
            );
        }
        if !(200..300).contains(&response.status) {
            return Ok(
                json!({ "status":"error","url":url.as_str(),"http_status":response.status,"error":"Fetch failed","timed_out":false,"timing_ms":response.timing(),"robots":diagnostics,"retryable":response.status==429 || response.status>=500 }),
            );
        }
        let content_type = response.header("content-type").to_ascii_lowercase();
        let lower = response.body.to_ascii_lowercase();
        if lower.contains("<urlset") || lower.contains("<sitemapindex") {
            let links = sitemap_urls(&response.body)?;
            let mut queued = 0;
            for target in links {
                if !queue || depth >= MAX_DEPTH || queued >= limit {
                    break;
                }
                if let Ok(target) = canonicalize(&target, Some(&url))
                    && (cross_host || target.host_str() == url.host_str())
                {
                    self.enqueue(target.as_str(), url.as_str(), 2, depth + 1, 0, 0)
                        .await?;
                    queued += 1;
                }
            }
            return Ok(
                json!({ "status":"sitemap_processed","url":url.as_str(),"http_status":response.status,"body_truncated":response.truncated,"timing_ms":response.timing(),"robots":diagnostics,"queued":queued,"retryable":false }),
            );
        }
        let extracted = if content_type.contains("text/html")
            || content_type.contains("application/xhtml+xml")
            || content_type.is_empty()
        {
            extract_html(&response.body, &url)
        } else if content_type.contains("text/plain") {
            Extracted {
                title: format!("{}{}", url.host_str().unwrap_or(""), url.path()),
                text: response
                    .body
                    .lines()
                    .map(clean)
                    .collect::<Vec<_>>()
                    .join("\n"),
                canonical: url.to_string(),
                ..Default::default()
            }
        } else {
            return Ok(
                json!({ "status":"unsupported","url":url.as_str(),"content_type":content_type,"body_truncated":response.truncated,"timing_ms":response.timing(),"robots":diagnostics,"retryable":false }),
            );
        };
        let text_hash = hex::encode(Sha256::digest(extracted.text.as_bytes()));
        let simhash = format!("{:016x}", simhash(&extracted.text));
        let changed = existing
            .as_ref()
            .is_none_or(|existing| existing.text_hash != text_hash);
        let robots = format!("{} {}", extracted.robots, response.header("x-robots-tag"))
            .to_ascii_lowercase();
        let blocked = robots.contains("noindex");
        let document = Document {
            source: raw.to_owned(),
            url: url.to_string(),
            canonical: extracted.canonical.clone(),
            host: url.host_str().unwrap_or("").to_owned(),
            scheme: url.scheme().to_owned(),
            title: if extracted.title.is_empty() {
                format!("{}{}", url.host_str().unwrap_or(""), url.path())
            } else {
                extracted.title.clone()
            },
            headings: extracted.headings.clone(),
            description: extracted.description.clone(),
            language: extracted.language.clone(),
            content_type,
            text: extracted.text.clone(),
            text_hash,
            simhash,
            etag: response.header("etag"),
            last_modified: response.header("last-modified"),
            robots,
            blocked,
            blocked_reason: if blocked {
                "meta_noindex".to_owned()
            } else {
                String::new()
            },
            status: response.status as i64,
            fetched_at: now(),
            indexed_at: now(),
            next_refresh_at: now() + if changed { DAY } else { 3 * DAY },
            change_count: existing
                .as_ref()
                .map_or(0, |document| document.change_count)
                + i64::from(changed),
            last_change_at: if changed {
                now()
            } else {
                existing
                    .as_ref()
                    .map_or(now(), |document| document.last_change_at)
            },
            quality: quality(&extracted),
            ..Default::default()
        };
        let document = self
            .save_document(document, extracted.links.clone(), cancel.clone())
            .await?;
        let mut queued = 0;
        if queue && depth < MAX_DEPTH && !document.robots.contains("nofollow") {
            let mut seen = HashSet::new();
            for target in final_sitemaps
                .into_iter()
                .chain(extracted.links.iter().map(|(url, _)| url.clone()))
            {
                if queued >= limit {
                    break;
                }
                if let Ok(target) = canonicalize(&target, Some(&url))
                    && (cross_host || target.host_str() == url.host_str())
                    && seen.insert(target.to_string())
                {
                    self.enqueue(target.as_str(), url.as_str(), 1, depth + 1, 0, 0)
                        .await?;
                    queued += 1;
                }
            }
        }
        let mut result = document.metadata();
        result["status"] = json!(if document.blocked {
            "indexed_blocked"
        } else {
            "indexed"
        });
        result["http_status"] = json!(response.status);
        result["body_truncated"] = json!(response.truncated);
        result["queued_links"] = json!(queued);
        result["discovered_links"] = json!(extracted.links.len());
        result["timing_ms"] = response.timing();
        result["robots"] = diagnostics;
        result["summary"] = json!(truncate(&document.text, 400));
        result["retryable"] = json!(false);
        Ok(result)
    }
}

use super::*;

#[derive(Default, Clone)]
pub(super) struct Robots {
    pub(super) rules: Vec<(bool, String)>,
    pub(super) delay: f64,
    pub(super) sitemaps: Vec<String>,
}

pub(super) fn parse_robots(source: &str) -> Robots {
    #[derive(Default)]
    struct Group {
        agents: Vec<String>,
        rules: Vec<(bool, String)>,
        delay: f64,
    }
    let mut groups = Vec::new();
    let mut group = Group::default();
    let mut sitemaps = Vec::new();
    for line in source.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
        match key.as_str() {
            "user-agent" => {
                if !group.rules.is_empty() || group.delay > 0.0 {
                    groups.push(group);
                    group = Group::default();
                }
                group.agents.push(value.to_ascii_lowercase());
            }
            "sitemap" => sitemaps.push(value.to_owned()),
            "allow" | "disallow" if !group.agents.is_empty() => {
                group.rules.push((key == "allow", value.to_owned()))
            }
            "crawl-delay" if !group.agents.is_empty() => {
                if let Ok(value) = value.parse::<f64>()
                    && value.is_finite()
                {
                    group.delay = value.clamp(0.0, 3600.0);
                }
            }
            _ => {}
        }
    }
    groups.push(group);
    let specificity = |group: &Group| {
        group
            .agents
            .iter()
            .filter_map(|agent| {
                if agent == "*" {
                    Some(0)
                } else if !agent.is_empty() && AGENT.contains(agent) {
                    Some(agent.len())
                } else {
                    None
                }
            })
            .max()
    };
    let best = groups.iter().filter_map(specificity).max();
    let mut result = Robots {
        sitemaps,
        ..Default::default()
    };
    if let Some(best) = best {
        for group in groups
            .iter()
            .filter(|group| specificity(group) == Some(best))
        {
            result.rules.extend(group.rules.clone());
            result.delay = result.delay.max(group.delay);
        }
    }
    result
}

pub(super) fn robots_allows(robots: &Robots, path: &str) -> bool {
    if path.split('?').next() == Some("/robots.txt") {
        return true;
    }
    let path = robots_path(path);
    let mut matched: Option<(usize, bool)> = None;
    for (allow, pattern) in &robots.rules {
        if pattern.is_empty() {
            continue;
        }
        let pattern = robots_path(pattern);
        let anchored = pattern.ends_with('$');
        let pattern_body = pattern.strip_suffix('$').unwrap_or(&pattern);
        let expression = format!(
            "^{}{}",
            pattern_body
                .split('*')
                .map(regex::escape)
                .collect::<Vec<_>>()
                .join(".*"),
            if anchored { "$" } else { "" }
        );
        if Regex::new(&expression).is_ok_and(|regex| regex.is_match(&path)) {
            let specificity = pattern_body.replace('*', "").len();
            if matched.is_none_or(|(length, previous)| {
                specificity > length || (specificity == length && *allow && !previous)
            }) {
                matched = Some((specificity, *allow));
            }
        }
    }
    matched.is_none_or(|(_, allow)| allow)
}

pub(super) fn robots_path(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut result = String::new();
    let mut position = 0;
    while position < bytes.len() {
        let byte = bytes[position];
        if byte == b'%'
            && position + 2 < bytes.len()
            && let Ok(encoded) = std::str::from_utf8(&bytes[position + 1..position + 3])
            && let Ok(decoded) = u8::from_str_radix(encoded, 16)
        {
            if decoded.is_ascii_alphanumeric() || b"-._~".contains(&decoded) {
                result.push(decoded as char);
            } else {
                result.push_str(&format!("%{decoded:02X}"));
            }
            position += 3;
            continue;
        }
        if byte.is_ascii() {
            result.push(byte as char);
        } else {
            result.push_str(&format!("%{byte:02X}"));
        }
        position += 1;
    }
    result
}

#[derive(Default, Clone)]
pub(super) struct HostState {
    pub(super) body: String,
    pub(super) etag: String,
    pub(super) last_modified: String,
    pub(super) fetched: i64,
    pub(super) next: i64,
    pub(super) delay: f64,
    pub(super) sitemaps: Vec<String>,
}

impl SearchEngine {
    pub(super) async fn host_state(&self, key: &str) -> Result<HostState> {
        let key = key.to_owned();
        self.db(move |database| {
            Ok(database.query_row("SELECT robots_body,robots_etag,robots_last_modified,robots_fetched_at,next_allowed_fetch_at,crawl_delay_seconds,sitemap_urls FROM host_state WHERE host_key=?1",[key],|row| {
                let sitemaps: String = row.get(6)?;
                Ok(HostState { body:row.get(0)?,etag:row.get(1)?,last_modified:row.get(2)?,fetched:row.get(3)?,next:row.get(4)?,delay:row.get(5)?,sitemaps:serde_json::from_str(&sitemaps).unwrap_or_default() })
            }).optional()?.unwrap_or_default())
        }).await
    }

    pub(super) async fn save_host(&self, key: &str, state: HostState) -> Result<()> {
        let key = key.to_owned();
        self.db(move |database| {
            database.execute("INSERT INTO host_state(host_key,robots_body,robots_etag,robots_last_modified,robots_fetched_at,next_allowed_fetch_at,crawl_delay_seconds,sitemap_urls) VALUES (?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(host_key) DO UPDATE SET robots_body=excluded.robots_body,robots_etag=excluded.robots_etag,robots_last_modified=excluded.robots_last_modified,robots_fetched_at=excluded.robots_fetched_at,next_allowed_fetch_at=MAX(host_state.next_allowed_fetch_at,excluded.next_allowed_fetch_at),crawl_delay_seconds=excluded.crawl_delay_seconds,sitemap_urls=excluded.sitemap_urls",params![key,state.body,state.etag,state.last_modified,state.fetched,state.next,state.delay,serde_json::to_string(&state.sitemaps)?])?;
            Ok(())
        }).await
    }

    pub(super) async fn ensure_robots(
        &self,
        url: &Url,
        cancel: &CancellationToken,
    ) -> Result<(HostState, Value)> {
        let key = url.origin().ascii_serialization();
        let mut state = self.host_state(&key).await?;
        let mut info =
            json!({ "url": format!("{key}/robots.txt"), "used_cached_state": state.fetched > 0 });
        if state.fetched > 0 && now() - state.fetched < DAY {
            info["status"] = json!("cache_fresh");
        } else {
            let mut headers = HeaderMap::new();
            if !state.etag.is_empty() {
                headers.insert(IF_NONE_MATCH, state.etag.parse()?);
            }
            if !state.last_modified.is_empty() {
                headers.insert(IF_MODIFIED_SINCE, state.last_modified.parse()?);
            }
            let response = self
                .http_get(
                    canonicalize(&format!("{key}/robots.txt"), None)?,
                    headers,
                    cancel,
                    self.options.robots_timeout,
                    256 * 1024,
                )
                .await;
            match response {
                Err(error) if cancel.is_cancelled() || self.shutdown.is_cancelled() => {
                    return Err(error);
                }
                Err(error) if state.fetched > 0 => {
                    info["status"] = json!("stale_cache");
                    info["error"] = json!(error.to_string());
                }
                Err(error) => return Err(error.context("robots.txt is unavailable")),
                Ok(response) => {
                    info["http_status"] = json!(response.status);
                    info["timing_ms"] = response.timing();
                    info["body_truncated"] = json!(response.truncated);
                    match response.status {
                        304 => info["status"] = json!("not_modified"),
                        401 | 403 => {
                            state.body = "User-agent: *\nDisallow: /\n".to_owned();
                            info["status"] = json!("blocked");
                        }
                        400..=499 => {
                            state.body.clear();
                            info["status"] = json!("missing");
                        }
                        200..=299 => {
                            state.body = response.body.clone();
                            info["status"] = json!("fetched");
                        }
                        _ if state.fetched > 0 => {
                            info["status"] = json!("stale_cache");
                            return Ok((state, info));
                        }
                        _ => bail!("robots.txt returned HTTP {}", response.status),
                    }
                    state.fetched = now();
                    if response.status != 304 {
                        state.etag = response.header("etag");
                        state.last_modified = response.header("last-modified");
                    }
                    let rules = parse_robots(&state.body);
                    state.delay = rules.delay;
                    state.sitemaps = rules.sitemaps;
                    self.save_host(&key, state.clone()).await?;
                }
            }
        }
        info["crawl_delay_seconds"] = json!(state.delay);
        info["sitemaps"] = json!(state.sitemaps.len());
        Ok((state, info))
    }
}

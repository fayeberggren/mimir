use super::*;

#[derive(Clone, Default)]
pub(super) struct Document {
    pub(super) id: i64,
    pub(super) source: String,
    pub(super) url: String,
    pub(super) canonical: String,
    pub(super) host: String,
    pub(super) scheme: String,
    pub(super) title: String,
    pub(super) headings: String,
    pub(super) description: String,
    pub(super) language: String,
    pub(super) content_type: String,
    pub(super) text: String,
    pub(super) text_hash: String,
    pub(super) simhash: String,
    pub(super) etag: String,
    pub(super) last_modified: String,
    pub(super) robots: String,
    pub(super) blocked_reason: String,
    pub(super) status: i64,
    pub(super) fetched_at: i64,
    pub(super) indexed_at: i64,
    pub(super) next_refresh_at: i64,
    pub(super) change_count: i64,
    pub(super) last_change_at: i64,
    pub(super) duplicate: i64,
    pub(super) near_duplicate: i64,
    pub(super) quality: f64,
    pub(super) blocked: bool,
}

pub(super) const DOCUMENT_COLUMNS: &str = "doc_id,source_url,normalized_url,canonical_url,host,scheme,title,headings,description,lang,content_type,body_text,text_hash,simhash,etag,last_modified,meta_robots,blocked_reason,status_code,fetched_at,indexed_at,next_refresh_at,change_count,last_change_at,duplicate_of,near_duplicate_of,quality_score,blocked";

impl Document {
    pub(super) fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            source: row.get(1)?,
            url: row.get(2)?,
            canonical: row.get(3)?,
            host: row.get(4)?,
            scheme: row.get(5)?,
            title: row.get(6)?,
            headings: row.get(7)?,
            description: row.get(8)?,
            language: row.get(9)?,
            content_type: row.get(10)?,
            text: row.get(11)?,
            text_hash: row.get(12)?,
            simhash: row.get(13)?,
            etag: row.get(14)?,
            last_modified: row.get(15)?,
            robots: row.get(16)?,
            blocked_reason: row.get(17)?,
            status: row.get(18)?,
            fetched_at: row.get(19)?,
            indexed_at: row.get(20)?,
            next_refresh_at: row.get(21)?,
            change_count: row.get(22)?,
            last_change_at: row.get(23)?,
            duplicate: row.get(24)?,
            near_duplicate: row.get(25)?,
            quality: row.get(26)?,
            blocked: row.get(27)?,
        })
    }
    pub(super) fn metadata(&self) -> Value {
        json!({ "doc_id": self.id, "title": self.title, "url": self.url, "canonical_url": self.canonical, "description": self.description, "headings": self.headings, "lang": self.language, "content_type": self.content_type, "fetched_at": self.fetched_at, "indexed_at": self.indexed_at, "quality_score": self.quality, "duplicate_of": self.duplicate, "near_duplicate_of": self.near_duplicate, "blocked": self.blocked, "blocked_reason": self.blocked_reason })
    }
}

pub(super) fn simhash(value: &str) -> u64 {
    let words = words(value);
    if words.is_empty() {
        return 0;
    }
    let shingles: Vec<String> = if words.len() < 3 {
        words
    } else {
        words.windows(3).map(|window| window.join(" ")).collect()
    };
    let mut weights = [0_i64; 64];
    for shingle in shingles {
        // Preserve existing on-disk simhash values and their duplicate thresholds.
        let mut hash = 1_469_598_103_934_665_603_u64;
        for byte in shingle.bytes() {
            hash = (hash ^ byte as u64).wrapping_mul(1_099_511_628_211);
        }
        for (bit, weight) in weights.iter_mut().enumerate() {
            *weight += if (hash >> bit) & 1 == 1 { 1 } else { -1 };
        }
    }
    weights.iter().enumerate().fold(0, |hash, (bit, weight)| {
        if *weight >= 0 {
            hash | (1_u64 << bit)
        } else {
            hash
        }
    })
}

pub(super) fn quality(document: &Extracted) -> f64 {
    let mut score = if document.title.is_empty() { 0.0 } else { 18.0 };
    if !document.description.is_empty() {
        score += 10.0;
    }
    score += (document.text.len() as f64 / 70.0).min(45.0);
    score += (words(&document.headings).len() as f64 * 3.0).min(12.0);
    if !document.text.is_empty() {
        score -= (document.links.len() as f64 * 30.0 / document.text.len() as f64).min(18.0);
    }
    score.clamp(0.0, 100.0)
}

pub(super) const SCHEMA: &str = r#"CREATE TABLE IF NOT EXISTS documents (  doc_id INTEGER PRIMARY KEY AUTOINCREMENT,  source_url TEXT NOT NULL DEFAULT '',  normalized_url TEXT NOT NULL UNIQUE,  canonical_url TEXT NOT NULL DEFAULT '',  host TEXT NOT NULL DEFAULT '',  scheme TEXT NOT NULL DEFAULT '',  title TEXT NOT NULL DEFAULT '',  headings TEXT NOT NULL DEFAULT '',  description TEXT NOT NULL DEFAULT '',  lang TEXT NOT NULL DEFAULT '',  content_type TEXT NOT NULL DEFAULT '',  status_code INTEGER NOT NULL DEFAULT 0,  fetched_at INTEGER NOT NULL DEFAULT 0,  indexed_at INTEGER NOT NULL DEFAULT 0,  last_modified TEXT NOT NULL DEFAULT '',  etag TEXT NOT NULL DEFAULT '',  body_text TEXT NOT NULL DEFAULT '',  text_hash TEXT NOT NULL DEFAULT '',  simhash TEXT NOT NULL DEFAULT '',  content_length INTEGER NOT NULL DEFAULT 0,  quality_score REAL NOT NULL DEFAULT 0,  link_count INTEGER NOT NULL DEFAULT 0,  discovered_from TEXT NOT NULL DEFAULT '',  change_count INTEGER NOT NULL DEFAULT 0,  last_change_at INTEGER NOT NULL DEFAULT 0,  next_refresh_at INTEGER NOT NULL DEFAULT 0,  fetch_error TEXT NOT NULL DEFAULT '',  blocked INTEGER NOT NULL DEFAULT 0,  blocked_reason TEXT NOT NULL DEFAULT '',  meta_robots TEXT NOT NULL DEFAULT '',  duplicate_of INTEGER NOT NULL DEFAULT 0,  near_duplicate_of INTEGER NOT NULL DEFAULT 0,  created_at INTEGER NOT NULL DEFAULT 0,  updated_at INTEGER NOT NULL DEFAULT 0);CREATE INDEX IF NOT EXISTS idx_documents_host ON documents(host);CREATE INDEX IF NOT EXISTS idx_documents_fetched_at ON documents(fetched_at);CREATE INDEX IF NOT EXISTS idx_documents_next_refresh ON documents(next_refresh_at);CREATE INDEX IF NOT EXISTS idx_documents_text_hash ON documents(text_hash);CREATE TABLE IF NOT EXISTS link_edges (  src_doc_id INTEGER NOT NULL,  dst_url TEXT NOT NULL,  anchor_text TEXT NOT NULL DEFAULT '',  PRIMARY KEY (src_doc_id, dst_url));CREATE INDEX IF NOT EXISTS idx_link_edges_src ON link_edges(src_doc_id);CREATE TABLE IF NOT EXISTS fetch_queue (  normalized_url TEXT PRIMARY KEY,  discovered_from TEXT NOT NULL DEFAULT '',  priority INTEGER NOT NULL DEFAULT 0,  depth INTEGER NOT NULL DEFAULT 0,  next_fetch_at INTEGER NOT NULL DEFAULT 0,  enqueued_at INTEGER NOT NULL DEFAULT 0,  attempts INTEGER NOT NULL DEFAULT 0,  last_error TEXT NOT NULL DEFAULT '');CREATE INDEX IF NOT EXISTS idx_fetch_queue_due ON fetch_queue(next_fetch_at, priority);CREATE TABLE IF NOT EXISTS host_state (  host_key TEXT PRIMARY KEY,  robots_body TEXT NOT NULL DEFAULT '',  robots_etag TEXT NOT NULL DEFAULT '',  robots_last_modified TEXT NOT NULL DEFAULT '',  robots_fetched_at INTEGER NOT NULL DEFAULT 0,  crawl_delay_seconds REAL NOT NULL DEFAULT 0,  next_allowed_fetch_at INTEGER NOT NULL DEFAULT 0,  sitemap_urls TEXT NOT NULL DEFAULT '[]');CREATE TABLE IF NOT EXISTS meta (  key TEXT PRIMARY KEY,  value TEXT NOT NULL DEFAULT '');CREATE VIRTUAL TABLE IF NOT EXISTS documents_fts USING fts5(title, headings, body_text, tokenize='porter unicode61 remove_diacritics 2');"#;

impl SearchEngine {
    pub(super) async fn document(&self, id: i64) -> Result<Document> {
        ensure!(id > 0, "doc_id must be a positive integer");
        self.db(move |database| {
            database
                .query_row(
                    &format!("SELECT {DOCUMENT_COLUMNS} FROM documents WHERE doc_id=?1"),
                    [id],
                    Document::from_row,
                )
                .optional()?
                .context("Document not found")
        })
        .await
    }

    pub(super) async fn document_url(&self, url: &str) -> Result<Option<Document>> {
        let url = url.to_owned();
        self.db(move |database| {
            Ok(database
                .query_row(
                    &format!("SELECT {DOCUMENT_COLUMNS} FROM documents WHERE normalized_url=?1"),
                    [url],
                    Document::from_row,
                )
                .optional()?)
        })
        .await
    }

    pub(super) async fn save_document(
        &self,
        mut document: Document,
        links: Vec<(String, String)>,
        cancel: CancellationToken,
    ) -> Result<Document> {
        let shutdown = self.shutdown.clone();
        self.db(move |database| {
            ensure!(!cancel.is_cancelled() && !shutdown.is_cancelled(), "Fetch cancelled");
            let transaction = database.transaction()?;
            let previous = transaction.query_row("SELECT doc_id FROM documents WHERE normalized_url=?1",[&document.url],|row| row.get::<_,i64>(0)).optional()?.unwrap_or(0);
            document.id = previous;
            document.duplicate = 0;
            document.near_duplicate = 0;
            if !document.blocked && !document.text.is_empty() {
                document.duplicate = transaction.query_row("SELECT doc_id FROM documents WHERE text_hash=?1 AND doc_id!=?2 AND blocked=0 ORDER BY fetched_at DESC LIMIT 1",params![document.text_hash,previous],|row|row.get(0)).optional()?.unwrap_or(0);
                if document.duplicate == 0 {
                    let mut statement = transaction.prepare("SELECT doc_id,simhash FROM documents WHERE host=?1 AND doc_id!=?2 AND blocked=0 AND simhash!='' ORDER BY fetched_at DESC LIMIT 64")?;
                    let needle = u64::from_str_radix(&document.simhash,16).unwrap_or(0);
                    for row in statement.query_map(params![document.host,previous],|row| Ok((row.get::<_,i64>(0)?,row.get::<_,String>(1)?)))? {
                        let (id,hash) = row?;
                        if u64::from_str_radix(&hash,16).is_ok_and(|hash| hash != 0 && (needle ^ hash).count_ones() <= 3) { document.near_duplicate = id; break; }
                    }
                }
                if document.duplicate > 0 { document.blocked = true; document.blocked_reason = "exact_duplicate".to_owned(); }
                if document.near_duplicate > 0 { document.blocked = true; document.blocked_reason = "near_duplicate".to_owned(); }
            }
            transaction.execute("INSERT INTO documents(source_url,normalized_url,canonical_url,host,scheme,title,headings,description,lang,content_type,body_text,text_hash,simhash,etag,last_modified,meta_robots,blocked_reason,status_code,fetched_at,indexed_at,next_refresh_at,change_count,last_change_at,duplicate_of,near_duplicate_of,quality_score,blocked,content_length,link_count,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?30) ON CONFLICT(normalized_url) DO UPDATE SET source_url=excluded.source_url,canonical_url=excluded.canonical_url,host=excluded.host,scheme=excluded.scheme,title=excluded.title,headings=excluded.headings,description=excluded.description,lang=excluded.lang,content_type=excluded.content_type,body_text=excluded.body_text,text_hash=excluded.text_hash,simhash=excluded.simhash,etag=excluded.etag,last_modified=excluded.last_modified,meta_robots=excluded.meta_robots,blocked_reason=excluded.blocked_reason,status_code=excluded.status_code,fetched_at=excluded.fetched_at,indexed_at=excluded.indexed_at,next_refresh_at=excluded.next_refresh_at,change_count=excluded.change_count,last_change_at=excluded.last_change_at,duplicate_of=excluded.duplicate_of,near_duplicate_of=excluded.near_duplicate_of,quality_score=excluded.quality_score,blocked=excluded.blocked,content_length=excluded.content_length,link_count=excluded.link_count,updated_at=excluded.updated_at",params![document.source,document.url,document.canonical,document.host,document.scheme,document.title,document.headings,document.description,document.language,document.content_type,document.text,document.text_hash,document.simhash,document.etag,document.last_modified,document.robots,document.blocked_reason,document.status,document.fetched_at,document.indexed_at,document.next_refresh_at,document.change_count,document.last_change_at,document.duplicate,document.near_duplicate,document.quality,document.blocked,document.text.len() as i64,links.len() as i64,now()])?;
            document.id = transaction.query_row("SELECT doc_id FROM documents WHERE normalized_url=?1",[&document.url],|row|row.get(0))?;
            transaction.execute("DELETE FROM link_edges WHERE src_doc_id=?1",[document.id])?;
            for (url,anchor) in links { transaction.execute("INSERT OR REPLACE INTO link_edges(src_doc_id,dst_url,anchor_text) VALUES (?1,?2,?3)",params![document.id,url,anchor])?; }
            transaction.execute("DELETE FROM documents_fts WHERE rowid=?1",[document.id])?;
            if !document.blocked && !document.text.is_empty() { transaction.execute("INSERT INTO documents_fts(rowid,title,headings,body_text) VALUES (?1,?2,?3,?4)",params![document.id,document.title,document.headings,document.text])?; }
            ensure!(!cancel.is_cancelled() && !shutdown.is_cancelled(), "Fetch cancelled");
            transaction.commit()?;
            Ok(document)
        }).await
    }

    pub(super) async fn open(&self, arguments: Value) -> Result<Value> {
        let document = self
            .document(arguments["doc_id"].as_i64().context("doc_id is required")?)
            .await?;
        let limit = arguments["max_chars"]
            .as_u64()
            .unwrap_or(20_000)
            .clamp(500, 100_000) as usize;
        let mut result = document.metadata();
        result["truncated"] = json!(document.text.chars().count() > limit);
        result["text"] = json!(truncate(&document.text, limit));
        if arguments["include_links"].as_bool().unwrap_or(true) {
            let id = document.id;
            result["links"] = self.db(move |database| {
                let mut statement = database.prepare("SELECT dst_url,anchor_text FROM link_edges WHERE src_doc_id=?1 ORDER BY dst_url LIMIT 40")?;
                let links = statement.query_map([id],|row| Ok(json!({ "url":row.get::<_,String>(0)?,"text":row.get::<_,String>(1)? })))?.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(json!(links))
            }).await?;
        }
        Ok(result)
    }

    pub(super) async fn related(&self, arguments: Value) -> Result<Value> {
        let id = arguments["doc_id"].as_i64().context("doc_id is required")?;
        let source = self.document(id).await?;
        let limit = arguments["top_k"].as_u64().unwrap_or(8).clamp(1, 20) as usize;
        let strategy = arguments["strategy"].as_str().unwrap_or("mixed").to_owned();
        ensure!(
            ["mixed", "linked", "same_host"].contains(&strategy.as_str()),
            "Unknown related result strategy"
        );
        let strategy_for_db = strategy.clone();
        let source_terms: HashSet<_> = words(&format!(
            "{} {} {}",
            source.title,
            source.headings,
            truncate(&source.text, 2000)
        ))
        .into_iter()
        .collect();
        let results = self.db(move |database| {
            let mut results: BTreeMap<i64,Value> = BTreeMap::new();
            if strategy_for_db != "same_host" {
                let mut statement = database.prepare("SELECT d.doc_id,d.title,d.canonical_url,d.host FROM link_edges l JOIN documents d ON d.normalized_url=l.dst_url WHERE l.src_doc_id=?1 AND d.doc_id!=?1 AND d.blocked=0 LIMIT 24")?;
                for value in statement.query_map([id],|row|Ok(json!({ "doc_id":row.get::<_,i64>(0)?,"title":row.get::<_,String>(1)?,"url":row.get::<_,String>(2)?,"host":row.get::<_,String>(3)?,"reason":"linked","score":3.0 })))? {
                    let value = value?;
                    results.insert(value["doc_id"].as_i64().unwrap(),value);
                }
            }
            if strategy_for_db != "linked" {
                let mut statement = database.prepare("SELECT doc_id,title,canonical_url,host,headings,body_text FROM documents WHERE host=?1 AND doc_id!=?2 AND blocked=0 ORDER BY fetched_at DESC LIMIT 48")?;
                for row in statement.query_map(params![source.host,id],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,String>(1)?,row.get::<_,String>(2)?,row.get::<_,String>(3)?,row.get::<_,String>(4)?,row.get::<_,String>(5)?)))? {
                    let (id,title,url,host,headings,body) = row?;
                    let overlap = words(&format!("{title} {headings} {}",truncate(&body,2000))).into_iter().filter(|word| source_terms.contains(word)).count();
                    if overlap == 0 && strategy_for_db == "same_host" { continue; }
                    let score = 1.0+overlap as f64/10.0;
                    if results.get(&id).is_none_or(|result|result["score"].as_f64().unwrap_or(0.0)<score) { results.insert(id,json!({ "doc_id":id,"title":title,"url":url.as_str(),"host":host,"reason":"same_host","score":score })); }
                }
            }
            let mut results:Vec<_> = results.into_values().collect();
            results.sort_by(|left,right|right["score"].as_f64().unwrap_or(0.0).total_cmp(&left["score"].as_f64().unwrap_or(0.0)));
            results.truncate(limit);
            Ok(results)
        }).await?;
        Ok(json!({ "doc_id":id,"strategy":strategy,"results":results }))
    }

    pub(super) async fn statistics(&self) -> Result<Value> {
        let mut result = self.db(|database| {
            let scalar = |query:&str| -> Result<i64> { Ok(database.query_row(query,[],|row|row.get(0))?) };
            Ok(json!({ "documents":{
                "total":scalar("SELECT COUNT(*) FROM documents")?,
                "indexed":scalar("SELECT COUNT(*) FROM documents WHERE blocked=0 AND duplicate_of=0 AND near_duplicate_of=0 AND meta_robots NOT LIKE '%noindex%'")?,
                "blocked":scalar("SELECT COUNT(*) FROM documents WHERE blocked=1")?,
                "duplicates":scalar("SELECT COUNT(*) FROM documents WHERE duplicate_of!=0")?,
                "near_duplicates":scalar("SELECT COUNT(*) FROM documents WHERE near_duplicate_of!=0")?,
                "hosts":scalar("SELECT COUNT(DISTINCT host) FROM documents")?,
                "stale":scalar("SELECT COUNT(*) FROM documents WHERE next_refresh_at>0 AND next_refresh_at<=strftime('%s','now')*1000")?
            },"queue":{
                "pending":scalar("SELECT COUNT(*) FROM fetch_queue")?,
                "due_now":scalar("SELECT COUNT(*) FROM fetch_queue WHERE next_fetch_at<=strftime('%s','now')*1000")?
            } }))
        }).await?;
        result["storage_root"] = json!(self.options.storage_root);
        result["database_path"] = json!(self.options.storage_root.join("index.sqlite3"));
        let worker = lock(&self.worker);
        let status = lock(&self.status);
        result["worker"] = json!({ "enabled":self.options.background,"running":worker.as_ref().is_some_and(|worker|!worker.is_finished()) && !self.shutdown.is_cancelled(),"last_tick":status.last_tick,"last_error":status.last_error });
        result["live_search"] = json!({ "enabled":self.options.live_fallback,"base_url":self.options.live_provider,"bootstrap_count":self.options.bootstrap });
        result["limits"] = json!({ "max_body_bytes":self.options.max_body,"http_timeout_ms":self.options.http_timeout.as_millis(),"robots_timeout_ms":self.options.robots_timeout.as_millis(),"low_speed_limit_bytes_per_sec":128,"low_speed_time_seconds":5 });
        Ok(result)
    }
}

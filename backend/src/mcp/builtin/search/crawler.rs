use super::*;

pub(super) struct QueueItem {
    pub(super) url: String,
    pub(super) source: String,
    pub(super) depth: i64,
    pub(super) attempts: i64,
    pub(super) lease: i64,
}

impl SearchEngine {
    pub(super) async fn enqueue(
        &self,
        url: &str,
        source: &str,
        priority: i64,
        depth: i64,
        attempts: i64,
        delay: i64,
    ) -> Result<()> {
        if self.shutdown.is_cancelled() {
            return Ok(());
        }
        let (url, source) = (url.to_owned(), source.to_owned());
        self.db(move |database| {
            database.execute("INSERT INTO fetch_queue(normalized_url,discovered_from,priority,depth,next_fetch_at,enqueued_at,attempts,last_error) VALUES (?1,?2,?3,?4,?5,?6,?7,'') ON CONFLICT(normalized_url) DO UPDATE SET priority=MAX(priority,excluded.priority),depth=MIN(depth,excluded.depth),next_fetch_at=MIN(next_fetch_at,excluded.next_fetch_at),discovered_from=CASE WHEN excluded.discovered_from!='' THEN excluded.discovered_from ELSE fetch_queue.discovered_from END,attempts=MAX(fetch_queue.attempts,excluded.attempts)", params![url, source, priority, depth, now().saturating_add(delay.max(0)), now(), attempts])?;
            Ok(())
        }).await?;
        self.wake.notify_one();
        Ok(())
    }

    pub(super) async fn run_worker(&self) {
        loop {
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {},
                _ = self.wake.notified() => {},
            }
            lock(&self.status).last_tick = now();
            if let Err(error) = self.worker_tick().await {
                lock(&self.status).last_error = error.to_string();
            }
        }
    }

    pub(super) async fn worker_tick(&self) -> Result<()> {
        let item = self.db(|database| {
            let transaction = database.transaction()?;
            transaction.execute("INSERT OR IGNORE INTO fetch_queue(normalized_url,priority,depth,next_fetch_at,enqueued_at) SELECT normalized_url,1,0,?1,?1 FROM documents WHERE next_refresh_at>0 AND next_refresh_at<=?1 ORDER BY next_refresh_at LIMIT 10", [now()])?;
            let item = transaction.query_row("SELECT normalized_url,discovered_from,priority,depth,attempts FROM fetch_queue WHERE next_fetch_at<=?1 ORDER BY priority DESC,next_fetch_at,enqueued_at LIMIT 1", [now()], |row| Ok(QueueItem { url: row.get(0)?, source: row.get(1)?, depth: row.get(3)?, attempts: row.get(4)?, lease: now() + 60_000 })).optional()?;
            if let Some(item) = &item { transaction.execute("UPDATE fetch_queue SET next_fetch_at=?2 WHERE normalized_url=?1", params![item.url,item.lease])?; }
            transaction.commit()?;
            Ok(item)
        }).await?;
        let Some(item) = item else {
            return Ok(());
        };
        let result = self
            .fetch(
                &json!({ "url": item.url, "queue_discovered": true }),
                item.depth,
                &item.source,
                &self.shutdown,
            )
            .await;
        if self.shutdown.is_cancelled() {
            return Ok(());
        }
        let retry = match &result {
            Ok(result) => result["retryable"].as_bool().unwrap_or(false),
            Err(_) => true,
        };
        let error = match &result {
            Err(error) => error.to_string(),
            Ok(result) => result["error"].as_str().unwrap_or("").to_owned(),
        };
        self.db(move |database| {
            if retry {
                let delay = (10_000_i64.saturating_mul(1_i64 << item.attempts.clamp(0, 12))).min(6 * 3_600_000);
                database.execute("UPDATE fetch_queue SET next_fetch_at=?2,attempts=attempts+1,last_error=?3 WHERE normalized_url=?1 AND next_fetch_at=?4", params![item.url,now()+delay,error,item.lease])?;
            } else { database.execute("DELETE FROM fetch_queue WHERE normalized_url=?1 AND next_fetch_at=?2", params![item.url,item.lease])?; }
            Ok(())
        }).await
    }
}

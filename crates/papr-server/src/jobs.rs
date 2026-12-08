//! Background feed refresh, feed-source index sync, auto-tag, and wordcloud backfill.

use crate::state::AppState;
use papr_core::auto_tag::{self, MAX_ATTEMPTS};
use papr_core::db;
use papr_core::error::AppError;
use papr_core::ingestion::feed_source;
use papr_core::ingestion::refresh::{self, RefreshScope};
use papr_core::wordcloud;
use chrono::Datelike;
use std::time::Duration;

/// Default interval between due-feed refresh ticks (seconds).
const REFRESH_TICK_SECS: u64 = 60;
/// Feed-source index sync interval (6 hours, matching FO behaviour).
const FEED_SOURCE_TICK_SECS: u64 = 6 * 60 * 60;
/// Auto-tag worker poll interval when idle (queue empty or tagging disabled).
const AUTO_TAG_IDLE_SECS: u64 = 5;
/// Reclaim `processing` rows older than this (crashed worker).
const AUTO_TAG_STALE_MINUTES: i64 = 15;
/// Default concurrent auto-tag workers. Override with `PAPR_AUTO_TAG_CONCURRENCY`.
const DEFAULT_AUTO_TAG_CONCURRENCY: usize = 3;
/// Word-cloud term backfill poll interval when draining a backlog.
const WORDCLOUD_BACKFILL_TICK_SECS: u64 = 2;

fn auto_tag_concurrency() -> usize {
    std::env::var("PAPR_AUTO_TAG_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_AUTO_TAG_CONCURRENCY)
        .clamp(1, 16)
}

pub fn spawn_background_jobs(state: AppState) {
    // Local benchmarks and one-off data fixes want the HTTP surface only; the
    // loops also fetch feeds and call the LLM, which would pollute timings.
    if std::env::var("PAPR_DISABLE_JOBS").map(|v| v == "1").unwrap_or(false) {
        tracing::warn!("background jobs disabled by PAPR_DISABLE_JOBS");
        return;
    }
    tokio::spawn(refresh_loop(state.clone()));
    tokio::spawn(feed_source_loop(state.clone()));
    tokio::spawn(wordcloud_backfill_loop(state.clone()));
    tokio::spawn(balance_snapshot_loop(state.clone()));
    // v0.2.0 ships with tagging off: no LLM calls, no tag counters, no
    // governance pass. See `papr_core::features` for what "off" covers and how
    // to bring it back.
    if papr_core::features::TAGGING_ENABLED {
        let n = auto_tag_concurrency();
        tracing::info!(workers = n, "starting auto-tag workers");
        for worker_id in 0..n {
            tokio::spawn(auto_tag_worker(state.clone(), worker_id));
        }
        tokio::spawn(tag_stats_loop(state.clone()));
        tokio::spawn(tag_gov_loop(state.clone()));
    } else {
        tracing::info!("tagging disabled in this build: auto-tag workers, tag counters and governance are off");
    }
    if papr_core::features::MEILI_ENABLED {
        tokio::spawn(meili_sync_loop(state));
    } else {
        tracing::info!("meilisearch disabled in this build: search stays on FTS5");
    }
}

/// Rebuild the v37 tag counters (`tag_stats` / `tag_unread`).
///
/// Triggers keep them correct for every write path, so this is a safety net,
/// not the mechanism: it heals a DB that was restored from a copy taken with
/// the triggers missing, and it drops counter rows for tags that lost their
/// last article. One pass right after boot means a deploy never serves counts
/// that predate the upgrade; after that it is cheap enough to run every 6h.
async fn tag_stats_loop(state: AppState) {
    tokio::time::sleep(Duration::from_secs(20)).await;
    loop {
        {
            let conn = state.db.lock().await;
            match papr_core::db::refresh_tag_stats(&conn) {
                Ok(()) => tracing::debug!("tag counters refreshed"),
                Err(e) => tracing::warn!("tag counter refresh failed: {e}"),
            }
        }
        tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
    }
}

/// Daily tag governance: promote proposals that proved themselves, expire the
/// ones that never came back, retire free tags that lost their last article.
///
/// Runs unattended, so it waits one minute after boot (the tag counters and the
/// vocabulary sync go first) and then every 24h. The pass is idempotent and
/// only touches tags nobody is attached to plus the candidate backlog; anything
/// it does is reversible through the soft-delete columns and `tag_gov_log`.
async fn tag_gov_loop(state: AppState) {
    tokio::time::sleep(Duration::from_secs(60)).await;
    loop {
        {
            let conn = state.db.lock().await;
            let cfg = papr_core::tag_gov::GovConfig::from_settings(&conn);
            match papr_core::tag_gov::run_once(&conn, cfg, true) {
                Ok(r) => {
                    if !r.promoted.is_empty() || !r.rejected.is_empty() || r.retired > 0 {
                        tracing::info!(
                            promoted = r.promoted.len(),
                            rejected = r.rejected.len(),
                            retired = r.retired,
                            "tag governance pass"
                        );
                    } else {
                        tracing::debug!("tag governance pass: nothing to do");
                    }
                }
                Err(e) => tracing::warn!("tag governance failed: {e}"),
            }
        }
        tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
    }
}

/// Push queued article changes to the Meilisearch index. Runs whenever Meili
/// is configured (`meili_key` set), even while `search_engine` is still `fts`
/// — the index stays fresh so the switch is instant. Backlog drains in a
/// tight loop; an empty queue idles.
async fn meili_sync_loop(state: AppState) {
    tokio::time::sleep(Duration::from_secs(8)).await;
    let mut ensured = false;
    loop {
        let enabled = {
            let conn = state.db.lock().await;
            papr_core::meili::MeiliConfig::from_db(&conn).enabled()
        };
        if !enabled {
            tokio::time::sleep(Duration::from_secs(60)).await;
            continue;
        }
        let cfg = {
            let conn = state.db.lock().await;
            papr_core::meili::MeiliConfig::from_db(&conn)
        };
        if !ensured {
            match papr_core::meili::ensure_index(&state.http, &cfg).await {
                Ok(()) => ensured = true,
                Err(e) => {
                    tracing::warn!("meili ensure_index failed: {e}");
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    continue;
                }
            }
        }
        let docs = {
            let conn = state.db.lock().await;
            papr_core::meili::load_queue(&conn, 400).unwrap_or_default()
        };
        if docs.is_empty() {
            // Idle maintenance pass: this box is shared and its page cache is
            // constantly evicted, so the *first* search after a quiet spell
            // pays for cold Meili-index reads plus cold SQLite page reads and
            // feels slow. Warm both caches once a minute (cheap probes, errors
            // ignored) so a real user search is always hot:
            //  - several representative Meili searches (incl. CJK and
            //    synonym-expanded terms, the slow-to-cold-load paths);
            //  - the recent-articles list read keeps the join + sort pages the
            //    UI list endpoints touch resident in the OS page cache.
            const WARM_QUERIES: [&str; 6] =
                ["", "tariff", "trump", "伊朗", "特朗普", "middle east"];
            for q in WARM_QUERIES {
                let _ = papr_core::meili::search_ids(&state.http, &cfg, q, false, 5, 0).await;
            }
            {
                let conn = state.db.lock().await;
                let _ = conn.query_row(
                    "SELECT a.id, a.title, f.title, COALESCE(uas.is_read, 0)
                     FROM articles a
                     JOIN feeds f ON f.id = a.feed_id
                     LEFT JOIN user_article_states uas
                       ON uas.article_id = a.id AND uas.user_id = 1
                     ORDER BY datetime(COALESCE(a.published_at, a.fetched_at)) DESC
                     LIMIT 50",
                    [],
                    |_| Ok(()),
                );
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
            continue;
        }
        let to_delete: Vec<i64> = docs
            .iter()
            .filter(|d| papr_core::meili::is_deleted(d))
            .map(|d| d.id)
            .collect();
        let to_upsert: Vec<papr_core::meili::IndexDoc> = docs
            .into_iter()
            .filter(|d| !papr_core::meili::is_deleted(d))
            .collect();
        let mut ok = true;
        if let Err(e) = papr_core::meili::delete_docs(&state.http, &cfg, &to_delete).await {
            tracing::warn!("meili delete failed ({} docs): {e}", to_delete.len());
            ok = false;
        }
        if !to_upsert.is_empty() {
            if let Err(e) = papr_core::meili::upsert_docs(&state.http, &cfg, &to_upsert).await {
                tracing::warn!("meili upsert failed ({} docs): {e}", to_upsert.len());
                ok = false;
            }
        }
        if ok {
            let mut processed = to_delete;
            processed.extend(to_upsert.iter().map(|d| d.id));
            if let Ok(conn) = state.db.try_lock() {
                let _ = papr_core::db::drain_search_index(&conn, &processed);
            }
        }
    }
}

async fn refresh_loop(state: AppState) {
    // Initial delay so startup (admin seed, first request) isn't contended.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let mut ticker = tokio::time::interval(Duration::from_secs(REFRESH_TICK_SECS));
    loop {
        ticker.tick().await;
        let db = state.db.clone();
        let client = state.http.clone();
        match refresh::refresh_core(&db, &client, RefreshScope::Due, |_| {}).await {
            Ok(summary) if summary.ran => {
                tracing::info!(
                    new_articles = summary.new_articles,
                    "background refresh complete"
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("background refresh failed: {e}"),
        }
        // Optional retention cleanup once per tick when configured.
        let days = {
            let conn = state.db.lock().await;
            db::get_setting(&conn, "retention_days")
                .ok()
                .flatten()
                .and_then(|v| v.parse::<i64>().ok())
                .filter(|d| *d > 0)
        };
        if let Some(days) = days {
            let conn = state.db.lock().await;
            if let Err(e) = db::cleanup_old_articles(&conn, days) {
                tracing::warn!("retention cleanup failed: {e}");
            }
        }
    }
}

async fn feed_source_loop(state: AppState) {
    // Run once shortly after boot, then every 6 hours.
    tokio::time::sleep(Duration::from_secs(15)).await;
    loop {
        let results = feed_source::sync_all(&state.db, &state.http).await;
        let added: usize = results.iter().map(|r| r.added.len()).sum();
        if added > 0 || results.iter().any(|r| r.error.is_some()) {
            tracing::info!(
                sources = results.len(),
                added,
                "feed source sync complete"
            );
        }
        tokio::time::sleep(Duration::from_secs(FEED_SOURCE_TICK_SECS)).await;
    }
}

/// One concurrent auto-tag worker.
///
/// Continuous drain: after finishing a job (ok or hard fail), claim the next
/// immediately. Sleep only when the queue is empty or tagging is disabled.
async fn auto_tag_worker(state: AppState, worker_id: usize) {
    // Stagger startup so workers don't all contend on the first claim.
    tokio::time::sleep(Duration::from_secs(10 + worker_id as u64)).await;
    if worker_id == 0 {
        let conn = state.db.lock().await;
        match db::reclaim_stale_auto_tag_jobs(&conn, Some(AUTO_TAG_STALE_MINUTES)) {
            Ok(n) if n > 0 => tracing::info!(reclaimed = n, "reclaimed stale auto-tag jobs"),
            Ok(_) => {}
            Err(e) => tracing::warn!("auto-tag reclaim failed: {e}"),
        }
    }

    loop {
        let enabled = {
            let conn = state.db.lock().await;
            db::setting_flag(&conn, "auto_tag_enabled", false)
                || db::setting_flag(&conn, "ai_tag_enabled", false)
        };
        if !enabled {
            tokio::time::sleep(Duration::from_secs(AUTO_TAG_IDLE_SECS)).await;
            continue;
        }

        // Daily call budget (`ai_tag_daily_budget`, 0 = unlimited): a content
        // spike (e.g. a batch of added feeds) must never surprise-bill the LLM
        // account. Once today's budget is spent the workers back off and the
        // queue waits until tomorrow.
        let budget_left = {
            let conn = state.db.lock().await;
            let budget = db::setting_parsed::<i64>(&conn, "ai_tag_daily_budget", 0);
            if budget > 0 {
                budget - db::count_ai_usage_today(&conn, "auto-tag").unwrap_or(0)
            } else {
                1 // unlimited
            }
        };
        if budget_left <= 0 {
            tokio::time::sleep(Duration::from_secs(60)).await;
            continue;
        }

        // Manual sync auto-tag (reader click) holds the LLM / writer mutex —
        // skip claiming so backlog workers do not pile on in parallel.
        if state.manual_auto_tag_busy() {
            tokio::time::sleep(Duration::from_millis(400)).await;
            continue;
        }

        let job = {
            let conn = state.db.lock().await;
            // Cheap periodic reclaim so a crashed peer does not leave jobs stuck.
            if worker_id == 0 {
                let _ = db::reclaim_stale_auto_tag_jobs(&conn, Some(AUTO_TAG_STALE_MINUTES));
            }
            // Re-check under the lock window: a manual request may have started
            // between the busy probe and acquiring the DB mutex.
            if state.manual_auto_tag_busy() {
                None
            } else {
                match db::claim_auto_tag_job(&conn) {
                    Ok(j) => j,
                    Err(e) => {
                        tracing::warn!(worker_id, "auto-tag claim failed: {e}");
                        None
                    }
                }
            }
        };
        let Some((article_id, _attempts)) = job else {
            // Brief nap when a race lost to manual busy; otherwise idle poll.
            let wait = if state.manual_auto_tag_busy() {
                Duration::from_millis(400)
            } else {
                Duration::from_secs(AUTO_TAG_IDLE_SECS)
            };
            tokio::time::sleep(wait).await;
            continue;
        };

        match auto_tag::process_article(&state.db, &state.http, article_id).await {
            Ok(()) => {
                let conn = state.db.lock().await;
                if let Err(e) = db::mark_auto_tag_done(&conn, article_id) {
                    tracing::warn!(article_id, "auto-tag mark done failed: {e}");
                } else {
                    tracing::debug!(worker_id, article_id, "auto-tag complete");
                }
                // Backlog remains → loop immediately (no idle sleep).
            }
            Err(e) => {
                // Disabled mid-flight: release claim; do not burn attempts.
                if matches!(&e, AppError::Coded("autoTagDisabled")) {
                    let conn = state.db.lock().await;
                    if let Err(rel) = db::release_auto_tag_job(&conn, article_id) {
                        tracing::warn!(article_id, "auto-tag release failed: {rel}");
                    }
                    tokio::time::sleep(Duration::from_secs(AUTO_TAG_IDLE_SECS)).await;
                    continue;
                }
                let detail = e.to_string();
                tracing::warn!(worker_id, article_id, error = %detail, "auto-tag failed");
                let conn = state.db.lock().await;
                if let Err(mark_err) =
                    db::mark_auto_tag_failure(&conn, article_id, &detail, MAX_ATTEMPTS)
                {
                    tracing::warn!(article_id, "auto-tag mark failure failed: {mark_err}");
                }
                // Keep draining after hard failures.
            }
        }
    }
}

/// Drain articles missing/stale word-cloud terms. Tokenization runs outside
/// the global DB mutex; only fetch + write hold the lock briefly.
async fn wordcloud_backfill_loop(state: AppState) {
    tokio::time::sleep(Duration::from_secs(20)).await;
    let mut ticker = tokio::time::interval(Duration::from_secs(WORDCLOUD_BACKFILL_TICK_SECS));
    loop {
        ticker.tick().await;

        let (dict_version, rows) = {
            let conn = state.db.lock().await;
            match wordcloud::fetch_backfill_batch(&conn, wordcloud::BACKFILL_BATCH) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("wordcloud backfill fetch failed: {e}");
                    continue;
                }
            }
        };
        if rows.is_empty() {
            // Idle longer when caught up.
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        }

        let prepared = state
            .wordcloud
            .with_dict(|dict| wordcloud::tokenize_backfill_batch(&rows, dict));

        // The app uses one DB connection behind a single mutex, so every read
        // request (lists / search / tag views) queues behind this writer while
        // a batch transaction is open. Writing 64 rows in one lock-up made
        // HTTP requests stall for hundreds of ms to seconds on busy boxes.
        // Write in small chunks and yield between them so readers interleave.
        const WRITE_CHUNK: usize = 8;
        for chunk in prepared.chunks(WRITE_CHUNK) {
            let conn = state.db.lock().await;
            match wordcloud::write_backfill_batch(&conn, dict_version, chunk) {
                Ok(()) => {}
                Err(e) => {
                    tracing::warn!("wordcloud backfill write failed: {e}");
                    break;
                }
            }
            drop(conn);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        tracing::info!(
            processed = prepared.len(),
            "wordcloud term backfill batch complete"
        );
    }
}

/// Daily official-balance snapshot (once per UTC day) plus, when a
/// `deepseek_platform_token` is configured, a best-effort sync of the
/// dashboard's token/cost usage for the current month. The admin AI-usage view
/// lazily refreshes as well, so this job just guarantees the ledger fills even
/// when nobody opens the page.
async fn balance_snapshot_loop(state: AppState) {
    // Run shortly after boot, then probe every 6h (cheap when not due).
    tokio::time::sleep(Duration::from_secs(90)).await;
    let mut ticker = tokio::time::interval(Duration::from_secs(6 * 60 * 60));
    loop {
        ticker.tick().await;
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        let due = {
            let conn = state.db.lock().await;
            db::last_balance_day(&conn).unwrap_or(None) != Some(today)
        };
        if !due {
            continue;
        }
        let (key, token) = {
            let conn = state.db.lock().await;
            (
                db::get_setting(&conn, "ai_api_key").ok().flatten(),
                db::get_setting(&conn, "deepseek_platform_token").ok().flatten(),
            )
        };
        let Some(key) = key.filter(|k| !k.is_empty()) else {
            continue;
        };
        match crate::balance::fetch_balance(&state.http, &key).await {
            Ok(snap) => {
                let conn = state.db.lock().await;
                match db::record_balance_snapshot(&conn, snap.total, snap.granted, snap.topped_up) {
                    Ok(()) => tracing::info!(total = snap.total, "official balance snapshot recorded"),
                    Err(e) => tracing::warn!("balance snapshot persist failed: {e}"),
                }
            }
            Err(e) => tracing::warn!("official balance fetch failed: {e}"),
        }
        if let Some(token) = token.filter(|t| !t.is_empty()) {
            let now = chrono::Utc::now();
            let usage = crate::balance::fetch_monthly_usage(
                &state.http,
                &token,
                now.year(),
                now.month() as u32,
            )
            .await;
            if !usage.is_empty() {
                let conn = state.db.lock().await;
                for u in &usage {
                    let _ = db::upsert_official_usage(&conn, &u.day, u.tokens, u.cost);
                }
            }
        }
    }
}

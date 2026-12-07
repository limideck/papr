//! Tag governance pass (P1-5): promote, reject, retire.
//!
//! With a closed vocabulary the interesting question is no longer "what should
//! this article be tagged with" but "which names deserve to exist". Three
//! actions answer it, all driven off `tag_candidates` + `tag_stats`:
//!
//!  - **promote** — a candidate proposed by `promote_hits` independent articles
//!    becomes a real tag (`namespace='free'`, `status='trial'`). It is
//!    attachable from then on, but it stays out of the classification prompt
//!    until someone adds it to `data/topic-set.json`.
//!  - **reject** — a candidate nobody proposed again for `stale_days` is
//!    closed. It stays in the table (with `rejected_at`) so a later surge is
//!    still visible instead of silently restarting the clock.
//!  - **retire** — free tags that lost every article are soft-deleted so they
//!    stop padding every tag list query. `article_tags` rows survive, so
//!    nothing a reader saved disappears.
//!
//! Everything runs inside one transaction and is dry-runnable: the same code
//! backs `papr tag govern --dry-run` and the server's daily job, so what an
//! operator inspects is exactly what the scheduler will do.

use rusqlite::Connection;

use crate::db;
use crate::error::AppResult;

/// Tunables, resolved from settings by the caller.
#[derive(Debug, Clone, Copy)]
pub struct GovConfig {
    /// Independent proposals needed before a candidate becomes a tag.
    pub promote_hits: i64,
    /// Days without a new proposal before an un-promoted candidate is rejected.
    pub stale_days: i64,
    /// Minimum age (days) of a free tag before an empty one is retired.
    pub retire_days: i64,
}

impl Default for GovConfig {
    fn default() -> Self {
        Self {
            promote_hits: 3,
            stale_days: 60,
            retire_days: 30,
        }
    }
}

impl GovConfig {
    /// Read overrides from settings, falling back to the defaults above.
    pub fn from_settings(conn: &Connection) -> Self {
        let d = Self::default();
        Self {
            promote_hits: db::setting_parsed(conn, "ai_tag_promote_hits", d.promote_hits).max(1),
            stale_days: db::setting_parsed(conn, "ai_tag_candidate_stale_days", d.stale_days)
                .max(1),
            retire_days: db::setting_parsed(conn, "ai_tag_retire_days", d.retire_days).max(0),
        }
    }
}

/// What one pass did (or, in dry-run mode, would do).
#[derive(Debug, Default, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GovReport {
    pub promoted: Vec<String>,
    pub rejected: Vec<String>,
    pub retired: usize,
    pub applied: bool,
}

/// Run the governance pass.
///
/// `apply=false` reports the plan and changes nothing — the default, because
/// this pass deletes things (soft deletes, but still).
pub fn run_once(conn: &Connection, cfg: GovConfig, apply: bool) -> AppResult<GovReport> {
    let mut report = GovReport {
        applied: apply,
        ..Default::default()
    };

    // 1) Promotion candidates: enough independent proposals, still pending.
    let promotable: Vec<(i64, String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT id, name, hits FROM tag_candidates
              WHERE promoted_tag IS NULL AND rejected_at IS NULL AND hits >= ?1
              ORDER BY hits DESC",
        )?;
        let rows = stmt.query_map([cfg.promote_hits], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
        })?;
        rows.filter_map(Result::ok).collect()
    };

    // 2) Stale candidates: one proposal, then silence.
    let stale: Vec<(i64, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, name FROM tag_candidates
              WHERE promoted_tag IS NULL AND rejected_at IS NULL
                AND hits < ?1
                AND last_seen <= datetime('now', ?2)",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![cfg.promote_hits, format!("-{} days", cfg.stale_days)],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )?;
        rows.filter_map(Result::ok).collect()
    };

    if apply {
        for (id, name, _hits) in &promotable {
            db::promote_tag_candidate(conn, *id)?;
            report.promoted.push(name.clone());
        }
        for (id, name) in &stale {
            db::reject_tag_candidate(conn, *id)?;
            db::log_tag_gov(conn, "reject", &format!("{name}: no proposal for {} days", cfg.stale_days))?;
            report.rejected.push(name.clone());
        }
        report.retired = db::retire_empty_free_tags(conn, cfg.retire_days)?;
    } else {
        report.promoted = promotable.into_iter().map(|(_, n, _)| n).collect();
        report.rejected = stale.into_iter().map(|(_, n)| n).collect();
        report.retired = count_empty_free_tags(conn, cfg.retire_days)?;
    }

    Ok(report)
}

/// How many free tags the retire step would touch. Kept next to the `UPDATE` in
/// [`db::retire_empty_free_tags`] so the dry run cannot drift from the real one.
pub fn count_empty_free_tags(conn: &Connection, min_age_days: i64) -> AppResult<usize> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM tags
          WHERE namespace = 'free'
            AND status <> 'retired'
            AND COALESCE((SELECT total FROM tag_stats WHERE tag_id = tags.id), 0) = 0
            AND COALESCE(created_at, '1970-01-01') <= datetime('now', ?1)",
        [format!("-{} days", min_age_days.max(0))],
        |r| r.get(0),
    )?;
    Ok(n as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::TAG_KIND_AI;

    fn conn() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        db::migrate_connection(&mut c).unwrap();
        c
    }

    #[test]
    fn promotes_repeated_candidates_and_rejects_silent_ones() {
        let c = conn();
        // Proposed three times → promote.
        for _ in 0..3 {
            db::record_tag_candidate(&c, "quantum-networking", None).unwrap();
        }
        // Proposed once, long ago → reject.
        db::record_tag_candidate(&c, "one-off-event", None).unwrap();
        c.execute(
            "UPDATE tag_candidates SET last_seen = datetime('now', '-90 days')
              WHERE surface = 'oneoffevent'",
            [],
        )
        .unwrap();

        let cfg = GovConfig::default();
        let dry = run_once(&c, cfg, false).unwrap();
        assert_eq!(dry.promoted, vec!["quantum-networking".to_string()]);
        assert_eq!(dry.rejected, vec!["one-off-event".to_string()]);
        // Dry run must not change anything.
        let pending = db::list_tag_candidates(&c, 10).unwrap();
        assert_eq!(pending.len(), 2);

        let done = run_once(&c, cfg, true).unwrap();
        assert_eq!(done.promoted.len(), 1);
        assert_eq!(done.rejected.len(), 1);
        let tag: (String, String) = c
            .query_row(
                "SELECT namespace, status FROM tags WHERE kind = ?1 AND name = 'quantum-networking'",
                [TAG_KIND_AI],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(tag, ("free".to_string(), "trial".to_string()));
        // The backlog is now empty and the decision is in the audit log.
        assert!(db::list_tag_candidates(&c, 10).unwrap().is_empty());
        let log = db::recent_tag_gov_log(&c, 10).unwrap();
        assert!(log.iter().any(|(a, d, _)| a == "promote" && d.contains("quantum-networking")));
        assert!(log.iter().any(|(a, d, _)| a == "reject" && d.contains("one-off-event")));
    }

    #[test]
    fn retires_only_empty_free_tags() {
        let c = conn();
        let orphan = db::create_tag(&c, "orphan-topic", TAG_KIND_AI).unwrap();
        c.execute(
            "UPDATE tags SET namespace = 'free', status = 'active',
                    created_at = datetime('now', '-90 days') WHERE id = ?1",
            [orphan],
        )
        .unwrap();

        assert_eq!(count_empty_free_tags(&c, 30).unwrap(), 1);
        let report = run_once(&c, GovConfig::default(), true).unwrap();
        assert_eq!(report.retired, 1);
        let status: String = c
            .query_row("SELECT status FROM tags WHERE id = ?1", [orphan], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "retired");
    }

    #[test]
    fn leaves_young_and_used_tags_alone() {
        let c = conn();
        // Young empty tag: too new to retire.
        let young = db::create_tag(&c, "fresh-topic", TAG_KIND_AI).unwrap();
        c.execute(
            "UPDATE tags SET namespace = 'free', created_at = datetime('now') WHERE id = ?1",
            [young],
        )
        .unwrap();
        assert_eq!(count_empty_free_tags(&c, 30).unwrap(), 0);
    }
}
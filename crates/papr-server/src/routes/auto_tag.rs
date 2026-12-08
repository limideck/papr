//! Auto-tag queue status, backfill (admin), and per-article sync tagging.
//!
//! v0.2.0 disables the writer endpoints (they answer 410); `status` stays
//! readable so a client can see that the feature is off in this build.
#![allow(dead_code)]

use crate::error::{ApiError, ApiResult};
use crate::state::{AppState, AuthUser};
use axum::extract::{Path, Query, State};
use axum::Json;
use papr_core::{auto_tag, db};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
pub struct StatusQuery {
    /// Window for tagged/untagged hint (same basis as backfill).
    /// `0` = entire library. Default 7.
    #[serde(default = "default_days")]
    pub days: i64,
}

/// `GET /api/auto-tag/status` — queue backlog + enabled flags (admin).
pub async fn status(
    State(state): State<AppState>,
    user: AuthUser,
    Query(q): Query<StatusQuery>,
) -> ApiResult<Json<Value>> {
    user.require_admin()?;
    let days = q.days.clamp(0, 365);
    let conn = state.db_reader.lock().await;
    let interest_enabled = db::setting_flag(&conn, "auto_tag_enabled", false);
    let ai_enabled = db::setting_flag(&conn, "ai_tag_enabled", false);
    let queue = db::auto_tag_queue_status(&conn).map_err(ApiError::from)?;
    let window = db::auto_tag_window_stats(&conn, days).map_err(ApiError::from)?;
    Ok(Json(json!({
        // The build switch wins over the stored settings: an operator who flips
        // the toggles back on in the UI still gets `enabled: false` here until
        // the binary is rebuilt with `features::TAGGING_ENABLED = true`.
        "enabled": papr_core::features::TAGGING_ENABLED && (interest_enabled || ai_enabled),
        "buildEnabled": papr_core::features::TAGGING_ENABLED,
        "interestEnabled": interest_enabled,
        "aiEnabled": ai_enabled,
        "pending": queue.pending,
        "processing": queue.processing,
        "failed": queue.failed,
        "done": queue.done,
        "lastError": queue.last_error,
        "windowDays": window.days,
        "articlesInWindow": window.articles,
        "untaggedInWindow": window.untagged,
        "taggedInWindow": window.tagged,
        // Prompts shrunk by the hard budget since boot. Non-zero means the
        // reuse vocabulary no longer fits the per-call ceiling and the tail is
        // being dropped — a signal to tidy the vocabulary, not a failure.
        "promptTrims": papr_core::auto_tag::prompt_trim_count(),
        "promptBudget": db::setting_parsed::<i64>(
            &conn,
            "ai_tag_prompt_budget",
            papr_core::auto_tag::DEFAULT_TAG_PROMPT_TOKEN_BUDGET,
        ),
    })))
}

#[derive(Deserialize)]
pub struct BackfillBody {
    /// Re-enqueue articles from the last N days (default 7, max 365).
    /// `0` = entire library (no date filter).
    #[serde(default = "default_days")]
    pub days: i64,
    /// When true, also reset `done` jobs that already have tags.
    /// Default false: never-queued + failed + done-with-zero-tags.
    #[serde(default)]
    pub force: bool,
}

fn default_days() -> i64 {
    7
}

/// `POST /api/auto-tag/backfill` — enqueue articles for tagging (admin).
///
/// Default: never-queued, `failed`, and queue rows with **zero tags**
/// (including soft-empty `done`). Skips `done` articles that already have tags.
/// `force: true` also resets those tagged `done` rows.
/// `days: 0` scans the whole library (no publish/fetch date window).
pub async fn backfill(
    State(state): State<AppState>,
    user: AuthUser,
    Json(body): Json<BackfillBody>,
) -> ApiResult<Json<Value>> {
    user.require_admin()?;
    let days = body.days.clamp(0, 365);
    let conn = state.db.lock().await;
    let enqueued =
        db::enqueue_auto_tag_backfill(&conn, days, body.force).map_err(ApiError::from)?;
    Ok(Json(json!({
        "ok": true,
        "days": days,
        "force": body.force,
        "enqueued": enqueued,
    })))
}

/// `POST /api/auto-tag/clear-queue` — soft pause: drop pending/processing/failed
/// (keep `done`). Does not auto-backfill; admin re-enqueues via backfill.
pub async fn clear_queue(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<Value>> {
    user.require_admin()?;
    let conn = state.db.lock().await;
    let cleared = db::clear_auto_tag_queue(&conn).map_err(ApiError::from)?;
    Ok(Json(json!({
        "cleared": cleared,
    })))
}

/// `POST /api/articles/{id}/auto-tag` — run the auto-tag pipeline on one
/// article synchronously (interest closed-vocab + AI free-form, as configured).
/// Any authenticated reader may call this; returns the article's tags after.
///
/// Manual tagging takes priority over the background queue: while this handler
/// runs, workers skip claiming new jobs (see `AppState::auto_tag_manual_inflight`).
pub async fn process_one(
    State(state): State<AppState>,
    _user: AuthUser,
    Path(article_id): Path<i64>,
) -> ApiResult<Json<Value>> {
    // Ensure the article exists before spending an LLM call.
    {
        let conn = state.db.lock().await;
        db::get_article(&conn, article_id).map_err(ApiError::from)?;
    }

    // Pause backlog claims for the duration of this sync call (cleared on drop).
    let _manual = state.begin_manual_auto_tag();

    auto_tag::process_article(&state.db, &state.http, article_id)
        .await
        .map_err(ApiError::from)?;

    let conn = state.db.lock().await;
    // Queue bookkeeping so status / backfill views stay consistent.
    let _ = db::mark_auto_tag_done(&conn, article_id);

    let article = db::get_article(&conn, article_id).map_err(ApiError::from)?;
    Ok(Json(json!({
        "ok": true,
        "tags": article.tags,
    })))
}

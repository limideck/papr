//! Handlers for endpoints that exist in the schema but are switched off.
//!
//! v0.2.0 stops tagging. The routes stay registered so an old client, a
//! bookmarklet or a script gets a readable answer instead of a bare 404 — 410
//! says "the feature is gone in this build", which is true and reversible.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde_json::json;

pub async fn tagging_gone() -> impl IntoResponse {
    (
        StatusCode::GONE,
        Json(json!({
            "code": "tagging_disabled",
            "message": "tagging is disabled in this release (v0.2.0); see papr_core::features",
        })),
    )
}
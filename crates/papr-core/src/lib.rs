//! papr-core — the UI-free heart of Papr.
//!
//! Everything here is free of any Tauri/desktop dependency so it can be linked
//! by both the desktop app (`papr_lib`) and the headless agent CLI (`papr-cli`).
//! It owns the SQLite schema + migrations, all typed data-access functions,
//! feed fetching/parsing/discovery, and HTML sanitization.
//!
//! The tauri-coupled refresh scheduler (progress channels) is NOT here — it
//! lives in the desktop app and is composed from the building blocks in
//! [`ingestion`].

pub mod ai;
pub mod auth;
pub mod auto_tag;
pub mod db;
pub mod entity_dict;
pub mod error;
pub mod extraction;
pub mod features;
pub mod ingestion;
pub mod interest_expand;
pub mod meili;
pub mod models;
pub mod opml;
pub mod sanitize;
pub mod search;
pub mod sync;
pub mod tag_eval;
pub mod tag_gov;
pub mod tag_taxonomy;
pub mod topic_set;
pub mod translate;
pub mod user_db;
pub mod wordcloud;
pub mod wordcloud_dict;

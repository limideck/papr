//! Build-level feature switches.
//!
//! v0.2.0 stops tagging: the automatic tagger (LLM calls), the closed-vocabulary
//! governance, the tag counters, and the tag UI are all switched off. The code
//! stays in the tree on purpose — the model, the vocabulary and the governance
//! rules are still being revised, and re-enabling should be a one-line change
//! rather than a revert of a 3k-line module.
//!
//! What "off" means in practice:
//! - no auto-tag queue is written on ingest (`db::insert_article`);
//! - no auto-tag workers, tag-counter refresh, or governance pass is spawned
//!   (`papr-server::jobs`);
//! - the tag vocabulary is not synced at boot (`papr-server::main`);
//! - tag *write* endpoints and the auto-tag endpoints answer 410 Gone
//!   (`papr-server::routes`);
//! - the front end hides every tag entry point (`src/lib/features.ts`).
//!
//! Existing rows (`tags`, `article_tags`, `tag_stats`…) are left untouched:
//! stopping a cost is not the same as deleting history. Read endpoints keep
//! working, so an old client sees the tags an article already has.

/// Whether the tagging stack is enabled in this build.
///
/// Flip to `true` and rebuild to bring the whole feature back; nothing else in
/// this module needs editing.
pub const TAGGING_ENABLED: bool = false;

/// Whether Meilisearch indexing is enabled in this build.
///
/// The search backend always has an FTS5 path, so turning this off costs no
/// functionality — only the `meili_*` settings stop being honoured and the
/// background index push stops running. The production box keeps ~4 GB of
/// Meili data that is no longer read; remove the directory when deploying.
pub const MEILI_ENABLED: bool = false;
/**
 * Build-level feature switches for the web UI.
 *
 * Keep this in sync with `crates/papr-core/src/features.rs`: the server refuses
 * the writes anyway (410), this file only decides whether the entry points are
 * rendered. v0.2.0 stops tagging — flip both to `true` and rebuild to bring it
 * back.
 */
export const TAGGING_ENABLED = false;

//! Deterministic entity tagging (P1-2).
//!
//! Roughly a third of the tags the LLM was paid to produce are entities —
//! countries, blocs, organisations, companies. That is a dictionary lookup, not
//! a judgement call: running it here removes those calls from the prompt
//! entirely and, more importantly, stops the corpus from carrying both "China"
//! and "中国", or "United States" and "US", as different tags.
//!
//! Two sources feed the dictionary:
//!  1. `data/entities.txt` — the curated seed (places, blocs, orgs, companies).
//!  2. Existing `tags` rows with `tag_type = 'entity'` plus their aliases, so an
//!     operator's additions take effect without a rebuild.
//!
//! Matching rules (from the design doc, chosen to keep false positives at zero
//! rather than maximise recall):
//!  - Latin-script names need >= 3 characters and word boundaries, so "us" can
//!    never match inside a sentence ("because us…" / "Russia").
//!  - CJK names need >= 2 characters; no boundary check (CJK has no spaces).
//!  - Longest match wins per position: "South Korea" beats "Korea", and
//!    "New Zealand" beats "Zealand"-style fragments.
//!  - At most [`MAX_ENTITIES_PER_ARTICLE`] entities per article, in text order.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use rusqlite::Connection;

use crate::error::AppResult;
use crate::models::TAG_KIND_AI;

/// Curated seed dictionary, embedded so it travels with the binary.
pub const ENTITIES_TXT: &str = include_str!("../data/entities.txt");

/// Cap per article. Beyond this the tags stop describing the story and start
/// describing the wire copy ("Iran, Iraq, Israel, …" is a region, not five
/// separate facts) — and every extra tag is sidebar noise.
pub const MAX_ENTITIES_PER_ARTICLE: usize = 5;

const MIN_LATIN_CHARS: usize = 3;
const MIN_CJK_CHARS: usize = 2;

/// One entity and its alternate spellings.
#[derive(Debug, Clone)]
pub struct Entity {
    pub name: String,
    pub aliases: Vec<String>,
}

struct Matcher {
    ac: AhoCorasick,
    /// The surface forms, in pattern order (parallel to `ac`).
    patterns: Vec<String>,
    /// Pattern index → entity index.
    pattern_entity: Vec<usize>,
    entities: Vec<Entity>,
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF      // kana
        | 0x3400..=0x4DBF    // CJK ext A
        | 0x4E00..=0x9FFF    // CJK unified
        | 0xF900..=0xFAFF    // compatibility ideographs
        | 0x20000..=0x2FA1F  // ext B+
    )
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Accept a candidate surface form as a matchable pattern.
fn usable_pattern(pat: &str) -> bool {
    if pat.chars().any(is_cjk) {
        char_len(pat) >= MIN_CJK_CHARS
    } else {
        char_len(pat) >= MIN_LATIN_CHARS
    }
}

fn parse_seed() -> Vec<Entity> {
    let mut out = Vec::new();
    for line in ENTITIES_TXT.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split('|').map(str::trim);
        let Some(name) = parts.next().filter(|n| !n.is_empty()) else {
            continue;
        };
        let aliases: Vec<String> = parts
            .filter(|a| !a.is_empty() && !a.eq_ignore_ascii_case(name))
            .map(|a| a.to_string())
            .collect();
        out.push(Entity {
            name: name.to_string(),
            aliases,
        });
    }
    out
}

/// Merge the seed with entity tags already in the database.
fn collect_entities(conn: Option<&Connection>) -> Vec<Entity> {
    let mut by_name: BTreeMap<String, Entity> = BTreeMap::new();
    for e in parse_seed() {
        by_name.insert(e.name.to_lowercase(), e);
    }
    if let Some(conn) = conn {
        let mut stmt = conn
            .prepare(
                "SELECT t.id, t.name FROM tags t
                  WHERE t.kind = ?1 AND t.tag_type = 'entity' AND t.status <> 'retired'",
            )
            .ok();
        if let Some(stmt) = stmt.as_mut() {
            let rows = stmt.query_map([TAG_KIND_AI], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            });
            if let Ok(rows) = rows {
                for row in rows.flatten() {
                    let (id, name) = row;
                    let aliases: Vec<String> = conn
                        .prepare("SELECT alias FROM tag_aliases WHERE tag_id = ?1")
                        .and_then(|mut s| {
                            let v = s
                                .query_map([id], |r| r.get::<_, String>(0))?
                                .filter_map(Result::ok)
                                .collect::<Vec<_>>();
                            Ok(v)
                        })
                        .unwrap_or_default();
                    let entry = by_name.entry(name.to_lowercase()).or_insert(Entity {
                        name: name.clone(),
                        aliases: Vec::new(),
                    });
                    for a in aliases {
                        if !entry.aliases.iter().any(|x| x.eq_ignore_ascii_case(&a)) {
                            entry.aliases.push(a);
                        }
                    }
                }
            }
        }
    }
    by_name.into_values().collect()
}

fn build(conn: Option<&Connection>) -> Matcher {
    let entities = collect_entities(conn);
    let mut patterns: Vec<String> = Vec::new();
    let mut pattern_entity: Vec<usize> = Vec::new();
    for (idx, e) in entities.iter().enumerate() {
        for surface in std::iter::once(&e.name).chain(e.aliases.iter()) {
            if !usable_pattern(surface) {
                continue;
            }
            patterns.push(surface.to_lowercase());
            pattern_entity.push(idx);
        }
    }
    // Overlapping iteration (needed to resolve "South Korea" over "Korea")
    // is only supported by the standard matcher; longest-wins is applied by
    // `matches_with` when it picks spans.
    let ac = AhoCorasickBuilder::new()
        .match_kind(MatchKind::Standard)
        .build(&patterns)
        .expect("entity dictionary patterns compile");
    Matcher {
        ac,
        patterns,
        pattern_entity,
        entities,
    }
}

/// Static (seed-only) matcher. Used by tests and by callers that have no DB.
fn static_matcher() -> &'static Matcher {
    static M: LazyLock<Matcher> = LazyLock::new(|| build(None));
    &M
}

fn boundary_ok(text: &str, start: usize, end: usize, pattern: &str) -> bool {
    // CJK patterns: no boundaries exist to check.
    if pattern.chars().any(is_cjk) || pattern.chars().all(is_cjk) {
        return true;
    }
    let before_ok = text[..start]
        .chars()
        .next_back()
        .map(|c| !c.is_alphanumeric())
        .unwrap_or(true);
    let after_ok = text[end..]
        .chars()
        .next()
        .map(|c| !c.is_alphanumeric())
        .unwrap_or(true);
    before_ok && after_ok
}

fn matches_with<'a>(m: &'a Matcher, text: &str) -> Vec<(usize, &'a Entity)> {
    let lowered = text.to_lowercase();
    // Collect every boundary-clean hit, then pick non-overlapping spans
    // preferring the longest at each position ("South Korea" over "Korea").
    let mut hits: Vec<(usize, usize, usize)> = Vec::new();
    for mat in m.ac.find_overlapping_iter(&lowered) {
        let pidx = mat.pattern().as_usize();
        if !boundary_ok(&lowered, mat.start(), mat.end(), &m.patterns[pidx]) {
            continue;
        }
        hits.push((mat.start(), mat.end(), pidx));
    }
    hits.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));

    let mut chosen: Vec<(usize, usize, usize)> = Vec::new();
    for (start, end, pidx) in hits {
        if chosen.iter().any(|(s, e, _)| start < *e && end > *s) {
            continue;
        }
        chosen.push((start, end, pidx));
        if chosen.len() >= MAX_ENTITIES_PER_ARTICLE {
            break;
        }
    }
    chosen.sort_by_key(|(start, _, _)| *start);

    let mut found: Vec<(usize, &'a Entity)> = Vec::new();
    for (start, _, pidx) in chosen {
        let entity = &m.entities[m.pattern_entity[pidx]];
        if found.iter().any(|(_, e)| e.name == entity.name) {
            continue;
        }
        found.push((start, entity));
    }
    found
}

/// Entities named in `text`, longest-match-wins, capped at
/// [`MAX_ENTITIES_PER_ARTICLE`], in text order. Seed dictionary only.
pub fn match_entities(text: &str) -> Vec<String> {
    matches_with(static_matcher(), text)
        .into_iter()
        .map(|(_, e)| e.name.clone())
        .collect()
}

/// Same as [`match_entities`] but also honours entity tags in the database.
pub fn match_entities_with(conn: &Connection, text: &str) -> Vec<String> {
    let m = build(Some(conn));
    matches_with(&m, text)
        .into_iter()
        .map(|(_, e)| e.name.clone())
        .collect()
}

/// Resolve (creating when absent) the tag row for an entity name.
fn ensure_entity_tag(conn: &Connection, name: &str) -> AppResult<i64> {
    if let Ok(id) = conn.query_row(
        "SELECT id FROM tags WHERE kind = ?1 AND name = ?2 COLLATE NOCASE",
        rusqlite::params![TAG_KIND_AI, name],
        |r| r.get::<_, i64>(0),
    ) {
        conn.execute(
            "UPDATE tags SET namespace = 'entity', tag_type = 'entity', status = 'active'
              WHERE id = ?1 AND (namespace IS NULL OR namespace <> 'closed')",
            [id],
        )?;
        return Ok(id);
    }
    conn.execute(
        "INSERT INTO tags(name, kind, namespace, tag_type, status, created_at)
         VALUES (?1, ?2, 'entity', 'entity', 'active', datetime('now'))",
        rusqlite::params![name, TAG_KIND_AI],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Attach every entity named in an article to it. Returns how many were added.
///
/// Runs before the LLM call: entities are free and deterministic, and having
/// them on the article means the prompt does not need to ask for them.
pub fn attach_for_article(conn: &Connection, article_id: i64, max_total: i64) -> AppResult<usize> {
    let (title, summary) = crate::auto_tag::load_article_text(conn, article_id)?;
    let text = format!("{title}\n{summary}");
    let names = match_entities_with(conn, &text);
    // Entity tags share the article's AI-tag budget with topics: the topics
    // describe *what the story is about*, the entities *who it is about*, and
    // an article with nine tags has neither. Topics are applied first, so what
    // remains here is the leftover budget.
    let already = crate::db::article_tag_count(conn, article_id, TAG_KIND_AI)?;
    let mut slots = (max_total - already).max(0);
    let mut added = 0usize;
    for name in names {
        if slots <= 0 {
            break;
        }
        let tag_id = ensure_entity_tag(conn, &name)?;
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO article_tags(article_id, tag_id) VALUES (?1, ?2)",
            rusqlite::params![article_id, tag_id],
        )?;
        if inserted > 0 {
            added += inserted;
            slots -= 1;
        }
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_parses_and_has_no_duplicate_names() {
        let entities = parse_seed();
        assert!(entities.len() >= 150, "seed size {}", entities.len());
        let mut seen = std::collections::HashSet::new();
        for e in &entities {
            assert!(
                seen.insert(e.name.to_lowercase()),
                "duplicate entity {}",
                e.name
            );
        }
    }

    #[test]
    fn matches_places_with_word_boundaries() {
        let got = match_entities("China and Japan met in Beijing to discuss Iran.");
        assert!(got.contains(&"China".to_string()));
        assert!(got.contains(&"Japan".to_string()));
        assert!(got.contains(&"Iran".to_string()));
    }

    #[test]
    fn does_not_match_inside_words() {
        // "us" (as in "because us") must not become the United States, and
        // "Chinatown" must not become China.
        assert!(match_entities("This surprised us all.").is_empty());
        assert!(match_entities("A story about Chinatown bakeries.").is_empty());
        assert!(match_entities("The Russian ruble slid.").contains(&"Russia".to_string()));
    }

    #[test]
    fn longest_match_wins() {
        let got = match_entities("South Korea and North Korea traded fire.");
        assert!(got.contains(&"South Korea".to_string()));
        assert!(got.contains(&"North Korea".to_string()));
        assert!(!got.contains(&"Korea".to_string()), "Korea alone is not an entity");
    }

    #[test]
    fn cjk_aliases_resolve_to_the_canonical_name() {
        let got = match_entities("中国与俄罗斯发表联合声明，谈及日本。");
        assert!(got.contains(&"China".to_string()));
        assert!(got.contains(&"Russia".to_string()));
        assert!(got.contains(&"Japan".to_string()));
    }

    #[test]
    fn caps_entities_per_article() {
        let text = "China Japan India Brazil Canada Mexico Germany France Italy Spain";
        assert_eq!(match_entities(text).len(), MAX_ENTITIES_PER_ARTICLE);
    }
}
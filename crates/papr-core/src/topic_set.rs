//! Closed topic vocabulary (P1): Domain → Topic → aliases.
//!
//! Before P1 the auto-tagger invented names freely, so 65% of the 37k tags were
//! used exactly once. The fix is not better clustering but a *smaller target*:
//! the model classifies an article into one of ~400 curated topics, and anything
//! it cannot place becomes a candidate (see `tag_candidates`, v38) that has to
//! earn promotion before it is allowed to exist as a tag.
//!
//! The vocabulary lives in `data/topic-set.json` (embedded at compile time, so
//! it ships inside the binary and never drifts from the code that reads it):
//!
//! ```json
//! { "domains": [ { "key": "Economy", "en": "Economy & Macro", "zh": "宏观经济",
//!                  "topics": { "inflation": ["通胀", "通货膨胀"] } } ] }
//! ```
//!
//! A topic key is kebab-case English; the tag *name* is that key with spaces
//! (`interest-rates` → `interest rates`), which keeps the sidebar readable while
//! the prompt emits `@interest-rates`. Aliases carry the spellings actually
//! observed in the corpus, including CJK, so a legacy tag resolves onto the
//! closed set instead of being duplicated.
//!
//! Matching is deliberately surface-based ([`surface_key`]: lowercase, letters
//! and digits only): `artificial-intelligence`, `artificial intelligence` and
//! `ArtificialIntelligence` are the same topic, which is exactly the class of
//! variant the old free-form writer used to multiply.

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::error::AppResult;

use super::models::TAG_KIND_AI;

/// The embedded vocabulary. `include_str!` keeps it a build-time constant.
pub const TOPIC_SET_JSON: &str = include_str!("../data/topic-set.json");

/// One curated topic.
#[derive(Debug, Clone)]
pub struct Topic {
    /// Stable kebab-case key, also the token the prompt asks for (`@oil-prices`).
    pub key: &'static str,
    /// Display name: the key with spaces (`oil prices`).
    pub name: &'static str,
    /// Owning L1 domain key (`Energy`).
    pub domain: &'static str,
    /// Alternate spellings, including CJK, that resolve here.
    pub aliases: Vec<&'static str>,
}

/// One L1 domain and its topics.
#[derive(Debug, Clone)]
pub struct Domain {
    pub key: &'static str,
    pub en: &'static str,
    pub zh: &'static str,
    pub topics: Vec<Topic>,
}

/// The whole vocabulary plus the surface-key index used for resolution.
pub struct TopicSet {
    pub version: u32,
    pub domains: Vec<Domain>,
    /// surface key → index into `by_key`-ordered topic list.
    index: HashMap<String, usize>,
    topics: Vec<Topic>,
}

/// Fold a label to its comparison form: lowercase, letters and digits only.
///
/// Mirrors `tag_taxonomy::surface_key` (kept separate: that one is an internal
/// detail of the tidy pass, this one is the public contract of the closed set).
pub fn surface_key(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn kebab_to_name(key: &str) -> String {
    key.replace('-', " ")
}

fn parse_set() -> TopicSet {
    #[derive(serde::Deserialize)]
    struct RawSet {
        version: u32,
        domains: Vec<RawDomain>,
    }
    #[derive(serde::Deserialize)]
    struct RawDomain {
        key: String,
        en: String,
        zh: String,
        topics: serde_json::Map<String, serde_json::Value>,
    }

    let raw: RawSet =
        serde_json::from_str(TOPIC_SET_JSON).expect("topic-set.json is not valid JSON");
    let mut domains = Vec::new();
    let mut topics: Vec<Topic> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    for d in raw.domains {
        let domain_key: &'static str = Box::leak(d.key.clone().into_boxed_str());
        let en: &'static str = Box::leak(d.en.into_boxed_str());
        let zh: &'static str = Box::leak(d.zh.into_boxed_str());
        let mut domain_topics = Vec::new();
        for (key, aliases) in d.topics {
            let key: &'static str = Box::leak(key.into_boxed_str());
            let name: &'static str = Box::leak(kebab_to_name(key).into_boxed_str());
            let aliases: Vec<&'static str> = aliases
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .map(|s| Box::leak(s.to_string().into_boxed_str()) as &'static str)
                        .collect()
                })
                .unwrap_or_default();
            let topic = Topic {
                key,
                name,
                domain: domain_key,
                aliases,
            };
            let idx = topics.len();
            // The key itself and every alias resolve here. Collisions between
            // two different topics are a build-time data bug; the first entry
            // wins so a bad vocabulary degrades instead of panicking.
            index.entry(surface_key(name)).or_insert(idx);
            for a in &topic.aliases {
                index.entry(surface_key(a)).or_insert(idx);
            }
            domain_topics.push(topic.clone());
            topics.push(topic);
        }
        domains.push(Domain {
            key: domain_key,
            en,
            zh,
            topics: domain_topics,
        });
    }

    TopicSet {
        version: raw.version,
        domains,
        index,
        topics,
    }
}

/// The vocabulary, parsed once on first use.
pub fn topic_set() -> &'static TopicSet {
    static SET: LazyLock<TopicSet> = LazyLock::new(parse_set);
    &SET
}

/// Resolve a label (topic name, alias, or prompt token) onto the closed set.
pub fn resolve(label: &str) -> Option<&'static Topic> {
    let set = topic_set();
    set.index.get(&surface_key(label)).map(|i| &set.topics[*i])
}

/// Every topic, in vocabulary order.
pub fn topics() -> &'static [Topic] {
    &topic_set().topics
}

pub fn topic_count() -> usize {
    topic_set().topics.len()
}

pub fn domain_count() -> usize {
    topic_set().domains.len()
}

/// The compact listing handed to the model: one line per domain, tokens only.
///
/// Tokens (not display names) because the reply is parsed as `@tokens`; keeping
/// both forms in the prompt wastes budget on a mapping the model can do itself.
pub fn prompt_block() -> String {
    let set = topic_set();
    let mut out = String::new();
    for d in &set.domains {
        out.push_str(d.en);
        out.push_str(": ");
        for (i, t) in d.topics.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push('@');
            out.push_str(t.key);
        }
        out.push('\n');
    }
    out
}

/// Result of seeding the vocabulary into the tag table.
#[derive(Debug, Default, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub created: usize,
    pub updated: usize,
    pub aliases_added: usize,
    pub retired: usize,
}

/// Upsert the vocabulary into `tags` as `ai` topics with `namespace='closed'`.
///
/// Idempotent and cheap enough to run on every startup: ~400 lookups by
/// `(kind, name)`. Renaming or dropping a topic in the JSON retires the old row
/// (article links survive; the sidebar hides retired tags) instead of leaving a
/// closed-namespace tag that no longer matches the vocabulary.
pub fn sync_closed_set(conn: &rusqlite::Connection) -> AppResult<SyncReport> {
    let mut report = SyncReport::default();
    let set = topic_set();
    let tx = conn.unchecked_transaction()?;

    for topic in &set.topics {
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM tags WHERE kind = ?1 AND name = ?2 COLLATE NOCASE",
                rusqlite::params![TAG_KIND_AI, topic.name],
                |r| r.get(0),
            )
            .ok();
        let id = match existing {
            Some(id) => {
                // Status is only reset on *first* adoption. A row that is
                // already `closed` carries an operator decision (`retired`) or
                // a trial flag, and re-activating it on every boot would make
                // "retire" mean nothing.
                tx.execute(
                    "UPDATE tags
                        SET namespace = 'closed',
                            tag_type = 'topic',
                            domain = ?2,
                            status = CASE WHEN namespace = 'closed' THEN status ELSE 'active' END
                      WHERE id = ?1",
                    rusqlite::params![id, topic.domain],
                )?;
                report.updated += 1;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO tags(name, kind, namespace, tag_type, domain, status, created_at)
                     VALUES (?1, ?2, 'closed', 'topic', ?3, 'active', datetime('now'))",
                    rusqlite::params![topic.name, TAG_KIND_AI, topic.domain],
                )?;
                report.created += 1;
                tx.last_insert_rowid()
            }
        };
        for alias in &topic.aliases {
            let taken: Option<i64> = tx
                .query_row(
                    "SELECT tag_id FROM tag_aliases WHERE kind = ?1 AND alias = ?2 COLLATE NOCASE",
                    rusqlite::params![TAG_KIND_AI, alias],
                    |r| r.get(0),
                )
                .ok();
            match taken {
                Some(owner) if owner == id => {}
                // Another tag already owns this spelling (a legacy free tag the
                // tidy pass pinned, say). Leave it: rewriting an alias would
                // silently move someone else's article links.
                Some(_) => {}
                None => {
                    tx.execute(
                        "INSERT INTO tag_aliases(alias, tag_id, kind) VALUES (?1, ?2, ?3)",
                        rusqlite::params![alias, id, TAG_KIND_AI],
                    )?;
                    report.aliases_added += 1;
                }
            }
        }
    }

    // Anything still flagged `closed` that the current vocabulary no longer
    // contains is stale: retire it rather than leaving a topic that the prompt
    // can no longer produce.
    let live_names: Vec<&str> = set.topics.iter().map(|t| t.name).collect();
    //
    // Scoped to `kind='ai'` on purpose: interest shelves are admin-curated and
    // also live in the closed namespace, but the vocabulary has no opinion
    // about them — retiring one there would silently empty a shelf.
    let stale: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id, name FROM tags
              WHERE namespace = 'closed' AND kind = 'ai' AND status != 'retired'",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (id, name) = row?;
            if !live_names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                out.push(id);
            }
        }
        out
    };
    for id in stale {
        tx.execute("UPDATE tags SET status = 'retired' WHERE id = ?1", [id])?;
        report.retired += 1;
    }

    // The other half of the lifecycle loop is handled in the UPDATE above: a
    // closed tag an operator retired stays retired, because the status reset is
    // gated on first adoption.
    tx.commit()?;
    Ok(report)
}

fn has_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(c as u32,
            0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF | 0x20000..=0x2FA1F)
    })
}

/// Retrieve the topics worth showing the model for this article.
///
/// The full vocabulary is ~400 topics (~1.4k tokens), which does not fit the
/// per-call budget and measurably degrades classification ("pick one of 400"
/// turns into picking none). This is the candidate-class screening step from
/// TELEClass: score every topic by lexical overlap with the text, hand the
/// model the top `limit` and let it say `@none` (or propose one new topic) when
/// none of them fit.
///
/// Scoring is deliberately crude — exact token match, prefix match for
/// inflection ("volcano" vs "volcanoes"), and substring match for CJK, which
/// has no spaces. It only has to get the right topic *into* the list; the model
/// makes the final call.
pub fn candidates_for(text: &str, limit: usize) -> Vec<&'static Topic> {
    let lowered = text.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .collect();

    let mut scored: Vec<(usize, usize)> = Vec::new();
    for (idx, t) in topics().iter().enumerate() {
        let mut score = 0usize;
        for surface in std::iter::once(t.name).chain(t.aliases.iter().copied()) {
            if surface_hit(surface, &lowered, &words) {
                // A longer, more specific surface ("oil prices" over "oil") is
                // stronger evidence than a one-word topic name.
                let len = surface.chars().count();
                score += if len > 6 { 2 } else { 1 };
            }
        }
        if score > 0 {
            scored.push((score, idx));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));

    let all = topics();
    let mut out: Vec<&'static Topic> = Vec::with_capacity(limit);
    let mut seen: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for (_, idx) in &scored {
        if out.len() >= limit {
            break;
        }
        if seen.insert(*idx) {
            out.push(&all[*idx]);
        }
    }

    // Lexical matching alone under-retrieves: a story about "the Fed" scores
    // `federal-reserve` but never `interest-rates`, because neither "interest"
    // nor "rates" appears. Classification is really a domain decision first and
    // a topic decision second, so rank the domains we already touched and fill
    // the remaining slots with their siblings — that is what lets the model
    // reach `interest-rates` from a headline that only says "Fed".
    let mut domain_score: Vec<(&'static str, usize)> = Vec::new();
    for (score, idx) in &scored {
        let dom = all[*idx].domain;
        match domain_score.iter_mut().find(|(d, _)| *d == dom) {
            Some(entry) => entry.1 += score + 1,
            None => domain_score.push((dom, *score + 1)),
        }
    }
    domain_score.sort_by_key(|(_, score)| std::cmp::Reverse(*score));

    for (dom, _) in &domain_score {
        if out.len() >= limit {
            break;
        }
        for (idx, t) in all.iter().enumerate() {
            if out.len() >= limit {
                break;
            }
            if t.domain == *dom && seen.insert(idx) {
                out.push(t);
            }
        }
    }

    // Top up so the model always has a real choice: with three candidates it
    // tends to pick one even when none apply.
    for (idx, t) in all.iter().enumerate() {
        if out.len() >= limit {
            break;
        }
        if seen.insert(idx) {
            out.push(t);
        }
    }
    out
}

/// Does `surface` occur in `lowered`/`words`?
///
/// Multi-word surfaces match when *every* component word is present, not
/// necessarily adjacent — headlines fragment phrases ("holds rates", "cuts
/// reserve requirement") far more often than they reproduce them verbatim.
fn surface_hit(surface: &str, lowered: &str, words: &[&str]) -> bool {
    let s = surface.to_lowercase();
    if has_cjk(&s) {
        return lowered.contains(&s);
    }
    // Surfaces with punctuation ("S&P", "US-China") are matched literally.
    if !s.chars().all(|c| c.is_alphanumeric() || c == ' ') {
        return lowered.contains(&s);
    }
    if !s.contains(' ') {
        return words.iter().any(|w| word_match(w, &s));
    }
    s.split_whitespace().all(|part| words.iter().any(|w| word_match(w, part)))
}

fn word_match(word: &str, surface_word: &str) -> bool {
    word == surface_word
        || (word.chars().count() >= 4 && surface_word.starts_with(word))
        || (surface_word.chars().count() >= 4 && word.starts_with(surface_word))
}

/// Topics the text lexically matches, in vocabulary order.
///
/// This is the honest signal behind `candidates_for`'s padded tail: how much of
/// the vocabulary actually fires on a given piece of text.
pub fn hit_topics(text: &str) -> Vec<&'static Topic> {
    let lowered = text.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .collect();
    topics()
        .iter()
        .filter(|t| {
            std::iter::once(t.name)
                .chain(t.aliases.iter().copied())
                .any(|surface| surface_hit(surface, &lowered, &words))
        })
        .collect()
}

/// How many topics the text actually matches, ignoring the padded tail that
/// `candidates_for` adds so the model always has a choice.
pub fn lexical_hit_count(text: &str) -> usize {
    hit_topics(text).len()
}

/// Render a candidate list grouped by domain, tokens only.
pub fn candidate_block(cands: &[&'static Topic]) -> String {
    let mut order: Vec<(&str, Vec<&str>)> = Vec::new();
    for t in cands {
        match order.iter_mut().find(|(d, _)| *d == t.domain) {
            Some((_, list)) => list.push(t.key),
            None => order.push((t.domain, vec![t.key])),
        }
    }
    let mut out = String::new();
    for (domain, keys) in order {
        out.push_str(domain);
        out.push_str(": ");
        for (i, k) in keys.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push('@');
            out.push_str(k);
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabulary_parses_and_is_big_enough() {
        let set = topic_set();
        assert_eq!(set.version, 1);
        assert!(domain_count() >= 10, "domains: {}", domain_count());
        assert!(
            topic_count() >= 300,
            "closed set must cover general news, got {}",
            topic_count()
        );
        for d in &set.domains {
            assert!(!d.topics.is_empty(), "domain {} has no topics", d.key);
            assert!(!d.en.is_empty() && !d.zh.is_empty());
        }
    }

    #[test]
    fn resolves_variants_onto_one_topic() {
        for label in [
            "interest rates",
            "interest-rates",
            "Interest Rates",
            "interestrates",
        ] {
            let t = resolve(label).unwrap_or_else(|| panic!("{label} must resolve"));
            assert_eq!(t.key, "interest-rates");
        }
        assert_eq!(resolve("通胀").unwrap().key, "inflation");
        assert_eq!(resolve("AI").unwrap().key, "artificial-intelligence");
        assert_eq!(resolve("人工智能").unwrap().key, "artificial-intelligence");
        // Entities are not topics: they belong to the entity dictionary.
        assert!(resolve("Ireland").is_none());
    }

    #[test]
    fn no_two_topics_claim_the_same_surface() {
        let mut owner: HashMap<String, &str> = HashMap::new();
        for t in topics() {
            for label in std::iter::once(t.name).chain(t.aliases.iter().copied()) {
                let key = surface_key(label);
                if let Some(prev) = owner.get(&key) {
                    assert_eq!(*prev, t.key, "label {label:?} claimed by two topics");
                }
                owner.insert(key, t.key);
            }
        }
    }

    #[test]
    fn candidates_pick_the_obvious_topic() {
        let text = "Oil prices jumped after OPEC cut output, hitting inflation expectations.";
        let cands = candidates_for(text, 40);
        let keys: Vec<&str> = cands.iter().map(|t| t.key).collect();
        assert!(keys.contains(&"oil-prices"), "got {keys:?}");
        assert!(keys.contains(&"opec"), "got {keys:?}");
        assert!(keys.len() == 40);

        // Inflection ("volcano") must still reach "volcanoes".
        let keys: Vec<&str> = candidates_for("A volcano erupted in Iceland", 40)
            .iter()
            .map(|t| t.key)
            .collect();
        assert!(keys.contains(&"volcanoes"), "got {keys:?}");

        // CJK text has no spaces; substrings still match.
        let keys: Vec<&str> = candidates_for("中国宣布下调关税，市场关注通胀", 40)
            .iter()
            .map(|t| t.key)
            .collect();
        assert!(keys.contains(&"tariffs"), "got {keys:?}");
        assert!(keys.contains(&"inflation"), "got {keys:?}");
    }

    #[test]
    fn candidate_block_groups_by_domain() {
        let cands = candidates_for("Oil prices and inflation", 20);
        let block = candidate_block(&cands);
        assert!(block.contains("Energy"));
        assert!(block.contains("@oil-prices"));
        assert!(!block.contains("@interest-rates") || block.contains("Finance"));
    }

    #[test]
    fn prompt_block_lists_every_topic_once() {
        let block = prompt_block();
        assert!(block.contains("@interest-rates"));
        assert!(block.contains("@artificial-intelligence"));
        assert_eq!(block.matches("@artificial-intelligence").count(), 1);
        // Every domain line is present.
        for d in &topic_set().domains {
            assert!(block.contains(d.en));
        }
    }
}
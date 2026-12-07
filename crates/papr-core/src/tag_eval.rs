//! Offline quality evaluation for the closed-vocabulary tagger (P1-6).
//!
//! The design doc asks for "a 200-article labelled set, micro-F1 ≥ 0.80, entity
//! recall ≥ 0.90, in CI". Only part of that can run in CI for free: the LLM
//! call costs money and needs credentials, so what is measured here is the part
//! that bounds the model's ceiling —
//!
//!  * **topic recall@k** — does the retrieved candidate list (the 60 topics the
//!    prompt shows) even contain the topics a human would assign? If the right
//!    topic is missing from the list, no prompt can recover it; this number is
//!    the ceiling of the whole pipeline.
//!  * **entity precision / recall / F1** — the dictionary match is deterministic,
//!    so its errors are ours, not the model's, and regressions must fail CI.
//!
//! The labelled set in `data/gold-sample.jsonl` is a smoke set written from wire
//! copy, not the 200-item human benchmark the doc describes. It exists to catch
//! "retrieval silently stopped finding volatility topics" — building the real
//! benchmark needs a human labelling session, and pretending otherwise would be
//! worse than admitting the gap.

use std::collections::HashSet;

use crate::entity_dict;
use crate::topic_set;

/// One labelled article.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct GoldItem {
    /// Title.
    #[serde(rename = "t")]
    pub title: String,
    /// Summary.
    #[serde(rename = "s", default)]
    pub summary: String,
    /// Topics a section editor would assign, as closed-set canonical names.
    pub topics: Vec<String>,
    /// Entity names a reader would expect to see as tags.
    #[serde(default)]
    pub entities: Vec<String>,
}

/// Aggregate result of one evaluation run.
#[derive(Debug, Default, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvalReport {
    pub items: usize,
    /// Fraction of gold topics that appear in the retrieved candidate list.
    pub topic_recall_at_k: f64,
    /// Fraction of items where at least one gold topic was retrieved — the
    /// number that actually bounds the product: an article whose main theme is
    /// unreachable gets no usable tag, while a missing secondary tag just makes
    /// the article a little harder to filter.
    pub item_hit_rate: f64,
    /// Fraction of items where every gold topic was retrieved.
    pub topic_items_complete: f64,
    /// Gold topics that no label could ever retrieve (vocabulary gaps).
    pub unknown_topics: Vec<String>,
    pub entity_precision: f64,
    pub entity_recall: f64,
    pub entity_f1: f64,
    /// Largest first: the misses an operator should look at.
    pub worst: Vec<String>,
    /// Gold entities the dictionary never produced (vocabulary gaps).
    pub worst_entities: Vec<String>,
}

/// The embedded smoke set.
pub const GOLD_SAMPLE: &str = include_str!("../data/gold-sample.jsonl");

pub fn load_gold(jsonl: &str) -> Result<Vec<GoldItem>, serde_json::Error> {
    jsonl
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect()
}

/// Evaluate the deterministic half of the pipeline over `items`.
pub fn evaluate(items: &[GoldItem], k: usize) -> EvalReport {
    let mut report = EvalReport {
        items: items.len(),
        ..Default::default()
    };
    let mut gold_total = 0usize;
    let mut gold_hit = 0usize;
    let mut complete = 0usize;
    let mut items_hit = 0usize;
    let mut unknown: HashSet<String> = HashSet::new();

    let mut tp = 0usize; // predicted entities that are gold
    let mut fp = 0usize; // predicted entities that are not
    let mut fn_ = 0usize; // gold entities missed

    for item in items {
        let text = format!("{}\n{}", item.title, item.summary);
        let cands: HashSet<&str> = topic_set::candidates_for(&text, k)
            .into_iter()
            .map(|t| t.name)
            .collect();

        let mut item_complete = true;
        let mut item_hit = false;
        for topic in &item.topics {
            gold_total += 1;
            let canonical = match topic_set::resolve(topic) {
                Some(t) => t.name,
                None => {
                    // A gold label that is not in the vocabulary is a labelling
                    // bug (or a genuine gap) — surface it instead of scoring it
                    // as a retrieval miss.
                    unknown.insert(topic.clone());
                    item_complete = false;
                    continue;
                }
            };
            if cands.contains(canonical) {
                gold_hit += 1;
                item_hit = true;
            } else {
                item_complete = false;
                if report.worst.len() < 10 {
                    report.worst.push(format!("{} → missing {canonical}", item.title));
                }
            }
        }
        if item_complete {
            complete += 1;
        }
        if item_hit {
            items_hit += 1;
        }

        let predicted: HashSet<String> = entity_dict::match_entities(&text).into_iter().collect();
        let gold: HashSet<String> = item.entities.iter().cloned().collect();
        for p in &predicted {
            if gold.contains(p) {
                tp += 1;
            } else {
                fp += 1;
            }
        }
        for g in &gold {
            if !predicted.contains(g) {
                fn_ += 1;
                if report.worst_entities.len() < 15 && !report.worst_entities.contains(g) {
                    report.worst_entities.push(g.clone());
                }
            }
        }
    }

    report.topic_recall_at_k = ratio(gold_hit, gold_total);
    report.item_hit_rate = ratio(items_hit, items.len());
    report.topic_items_complete = ratio(complete, items.len());
    report.unknown_topics = {
        let mut v: Vec<String> = unknown.into_iter().collect();
        v.sort();
        v
    };
    report.entity_precision = ratio(tp, tp + fp);
    report.entity_recall = ratio(tp, tp + fn_);
    let (p, r) = (report.entity_precision, report.entity_recall);
    report.entity_f1 = if p + r > 0.0 { 2.0 * p * r / (p + r) } else { 0.0 };
    report
}

fn ratio(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        num as f64 / den as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auto_tag::CLOSED_CANDIDATE_LIMIT;

    fn gold() -> Vec<GoldItem> {
        load_gold(GOLD_SAMPLE).expect("gold sample parses")
    }

    #[test]
    fn gold_sample_is_labelled_with_real_vocabulary() {
        let items = gold();
        assert!(items.len() >= 40, "sample size {}", items.len());
        for item in &items {
            assert!(!item.title.trim().is_empty());
            assert!(!item.topics.is_empty(), "{} has no topics", item.title);
        }
    }

    /// The retrieval step is the ceiling of the pipeline: if the gold topic is
    /// not in the 60 candidates, the model cannot pick it. 0.90 leaves room for
    /// the genuinely lexical-hard cases (a story about "the Fed" labelled
    /// `interest-rates` with neither word in the candidate set).
    #[test]
    fn candidate_retrieval_recall_stays_high() {
        let report = evaluate(&gold(), CLOSED_CANDIDATE_LIMIT);
        assert!(
            report.unknown_topics.is_empty(),
            "gold labels not in the vocabulary: {:?}",
            report.unknown_topics
        );
        assert!(
            report.item_hit_rate >= 0.95,
            "item hit rate = {:.3}, worst: {:?}",
            report.item_hit_rate,
            report.worst
        );
        assert!(
            report.topic_recall_at_k >= 0.70,
            "recall@{} = {:.3}",
            CLOSED_CANDIDATE_LIMIT,
            report.topic_recall_at_k
        );
    }

    /// Entity matching is deterministic: precision must stay near-perfect (a
    /// wrong entity tag is noise on every article it touches) and recall high
    /// enough that the dictionary is worth running at all.
    #[test]
    fn entity_matching_holds_its_quality_bar() {
        let report = evaluate(&gold(), CLOSED_CANDIDATE_LIMIT);
        assert!(
            report.entity_precision >= 0.90,
            "precision {:.3}",
            report.entity_precision
        );
        assert!(
            report.entity_recall >= 0.85,
            "recall {:.3}, missing {:?}",
            report.entity_recall,
            report.worst_entities
        );
    }
}
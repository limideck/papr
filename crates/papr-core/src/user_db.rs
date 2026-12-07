//! Per-user article state (read / starred / read-later) on top of shared feeds.
//!
//! Shared content lives in `articles`; per-user marks live in
//! `user_article_states`. The legacy `articles.is_read` / `is_starred` /
//! `read_later` columns remain for the desktop/CLI single-user path.

use crate::error::AppResult;
use crate::models::*;
use rusqlite::{params, params_from_iter, types::Value, Connection};
use crate::db::{attach_article_tags, PREVIEW_SNIPPET_CHARS};

fn state_join(user_id: i64) -> (String, Value) {
    (
        "LEFT JOIN user_article_states uas ON uas.article_id = a.id AND uas.user_id = ?"
            .into(),
        Value::Integer(user_id),
    )
}

fn article_filter_for_user(
    query: &ArticleQuery,
    unread_only: bool,
) -> (Vec<String>, Vec<Value>) {
    let mut where_clauses: Vec<String> = vec!["1=1".into()];
    let mut binds: Vec<Value> = Vec::new();

    match query {
        ArticleQuery::All => {}
        ArticleQuery::Unread => {
            where_clauses.push("COALESCE(uas.is_read, 0) = 0".into());
        }
        ArticleQuery::Starred => {
            where_clauses.push("COALESCE(uas.is_starred, 0) = 1".into());
        }
        ArticleQuery::ReadLater => {
            where_clauses.push("COALESCE(uas.read_later, 0) = 1".into());
        }
        ArticleQuery::Feed(id) => {
            where_clauses.push("a.feed_id = ?".into());
            binds.push(Value::Integer(*id));
        }
        ArticleQuery::Folder(id) => {
            where_clauses.push("f.folder_id = ?".into());
            binds.push(Value::Integer(*id));
        }
        ArticleQuery::Tag(id) => {
            // Tag clicks include the tag's direct children (parent topic →
            // nested entities), the per-user twin of `db::article_filter`.
            // Two unnamed placeholders (one per subquery side): `state_join`
            // above already occupies the first unnamed slot with the user id,
            // so an explicit `?1` here collides with it and desyncs the later
            // LIMIT/OFFSET numbering.
            where_clauses.push(
                "a.id IN (SELECT at.article_id FROM article_tags at
                           WHERE at.tag_id = ?
                              OR at.tag_id IN (SELECT id FROM tags WHERE parent_id = ?))"
                    .into(),
            );
            binds.push(Value::Integer(*id));
            binds.push(Value::Integer(*id));
        }
    }
    if unread_only && !matches!(query, ArticleQuery::Unread) {
        where_clauses.push("COALESCE(uas.is_read, 0) = 0".into());
    }
    (where_clauses, binds)
}

fn article_order(oldest_first: bool, rank_first: bool) -> String {
    let date = if oldest_first {
        "datetime(COALESCE(a.published_at, a.fetched_at)) ASC, a.id ASC"
    } else {
        "datetime(COALESCE(a.published_at, a.fetched_at)) DESC, a.id DESC"
    };
    if rank_first {
        format!("fts.rank ASC, {date}")
    } else {
        date.to_string()
    }
}

/// Feeds with per-user unread counts for the web multi-user path.
///
/// Same fix as [`list_tags_for_user`]: one aggregate pass over `articles`
/// instead of a correlated `COUNT(*)` subquery per feed.
pub fn list_feeds_for_user(conn: &Connection, user_id: i64) -> AppResult<Vec<Feed>> {
    let mut stmt = conn.prepare(
        "SELECT f.id, f.feed_url, f.site_url, f.title, f.description, f.favicon_url,
                f.folder_id, f.source_type, f.last_fetched_at, f.fetch_error,
                COALESCE(u.unread, 0),
                f.refresh_interval_min, f.auto_translate, f.open_mode
           FROM feeds f
           LEFT JOIN (
                SELECT a.feed_id, COUNT(*) AS unread
                  FROM articles a
                  LEFT JOIN user_article_states uas
                    ON uas.article_id = a.id AND uas.user_id = ?1
                 WHERE COALESCE(uas.is_read, 0) = 0
                 GROUP BY a.feed_id
           ) u ON u.feed_id = f.id
          ORDER BY f.title COLLATE NOCASE",
    )?;
    let rows = stmt
        .query_map(params![user_id], |r| {
            Ok(Feed {
                id: r.get(0)?,
                feed_url: r.get(1)?,
                site_url: r.get(2)?,
                title: r.get(3)?,
                description: r.get(4)?,
                favicon_url: r.get(5)?,
                folder_id: r.get(6)?,
                source_type: r.get(7)?,
                last_fetched_at: r.get(8)?,
                fetch_error: r.get(9)?,
                unread_count: r.get(10)?,
                refresh_interval_min: r.get(11)?,
                auto_translate: r.get::<_, i64>(12)? != 0,
                open_mode: r.get(13)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Which slice of the vocabulary a tag listing asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagScope {
    /// Tags that carry at least one article, hottest first, limited. This is
    /// what the sidebar renders — the UI can show a few hundred rows, not 37k.
    Hot,
    /// The whole vocabulary in `position` order, for the management screen,
    /// which pages and searches instead of pulling everything at once.
    All,
}

impl TagScope {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "" | "hot" => Some(TagScope::Hot),
            "all" => Some(TagScope::All),
            _ => None,
        }
    }
}

pub const TAG_PAGE_DEFAULT_LIMIT: i64 = 200;
pub const TAG_PAGE_MAX_LIMIT: i64 = 1000;

/// One request for a page of the vocabulary.
#[derive(Debug, Clone)]
pub struct TagPageQuery<'a> {
    pub kind: Option<&'a str>,
    pub scope: TagScope,
    /// Case-insensitive substring match on the tag name. Applied in SQL so the
    /// 37k-row vocabulary never has to cross the wire to be filtered.
    pub q: Option<&'a str>,
    pub limit: i64,
    pub offset: i64,
    /// Exact ids. Overrides every other filter — used to re-hydrate the one tag
    /// an open view is filtered by when it falls outside the loaded page.
    pub ids: Option<&'a [i64]>,
}

/// A page of tags plus the size of the full result set, so the UI can show
/// "200 / 3007" and page without guessing.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TagPage {
    pub items: Vec<Tag>,
    pub total: i64,
}

/// Tags for the web multi-user path, page by page.
///
/// Counts come from the v37 `tag_stats` / `tag_unread` counters (maintained by
/// triggers) instead of aggregating `article_tags` on every request: the old
/// shape cost 0.85s of CPU per load and shipped 4.2 MB of JSON, all to render
/// a list that fits on one screen. Both scopes here are index reads.
///
/// `Hot` is ordered by `tag_stats.total` so it uses `idx_tag_stats_total`
/// directly, and it appends any parent a returned child points at — the tree
/// view would otherwise orphan children whose parent fell outside the limit.
pub fn list_tags_page(
    conn: &Connection,
    user_id: i64,
    query: &TagPageQuery<'_>,
) -> AppResult<TagPage> {
    if let Some(ids) = query.ids.filter(|ids| !ids.is_empty()) {
        let placeholders = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT t.id, t.name, t.color, t.position, t.kind,
                    COALESCE(s.total, 0), COALESCE(u.unread, COALESCE(s.total, 0)),
                    t.tag_type, t.parent_id
               FROM tags t
               LEFT JOIN tag_stats s ON s.tag_id = t.id
               LEFT JOIN tag_unread u ON u.tag_id = t.id AND u.user_id = ?1
              WHERE t.id IN ({placeholders})"
        );
        let mut binds: Vec<Value> = Vec::with_capacity(ids.len() + 1);
        binds.push(Value::Integer(user_id));
        binds.extend(ids.iter().copied().map(Value::Integer));
        let mut stmt = conn.prepare(&sql)?;
        let items = stmt
            .query_map(params_from_iter(binds), row_to_tag)?
            .collect::<Result<Vec<_>, _>>()?;
        let total = items.len() as i64;
        return Ok(TagPage { items, total });
    }

    let kind = match query.kind {
        Some(k) => Some(crate::db::normalize_tag_kind(k)?),
        None => None,
    };
    let needle = query
        .q
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let limit = query.limit.clamp(1, TAG_PAGE_MAX_LIMIT);
    let offset = query.offset.max(0);

    // Filter clauses are positional (`?`) and identical for the page and the
    // count query, so the same bind vector works for both.
    let mut filter = String::from("1=1");
    let mut filter_binds: Vec<Value> = Vec::new();
    if let Some(k) = &kind {
        filter.push_str(" AND t.kind = ?");
        filter_binds.push(Value::Text(k.to_string()));
    }
    if let Some(text) = &needle {
        // LIKE is ASCII-case-insensitive in SQLite, which is all a name search
        // needs; CJK has no case to fold in the first place.
        filter.push_str(" AND t.name LIKE '%' || ? || '%'");
        filter_binds.push(Value::Text(text.clone()));
    }

    // A search result set ordered by curated position would bury the exact tag
    // the reader is looking for; any query ranks by usage instead.
    let (from_page, from_count, order) = match query.scope {
        TagScope::Hot => (
            "FROM tag_stats s
               JOIN tags t ON t.id = s.tag_id
               LEFT JOIN tag_unread u ON u.tag_id = t.id AND u.user_id = ?1",
            "FROM tag_stats s JOIN tags t ON t.id = s.tag_id",
            "ORDER BY s.total DESC, t.name COLLATE NOCASE",
        ),
        TagScope::All => (
            "FROM tags t
               LEFT JOIN tag_stats s ON s.tag_id = t.id
               LEFT JOIN tag_unread u ON u.tag_id = t.id AND u.user_id = ?1",
            "FROM tags t",
            "ORDER BY t.position, t.name COLLATE NOCASE",
        ),
    };
    if query.scope == TagScope::Hot {
        filter.push_str(" AND s.total > 0");
    }
    let order = if needle.is_some() {
        "ORDER BY COALESCE(s.total, 0) DESC, t.name COLLATE NOCASE"
    } else {
        order
    };

    let total: i64 = conn.query_row(
        &format!("SELECT COUNT(*) {from_count} WHERE {filter}"),
        params_from_iter(filter_binds.iter()),
        |r| r.get(0),
    )?;

    let sql = format!(
        "SELECT t.id, t.name, t.color, t.position, t.kind,
                COALESCE(s.total, 0), COALESCE(u.unread, COALESCE(s.total, 0)),
                t.tag_type, t.parent_id
           {from_page}
          WHERE {filter}
          {order}
          LIMIT ? OFFSET ?"
    );
    let mut binds: Vec<Value> = Vec::with_capacity(filter_binds.len() + 3);
    binds.push(Value::Integer(user_id));
    binds.extend(filter_binds);
    binds.push(Value::Integer(limit));
    binds.push(Value::Integer(offset));

    let mut stmt = conn.prepare(&sql)?;
    let mut items = stmt
        .query_map(params_from_iter(binds), row_to_tag)?
        .collect::<Result<Vec<_>, _>>()?;

    // The tree view groups children under their parent, so a child in the page
    // whose parent fell outside the limit needs that parent row shipped too.
    if query.scope == TagScope::Hot && needle.is_none() {
        let mut have: std::collections::HashSet<i64> = items.iter().map(|t| t.id).collect();
        let missing: Vec<i64> = items
            .iter()
            .filter_map(|t| t.parent_id)
            .filter(|pid| !have.contains(pid))
            .collect();
        if !missing.is_empty() {
            let placeholders = vec!["?"; missing.len()].join(",");
            let sql = format!(
                "SELECT t.id, t.name, t.color, t.position, t.kind,
                        COALESCE(s.total, 0), COALESCE(u.unread, COALESCE(s.total, 0)),
                        t.tag_type, t.parent_id
                   FROM tags t
                   LEFT JOIN tag_stats s ON s.tag_id = t.id
                   LEFT JOIN tag_unread u ON u.tag_id = t.id AND u.user_id = ?1
                  WHERE t.id IN ({placeholders})"
            );
            let mut binds: Vec<Value> = Vec::with_capacity(missing.len() + 1);
            binds.push(Value::Integer(user_id));
            binds.extend(missing.into_iter().map(Value::Integer));
            let mut stmt = conn.prepare(&sql)?;
            let parents = stmt
                .query_map(params_from_iter(binds), row_to_tag)?
                .collect::<Result<Vec<_>, _>>()?;
            for parent in parents {
                if have.insert(parent.id) {
                    items.push(parent);
                }
            }
        }
    }

    Ok(TagPage { items, total })
}

fn row_to_tag(r: &rusqlite::Row<'_>) -> rusqlite::Result<Tag> {
    Ok(Tag {
        id: r.get(0)?,
        name: r.get(1)?,
        color: r.get(2)?,
        position: r.get(3)?,
        kind: r.get(4)?,
        article_count: r.get(5)?,
        unread_count: r.get(6)?,
        tag_type: r.get(7)?,
        parent_id: r.get(8)?,
    })
}

pub fn list_articles_for_user(
    conn: &Connection,
    user_id: i64,
    query: &ArticleQuery,
    unread_only: bool,
    search: Option<&str>,
    oldest_first: bool,
    limit: i64,
    offset: i64,
) -> AppResult<Vec<ArticleSummary>> {
    list_articles_for_user_sorted(
        conn,
        user_id,
        query,
        unread_only,
        search,
        oldest_first,
        /* sort_by_relevance */ true,
        limit,
        offset,
    )
}

pub fn list_articles_for_user_sorted(
    conn: &Connection,
    user_id: i64,
    query: &ArticleQuery,
    unread_only: bool,
    search: Option<&str>,
    oldest_first: bool,
    sort_by_relevance: bool,
    limit: i64,
    offset: i64,
) -> AppResult<Vec<ArticleSummary>> {
    let (join_sql, join_bind) = state_join(user_id);
    let (mut where_clauses, mut binds) = article_filter_for_user(query, unread_only);

    let raw_search = search.map(|s| s.trim()).filter(|s| !s.is_empty());
    let compiled = raw_search.map(|s| {
        crate::wordcloud_dict::process_dict().with_dict(|dict| {
            crate::search::compile_search_with_dict(
                s,
                crate::search::SearchMode::Strict,
                Some(dict),
            )
        })
    });
    let match_nothing = raw_search.is_some()
        && compiled.as_ref().is_some_and(|c| c.is_empty());
    let has_fts = compiled
        .as_ref()
        .and_then(|c| c.match_expr.as_ref())
        .is_some();
    let has_feed = compiled
        .as_ref()
        .is_some_and(|c| !c.feed_prefixes.is_empty());

    let mut sql = format!(
        "SELECT a.id, a.feed_id, f.title, f.source_type, a.title, a.author,
                substr(a.body_text,1,{snippet_len}), a.image_url, a.url, a.published_at,
                COALESCE(uas.is_read, 0), COALESCE(uas.is_starred, 0), COALESCE(uas.read_later, 0)
         FROM articles a JOIN feeds f ON f.id = a.feed_id {join_sql} ",
        snippet_len = PREVIEW_SNIPPET_CHARS,
        join_sql = join_sql,
    );
    // join bind must come first (user_id in JOIN).
    let mut all_binds = vec![join_bind];
    let rank_first = has_fts && sort_by_relevance;
    if has_fts {
        let expr = compiled.as_ref().unwrap().match_expr.clone().unwrap();
        sql.push_str("JOIN articles_fts fts ON fts.rowid = a.id ");
        where_clauses.push("articles_fts MATCH ?".into());
        binds.push(Value::Text(expr));
    }
    if has_feed {
        for name in &compiled.as_ref().unwrap().feed_prefixes {
            where_clauses.push("unicode_lower(f.title) LIKE ?".into());
            binds.push(Value::Text(format!("{}%", name.to_lowercase())));
        }
    }
    if match_nothing {
        where_clauses.push("1=0".into());
    }
    sql.push_str("WHERE ");
    sql.push_str(&where_clauses.join(" AND "));
    // Active search defaults to FTS relevance; browse stays chronological
    // (same as `db::list_articles_sorted`).
    sql.push_str(" ORDER BY ");
    sql.push_str(&article_order(oldest_first, rank_first));
    sql.push(' ');
    sql.push_str("LIMIT ? OFFSET ?");
    binds.push(Value::Integer(limit));
    binds.push(Value::Integer(offset));
    all_binds.extend(binds);

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt
        .query_map(params_from_iter(all_binds), |r| {
            Ok(ArticleSummary {
                id: r.get(0)?,
                feed_id: r.get(1)?,
                feed_title: r.get(2)?,
                source_type: r.get(3)?,
                title: r.get(4)?,
                author: r.get(5)?,
                snippet: r.get(6)?,
                image_url: r.get(7)?,
                url: r.get(8)?,
                published_at: r.get(9)?,
                is_read: r.get::<_, i64>(10)? != 0,
                is_starred: r.get::<_, i64>(11)? != 0,
                read_later: r.get::<_, i64>(12)? != 0,
                tags: Vec::new(),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    attach_article_tags(conn, &mut rows)?;
    Ok(rows)
}

/// Ranked-id variant used by the Meili search path: the backend already
/// ranked articles (`ids` in relevance order); this fetches the summaries
/// that survive the current per-user filters (kind/unread/tag/feed),
/// preserves the Meili order, and paginates over the surviving set.
///
/// Read-state semantics are identical to [`list_articles_for_user_sorted`]
/// (per-user `user_article_states` via `state_join`), so the UI treats both
/// engines the same. Date / oldest-first sort requests are not expressible
/// here — callers fall back to FTS for those.
///
/// Performance: candidate pools can be wide (up to the 2000-id Meili cap),
/// and these ids are scattered across a large table whose rows embed full
/// article text. Full-row materialisation over every candidate measured
/// seconds on production, so this runs in two passes: a cheap pass that
/// reads only `a.id` (+ the state/filter joins) across all candidates to
/// determine which survive and where the page falls, then an expensive pass
/// that materialises the preview rows (title/feed/snippet/state) — and
/// tags — for just the requested page.
pub fn list_articles_for_user_in_ids(
    conn: &Connection,
    user_id: i64,
    query: &ArticleQuery,
    unread_only: bool,
    ids: &[i64],
    limit: i64,
    offset: i64,
) -> AppResult<Vec<ArticleSummary>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let (join_sql, join_bind) = state_join(user_id);
    let (where_clauses, binds) = article_filter_for_user(query, unread_only);
    let where_sql = if where_clauses.is_empty() {
        String::new()
    } else {
        format!(" AND {}", where_clauses.join(" AND "))
    };

    // Pass 1 — which candidates survive the per-user filters, in Meili order.
    let mut surviving: Vec<i64> = Vec::new();
    for chunk in ids.chunks(400) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT a.id FROM articles a JOIN feeds f ON f.id = a.feed_id {join_sql}
             WHERE a.id IN ({placeholders}){where_sql}",
            join_sql = join_sql,
        );
        let mut all = vec![join_bind.clone()];
        for id in chunk {
            all.push(Value::Integer(*id));
        }
        all.extend(binds.iter().cloned());
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(all), |r| r.get::<_, i64>(0))?;
        for row in rows {
            surviving.push(row?);
        }
    }
    if surviving.is_empty() {
        return Ok(Vec::new());
    }
    // `surviving` is already in Meili order (chunks preserved the input order
    // and `ids` carried duplicates never occur); drop any repeats defensively.
    surviving.dedup();

    let total = surviving.len();
    let start = (offset as usize).min(total);
    let end = ((offset + limit) as usize).min(total);
    if start >= end {
        return Ok(Vec::new());
    }
    let page_ids = &surviving[start..end];

    // Pass 2 — materialise the requested page only.
    let order: std::collections::HashMap<i64, usize> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| (*id, i))
        .collect();
    let mut page: Vec<ArticleSummary> = Vec::with_capacity(page_ids.len());
    for chunk in page_ids.chunks(400) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT a.id, a.feed_id, f.title, f.source_type, a.title, a.author,
                    substr(a.body_text,1,{snippet_len}), a.image_url, a.url, a.published_at,
                    COALESCE(uas.is_read, 0), COALESCE(uas.is_starred, 0), COALESCE(uas.read_later, 0)
             FROM articles a JOIN feeds f ON f.id = a.feed_id {join_sql}
             WHERE a.id IN ({placeholders})",
            snippet_len = PREVIEW_SNIPPET_CHARS,
            join_sql = join_sql,
        );
        let mut all = vec![join_bind.clone()];
        for id in chunk {
            all.push(Value::Integer(*id));
        }
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(all), |r| {
                Ok(ArticleSummary {
                    id: r.get(0)?,
                    feed_id: r.get(1)?,
                    feed_title: r.get(2)?,
                    source_type: r.get(3)?,
                    title: r.get(4)?,
                    author: r.get(5)?,
                    snippet: r.get(6)?,
                    image_url: r.get(7)?,
                    url: r.get(8)?,
                    published_at: r.get(9)?,
                    is_read: r.get::<_, i64>(10)? != 0,
                    is_starred: r.get::<_, i64>(11)? != 0,
                    read_later: r.get::<_, i64>(12)? != 0,
                    tags: Vec::new(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        page.extend(rows);
    }
    page.sort_by_key(|r| order.get(&r.id).copied().unwrap_or(usize::MAX));
    attach_article_tags(conn, &mut page)?;
    Ok(page)
}

pub fn article_index_for_user(
    conn: &Connection,
    user_id: i64,
    query: &ArticleQuery,
    unread_only: bool,
    oldest_first: bool,
    article_id: i64,
) -> AppResult<Option<i64>> {
    let (join_sql, join_bind) = state_join(user_id);
    let (where_clauses, mut binds) = article_filter_for_user(query, unread_only);
    let sql = format!(
        "SELECT pos FROM (
             SELECT a.id AS aid,
                    ROW_NUMBER() OVER (ORDER BY {order}) - 1 AS pos
             FROM articles a JOIN feeds f ON f.id = a.feed_id {join_sql}
             WHERE {where_sql}
         ) WHERE aid = ?",
        order = article_order(oldest_first, false),
        join_sql = join_sql,
        where_sql = where_clauses.join(" AND "),
    );
    let mut all_binds = vec![join_bind];
    all_binds.append(&mut binds);
    all_binds.push(Value::Integer(article_id));
    let pos = conn
        .prepare(&sql)?
        .query_row(params_from_iter(all_binds), |r| r.get::<_, i64>(0))
        .optional()?;
    Ok(pos)
}

pub fn get_article_for_user(
    conn: &Connection,
    user_id: i64,
    id: i64,
) -> AppResult<ArticleDetail> {
    let mut detail = conn.query_row(
        "SELECT a.id, a.feed_id, f.title, f.source_type, a.title, a.author, a.url,
                a.content_html, a.extracted_html, a.image_url, a.published_at,
                COALESCE(uas.is_read, 0), COALESCE(uas.is_starred, 0), COALESCE(uas.read_later, 0),
                a.ai_summary, a.translated_html, a.translated_lang
         FROM articles a
         JOIN feeds f ON f.id = a.feed_id
         LEFT JOIN user_article_states uas ON uas.article_id = a.id AND uas.user_id = ?2
         WHERE a.id = ?1",
        params![id, user_id],
        |r| {
            Ok(ArticleDetail {
                id: r.get(0)?,
                feed_id: r.get(1)?,
                feed_title: r.get(2)?,
                source_type: r.get(3)?,
                title: r.get(4)?,
                author: r.get(5)?,
                url: r.get(6)?,
                content_html: r.get(7)?,
                extracted_html: r.get(8)?,
                image_url: r.get(9)?,
                published_at: r.get(10)?,
                is_read: r.get::<_, i64>(11)? != 0,
                is_starred: r.get::<_, i64>(12)? != 0,
                read_later: r.get::<_, i64>(13)? != 0,
                ai_summary: r.get(14)?,
                translated_html: r.get(15)?,
                translated_lang: r.get(16)?,
                enclosures: Vec::new(),
                tags: Vec::new(),
            })
        },
    )?;
    let mut stmt =
        conn.prepare("SELECT url, mime_type, length FROM enclosures WHERE article_id = ?1")?;
    detail.enclosures = stmt
        .query_map(params![id], |r| {
            Ok(Enclosure {
                url: r.get(0)?,
                mime_type: r.get(1)?,
                length: r.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    detail.tags = crate::db::tags_for_article(conn, id)?;
    Ok(detail)
}

fn upsert_flag(
    conn: &Connection,
    user_id: i64,
    article_id: i64,
    column: &str,
    value: bool,
) -> AppResult<()> {
    // Ensure a row exists, then set the one flag.
    conn.execute(
        "INSERT INTO user_article_states(user_id, article_id, is_read, is_starred, read_later)
         VALUES (?1, ?2, 0, 0, 0)
         ON CONFLICT(user_id, article_id) DO NOTHING",
        params![user_id, article_id],
    )?;
    let sql = format!(
        "UPDATE user_article_states SET {column} = ?3 WHERE user_id = ?1 AND article_id = ?2"
    );
    conn.execute(&sql, params![user_id, article_id, value as i64])?;
    Ok(())
}

pub fn set_read_for_user(
    conn: &Connection,
    user_id: i64,
    article_id: i64,
    read: bool,
) -> AppResult<()> {
    upsert_flag(conn, user_id, article_id, "is_read", read)
}

pub fn set_starred_for_user(
    conn: &Connection,
    user_id: i64,
    article_id: i64,
    starred: bool,
) -> AppResult<()> {
    upsert_flag(conn, user_id, article_id, "is_starred", starred)
}

pub fn set_read_later_for_user(
    conn: &Connection,
    user_id: i64,
    article_id: i64,
    value: bool,
) -> AppResult<()> {
    upsert_flag(conn, user_id, article_id, "read_later", value)
}

pub fn mark_all_read_for_user(
    conn: &Connection,
    user_id: i64,
    query: &ArticleQuery,
) -> AppResult<usize> {
    let (pred, id): (&str, Option<i64>) = match query {
        ArticleQuery::All | ArticleQuery::Unread => ("1", None),
        ArticleQuery::Starred => ("COALESCE(uas.is_starred, 0) = 1", None),
        ArticleQuery::ReadLater => ("COALESCE(uas.read_later, 0) = 1", None),
        ArticleQuery::Feed(id) => ("a.feed_id = ?1", Some(*id)),
        ArticleQuery::Folder(id) => (
            "a.feed_id IN (SELECT id FROM feeds WHERE folder_id = ?1)",
            Some(*id),
        ),
        ArticleQuery::Tag(id) => (
            "a.id IN (SELECT article_id FROM article_tags WHERE tag_id = ?1)",
            Some(*id),
        ),
    };

    let tx = conn.unchecked_transaction()?;
    // Upsert is_read=1 for matching articles. ON CONFLICT only flips is_read so
    // existing star / read-later flags on the row are preserved.
    let n = if let Some(scope_id) = id {
        let pred = pred.replace("?1", "?2");
        let sql = format!(
            "INSERT INTO user_article_states(user_id, article_id, is_read, is_starred, read_later)
             SELECT ?1, a.id, 1, 0, 0
             FROM articles a
             LEFT JOIN user_article_states uas ON uas.article_id = a.id AND uas.user_id = ?1
             WHERE {pred} AND COALESCE(uas.is_read, 0) = 0
             ON CONFLICT(user_id, article_id) DO UPDATE SET is_read = 1"
        );
        tx.execute(&sql, params![user_id, scope_id])?
    } else {
        let sql = format!(
            "INSERT INTO user_article_states(user_id, article_id, is_read, is_starred, read_later)
             SELECT ?1, a.id, 1, 0, 0
             FROM articles a
             LEFT JOIN user_article_states uas ON uas.article_id = a.id AND uas.user_id = ?1
             WHERE {pred} AND COALESCE(uas.is_read, 0) = 0
             ON CONFLICT(user_id, article_id) DO UPDATE SET is_read = 1"
        );
        tx.execute(&sql, params![user_id])?
    };
    tx.commit()?;
    Ok(n)
}

pub fn smart_counts_for_user(conn: &Connection, user_id: i64) -> AppResult<(i64, i64, i64)> {
    Ok(conn.query_row(
        "SELECT
            (SELECT COUNT(*) FROM articles a
               LEFT JOIN user_article_states uas ON uas.article_id = a.id AND uas.user_id = ?1
              WHERE COALESCE(uas.is_read, 0) = 0),
            (SELECT COUNT(*) FROM user_article_states WHERE user_id = ?1 AND is_starred = 1),
            (SELECT COUNT(*) FROM user_article_states WHERE user_id = ?1 AND read_later = 1)",
        params![user_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?)
}

// Need OptionalExtension for article_index_for_user
use rusqlite::OptionalExtension;

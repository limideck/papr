# 停用打标签（v0.2.0）

2026-12-08。决定：打标签这条线（AI 自动打标 + 闭集词表 + 标签治理 + 标签 UI）和 Meilisearch 索引一起停掉，观察一段时间再决定下一步。代码保留，不做物理删除——词表、prompt、治理规则还在改，将来恢复应该是一次开关，不是 revert 一个 3k 行的模块。

## 停掉的范围

| 层 | 行为 |
|---|---|
| 入库 | `db::insert_article` 不再写 `auto_tag_queue`，队列不增长 |
| 后台 | 不起 auto-tag worker、不起 `tag_stats` 计数刷新、不起 `tag_gov` 治理；启动不再 sync 词表 |
| API 写 | 建/改/删标签、合并、别名、层级、审核、屏蔽、reorder、`/api/articles/{id}/auto-tag`、backfill、clear-queue 全部返回 **410 `tagging_disabled`** |
| API 读 | `GET /api/tags`、`GET /api/tags/{id}`、review-queue、suppressed、aliases 仍然可用（老客户端不会崩，文章上已有的标签照旧能读） |
| CLI | `papr tag …` 全部子命令直接报 "tagging is disabled in this build" |
| 前端 | 侧栏「标签」tab、Feeds 下的 interest 标签区、阅读页 TagPicker、列表行标签、设置里的「自动打标」整段都不渲染 |
| 搜索 | 不再起 meili_sync_loop；搜索固定走 FTS5（线上 `search_engine` 本来就是 `fts`，Meili 从没真正在线上跑过） |

## 开关在哪

- 后端：`crates/papr-core/src/features.rs` → `TAGGING_ENABLED` / `MEILI_ENABLED`
- 前端：`src/lib/features.ts` → `TAGGING_ENABLED`

两边都要改，然后重新构建。后端是硬闸门（410 从这里来），前端只管入口是否渲染。

## 没动的东西

- `tags` / `article_tags` / `tag_stats` / `tag_unread` / `tag_candidates` / `tag_gov_log` 全部原样保留，一条没删。
- `wordcloud`（词云）、翻译、摘要、AI 问答这些跟标签无关的 AI 功能不受影响。
- 迁移链没动，下一个迁移仍是 v39。

## 被 ignore 的测试

4 条测试断言的是"入库即入队"的旧契约，v0.2.0 下这个契约被开关拿掉了：

- `auto_tag::tests::{backfill_requeues_done_untagged_skips_tagged, clear_queue_drops_active_keeps_done, enqueue_helpers_roundtrip}`
- `db::tests::stale_articles_are_not_enqueued_for_auto_tag`

都加了 `#[ignore = "queue-on-ingest is off in v0.2.0 …"]`，开关翻回来时一起恢复。

## 上线动作（v0.2.0）

1. 备份库（沿用 `/product/backup/`，zstd）。
2. 换二进制 + `dist`，重启 `papr-server`。
3. 库里把两个开关落成 0：`ai_tag_enabled=0`、`auto_tag_enabled=0`（二进制已经是硬闸门，这一步是让状态和历史配置对齐，避免以后误读）。
4. 停 Meili：进程本来就没跑，直接删 `/product/meili/data`（4.3G）。二进制和配置留着，将来要回来重新建索引即可。
5. 验证：`/api/articles` 200、`POST /api/articles/{id}/auto-tag` 410、日志里有 "tagging disabled in this build"，`ps` 里没有 auto-tag worker。

## 为什么这么做

- 打标是这套系统里唯一的持续 LLM 支出，而且是唯一一个"模型输出直接写库"的路径。
- P1 的闭集词表能跑，但 20 条样本就暴露了 4 个真问题（实体误配、词表缺口、日文盲区、预算顺序），说明它离"无人工盯"还差得远。继续留着跑，只是在给一个还不成熟的东西付钱。
- Meili 是 4.3G 死数据 + 一套没人读的索引，服务器磁盘 87%，先把它腾出来。
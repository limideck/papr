# 标签系统重构方案

2026-12-07 · 基于线上库快照（2,696,523,776 字节，`articles` 123,241 行）实测

---

## 0. 结论先说

三个毛病，一个根子。

**读路径**不是"SQL 慢"，是接口设计把存储结构直接暴露给了前端：`GET /api/tags` 每次返回全量 37,542 个标签、4.25 MB，侧边栏每开一次页面就拉一次。不管 SQL 怎么优化，这个形状本身就是错的。

**词表**不是"标签太多"，是**没有准入门槛**。37,528 个 AI 标签里 24,491 个（65.3%）只出现在一篇文章上，而且每天还在以 35~55 个的速度新增。任何一个模型，只要被允许自由造词且造完立刻生效，都必然收敛到今天这个分布。

**打标 prompt** 的复用窗口是"全局按使用量 top-150"，这个窗口只覆盖了 71.3% 的历史打标。剩下 28.7% 的选择，模型是在**看不见已有词**的情况下重新造的——这部分正是重复词的主要来源。

所以重构方向不是"再优化一下"，是把打标从**自由生成**改成**闭集分类 + 实体抽取 + 严格准入的候选池**，把读接口从**全量下发**改成**按需分页**。

---

## 1. 现状画像（全部为线上库实测）

### 1.1 规模

| 指标 | 数值 |
|---|---|
| 文章 | 123,241 |
| 标签总数 | 37,542（ai 37,528 / interest 14） |
| 文章-标签关联 | 610,660 |
| 平均标签/篇 | 4.66（上限 5，`max=5`） |
| 没有任何 AI 标签的文章 | 2,082 |
| tag_aliases | 179 |
| tag_suppressions | 0 |

### 1.2 使用分布（AI 标签）

| 被引用次数 | 标签数 | 占比 |
|---|---|---|
| 1 | 24,491 | 65.3% |
| 2–4 | 8,168 | 21.8% |
| 5–29 | 3,821 | 10.2% |
| 30+ | 1,048 | 2.8% |

反过来算覆盖率：**3,007 个标签就覆盖了 90% 的打标**，13,051 个覆盖到 ≥2 次。也就是说真正在干活的词表规模在 3 千量级，另外 3.4 万个是纯噪声——它们既不会被浏览，也不会被复用，只是在拖慢每一次查询。

### 1.3 增长曲线

`tags.created_at`（v34 才有，之前的 33,358 个标记为 pre-v34）：

| 月份 | 新增 |
|---|---|
| 2026-09 | +1,295 |
| 2026-10 | +1,441 |
| 2026-11 | +1,203 |
| 2026-12（前 6 天） | +231 |

近 14 天日均 35~56 个。**这是一个稳定的线性增长**，说明它不是某次事故留下的垃圾，而是当前机制的正常产出。按这个速度，一年后再涨 1.5 万，`/api/tags` 会到 6 MB。

### 1.4 结构几乎没建起来

| tag_type | 数量 |
|---|---|
| NULL | 36,973 |
| topic | 434 |
| entity | 135 |

有父级的只有 99 个。v32/v35 设计的"Domain → Topic → Entity"三层，实际上只有 `papr tag tidy` 手动跑过的那一小撮有结构，其余是 3.7 万个平铺字符串。

### 1.5 prompt 与成本

`ai_usage` 里 `auto-tag` 共 144,408 次调用：

| 月份 | 调用 | prompt tokens | 单次均值 |
|---|---|---|---|
| 2026-08 | 50,921 | 993,814,051 | **19,517** |
| 2026-09 | 28,804 | 20,531,124 | 713 |
| 2026-10 | 30,596 | 21,943,672 | 717 |
| 2026-11 | 28,905 | 20,748,071 | 718 |
| 2026-12 | 5,182 | 3,723,277 | 718 |

8 月单次 1.95 万 token、单月近 10 亿，之后掉到 715 左右（单次最大还出现过 80,855）。**prompt 拼装没有任何硬预算**，一次列表没截断就会 27 倍成本，而且不会有任何报错——这个风险还在。

### 1.6 读路径实测

- `GET /api/tags` payload 4,249,771 字节，平均 113 字节/标签
- 线上热态 0.85s，冷缓存首击 3.5–5.5s
- 底层 SQL 要扫 564,652 行 `article_tags` 再做 `user_article_states` 左连接聚合
- 前端三处调用：`Sidebar.tsx:118`（全量，每次加载）、`TagManageDialog.tsx:60`（按 kind 全量）、`TagPicker.tsx:53`（只取 interest，14 个，没问题）
- 按 `unread>0` 过滤也没用：28,637 个标签都有未读

---

## 2. 根因分层

**L1 机制层：词表无边界。** 模型可以无限制造词，造完即成为一级公民（`create_tag` 直接写 `tags`）。没有试用期、没有全局上限、没有审批。

**L2 上下文层：复用窗口选错了维度。** `top_tag_names(kind='ai', 150)` 按**全局使用量**取前 150。对一个长尾词表来说，这个窗口永远只覆盖头部；长尾词每次都要重新发明。71.3% 的覆盖率就是这个窗口的天花板。

**L3 语义层：没有闭集。** 69.2% 的打标是**推断型主题**（AI、business、culture、technology、politics、economy、legal、semiconductors、stock market……），只有 30.8% 是正文里字面出现的实体（NVIDIA、Chile、Russia）。推断型主题本来就应该用一套受控主题词表做多标签分类，而不是让模型每篇现编。

**L4 治理层：没有闭环。** `papr tag tidy` 是个手动 CLI，跑不跑看人。建了 v32 层级、v34 反馈（suppression）、v35 domain、v36 interest definition，但没有一个定期任务在维护它们。suppressions 至今 0 条，说明用户侧的负反馈通道没人用，也没接到日常流程里。

**L5 读层：把库结构当接口。** 全量下发 + 每次实时聚合。

**L6 成本层：prompt 无预算。** 8 月的事故证明它能悄悄涨 27 倍。

---

## 3. 目标与非目标

要达成的（都可量化验收，见 §7）：

- 可见词表有界：active 标签 ≤ 3,000
- 单例率从 65.3% 降到 ≤ 15%
- `GET /api/tags` p95 ≤ 100ms，payload ≤ 200KB
- 打标 token 硬预算 ≤ 1,000/篇，超了截断并记指标
- 新词必须过试用期，日增 ≤ 30

明确不做的：

- 不引入向量库/嵌入模型（理由见 §4 中方案 C 的评估）
- 不动搜索链路（Meili 是独立问题，FTS/中文分词那条线单聊）
- 不追求"每篇文章标签更多更细"，恰恰相反，目标是**更少、更稳、更能聚合**

---

## 4. 三条路线

### A. 维持自由生成，靠定期合并收口

现状 + 把 `tag tidy` 变成定时任务。

- 成本最低（就是把 CLI 挂到 cron）
- 但只是"边涨边割"：词表仍会每月涨 1.3k，只是被周期性压回去；合并本身要花 LLM 钱，且每次都可能有误合并
- 不解决 prompt 看不见长尾的根本问题

结论：**不够**，但它是 P0 必须做的一步（清存量）。

### B. 闭集词表 + 实体抽取 + 候选池（推荐）

把打标拆成两条物理上不同的路：

1. **实体层**（30.8%）：正文里字面出现的实体，用词典匹配（Aho-Corasick）直接命中，零 LLM 成本，名字稳定。词典来自现有 135 个 entity 标签 + wordcloud 已有的 234 个实体 + 标签别名表。
2. **主题层**（69.2%）：一套人工维护的闭集主题（初始 300–800 个，两层：Domain → Topic），模型只做**多标签分类**，从候选中选，不造词。
3. **候选池**：模型确实遇到词表覆盖不到的东西时，输出 `@new:<name>`，进 `tag_candidates` 表，**不**成为正式标签。累计到 5 篇不同文章命中、或人工确认，才提升为 trial → active。

这套结构在文献里是标准做法：AgenticTagger 的一篇论文明确指出开放式生成会导致 high cardinality、低性能的描述符，解决方案就是"先建低基数层级词表，再让 LLM 在词表内选择"；ASOasis 的自动打标工程实践给出的量级也是"多数企业场景 100–2,000 个标签，从小的开始扩"。

代价：要人工定主题词表（一次性的活，1–2 天），之后靠治理演进。

### C. 向量检索候选 + LLM 选择

把候选从"全局词表"换成"按文章内容检索的 top-k 标签"（embedding kNN）。

- 效果理论上最好，能自动覆盖长尾
- 但要引入嵌入模型（DeepSeek 没有 embedding 接口）、向量索引、增量更新，线上多一个常驻组件和一个新的故障点；对一个单机 SQLite 的 RSS 阅读器来说不成比例
- 我在线上数据上试过一个便宜的近似方案（词法倒排检索 top-20 候选），**recall@20 只有 8.3%**——因为 69% 的标签是推断型主题，词法上根本不出现。这反过来证明：**候选检索解决不了问题，闭集才是关键**

结论：**不做**。等 active 词表真的涨到 5,000 以上、且 B 的分类精度不够时再考虑；那时也是先在离线跑 embedding 聚类做治理，而不是上线时检索。

---

## 5. 推荐方案（B）详细设计

### 5.1 数据模型（新增 v37 迁移）

```sql
-- tags 增加状态与统计
ALTER TABLE tags ADD COLUMN status TEXT NOT NULL DEFAULT 'active';  -- trial | active | retired
ALTER TABLE tags ADD COLUMN namespace TEXT NOT NULL DEFAULT 'ai';   -- ai | topic | entity

-- 候选池：模型想造但还没转正的词
CREATE TABLE tag_candidates (
  id          INTEGER PRIMARY KEY,
  name        TEXT NOT NULL,
  surface_key TEXT NOT NULL,           -- lower + 仅字母数字，抵消大小写/连字符
  hits        INTEGER NOT NULL DEFAULT 0,
  sample_article_ids TEXT,             -- 最近几条证据，便于人工判断
  created_at  TEXT NOT NULL DEFAULT (datetime('now')),
  updated_at  TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE UNIQUE INDEX idx_tag_candidates_surface ON tag_candidates(surface_key);

-- 计数下推：读路径不再扫 article_tags
CREATE TABLE tag_stats (
  tag_id INTEGER PRIMARY KEY REFERENCES tags(id) ON DELETE CASCADE,
  total  INTEGER NOT NULL DEFAULT 0,
  unread INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);
```

`tag_stats` 的维护点（全部是已有的写路径，加一行增量更新）：

- `set_article_tag(on=true/false)` → total ±1
- 标记已读/未读 → unread ±1（注意批量标记已读要一次性重算受影响标签，不能逐条）
- 删除文章 / 合并标签 → 重算相关行
- 兜底：每日一次 `REFRESH`（全量 group by 重写，2.7G 库上约 1 秒）

风险点：`mark_all_read` 会一次影响上万个标签，必须走"先算 delta 再批量 UPDATE"，不能 N 次单条更新。

### 5.2 写路径（打标）

新的 `process_article` 顺序：

1. **实体**：标题 + 摘要过一遍 Aho-Corasick（词典 = entity 标签 ∪ wordcloud 实体 ∪ 别名），命中的直接写 `article_tags`，不再问模型。词典变更时重建自动机（一次 `Arc` 替换，几毫秒）。
2. **主题**：把闭集主题按 domain 分组塞进 prompt（每 domain 一行，形如 `tech: ai, chips, semiconductors, cloud, ...`），要求模型只能从列表里选，输出 `@topic`。
3. **兜底候选**：若模型认为没有合适的，允许输出 `@new:<name>`（每篇最多 1 个）。服务端**不建标签**，只 `INSERT OR UPDATE tag_candidates ... hits = hits + 1`，同时把当前文章 id 记进 `sample_article_ids`。
4. **准入**：`tag_candidates.hits >= 5` → 自动晋升为 `status='trial'` 的正式标签（不进 UI 列表，但参与复用）；trial 被复用 ≥ 5 篇 或 人工确认 → `active`。
5. **硬上限**：`SELECT count(*) FROM tags WHERE status='active'` ≥ 3,000 时，`@new:` 一律拒收（只计数，不晋升），并在日志里报一条 `tag_vocab_full`。

prompt 预算：拼装完做一次 token 估算（字符数/3 的粗估就够），超过 1,000 就按 domain 轮转裁剪候选列表，**保证上限**。8 月那 19.5k token/次的事故不该有机会重演。

### 5.3 读路径

接口改造：

```
GET /api/tags?scope=hot&limit=200           # 侧边栏用：按 total desc 取前 N
GET /api/tags?scope=all&offset=&limit=50    # 管理页用：分页
GET /api/tags?q=iran                        # 搜索（name + alias 前缀匹配）
GET /api/tags/tree?root=<domain>            # 树形浏览，只返回有子级的节点
```

默认 `scope=hot`，`limit` 上限 500。SQL 变成 `SELECT ... FROM tags t LEFT JOIN tag_stats s ON s.tag_id=t.id WHERE t.status='active' ORDER BY s.total DESC LIMIT ?`——37k 行全表扫 + 3 行 join，实测应在 20–40ms；实际上线后 `status='active'` 只剩 3k 行，更快。

前端：

- `Sidebar.tsx` 改成 `listTags({scope:'hot', limit:200})`，标签区顶部加一个搜索框，输入走 `q=`（防抖 300ms）
- `TagManageDialog` 用分页 + 搜索，不再一次拉全量
- `TagPicker` 不动（本来就只拉 14 个 interest）

`react-query` 的 `["tags"]` key 要拆成 `["tags","hot"]` / `["tags",{q}]`，避免搜索把侧边栏缓存冲掉。

### 5.4 治理闭环

每周一次（`jobs.rs` 里加一个 6 小时 tick、实际按周判断是否到期）：

1. 候选池里 `hits >= 5` 的自动晋升
2. `status='trial'` 且 30 天没被复用的 → `retired`（软删，不物理删，保留历史关联）
3. `total = 0` 且创建超过 7 天的 ai 标签 → `retired`
4. 每月一次 `tag tidy`（已有的 LLM 聚类）处理新增长尾
5. 治理结果写一条 `tag_gov_log`，前端设置页能看到"本周合并了 N 个、退役了 M 个"

---

## 6. 分阶段计划

### 2026-12（本月）

| # | 任务 | 产出 | 工时 |
|---|---|---|---|
| P0-1 | `papr tag tidy` 跑一次存量：只处理用量 ≥3 的同义词聚类 + 层级建议 | 同义词收敛、层级就位；**缩表交给 P1 闭集**（见下方实测修正） | 1 天（含人工审核计划文件） |
| P0-2 | `/api/tags` 加 `scope/limit/offset/q`，默认 hot 200 | 接口 p95 ≤ 100ms，payload ≤ 100KB | 1.5 天 |
| P0-3 | `tag_stats` 表 + 写路径增量维护 + 每日兜底刷新 | 读路径不再扫 564k 行 | 2 天 |
| P0-4 | `Sidebar.tsx` 改 hot + 搜索，`TagManageDialog` 改分页 | 首屏少拉 4MB | 1 天 |
| P0-5 | prompt 加硬预算（估算 + 裁剪 + 超限指标） | 单次 token 上限 1,000，日成本可预测 | 0.5 天 |
| P0-6 | 发布 v0.1.29，观察一周 | `/api/tags` 曲线、错误率 | — |

P0 结束时的状态：**界面不再慢，存量噪音清掉，成本封顶**。这一步不改打标逻辑，风险最低，可以独立发版。

#### 实测修正：tidy 达不到"37.5k → 8k"

在线上库副本上实跑 `papr tag tidy --kind ai --min-count 3 --max-tags 800 --batch-size 60`（只出计划，未 apply），结果与上面的预期差一个量级：

- 词表画像：37,528 个 ai 标签，其中 24,491 个只挂 1 篇（65%）；2–4 次 8,168 个，5–19 次 3,412 个，20–99 次 1,076 个，100+ 次 381 个。
- 计划产出：**23 组同义词、47 个成员、净减少 24 个标签**；另有 532 条层级（hierarchy）建议。

原因是机制性的，不是参数没调好：`build_plan` 只对用量 ≥ `min_count` 的标签做 LLM 聚类，占 65% 的单例长尾根本不进聚类池；同义词合并只能吃"同一个概念被写成多种形态"这一块，而长尾的主体是"每篇新闻各自造一个词"，彼此确实不同义——tidy 合并没有对象。

所以 P0-1 的定位修正为：**tidy 负责同义词收敛 + 层级建议，不负责缩表**。把 37.5k 压到千级只有一条路，就是 P1 的闭集主题 + 候选池（新词先入 `tag_candidates` 观察，不直接进 `tags`），从源头上不再产生新的单例。这一条要写进 P1 的验收，而不是继续在 P0 里加压。

### 2027-01

| # | 任务 | 产出 | 工时 |
|---|---|---|---|
| P1-1 | v37 迁移：`status` / `namespace` / `tag_candidates` / `tag_stats` | 结构就位 | 1 天 |
| P1-2 | 实体层：Aho-Corasick 词典匹配，接入 `process_article` | 30.8% 的打标零 LLM 成本 | 2 天 |
| P1-3 | 主题闭集：初始 300–800 个主题（Domain → Topic 两层），人工定稿 | `tags` 里 topic 有层级、有 domain | 2 天（主要是内容工作） |
| P1-4 | prompt 改造：闭集分类 + `@new:` 候选池 + 准入规则 | 新词不再直接入表 | 2 天 |
| P1-5 | 治理 job：晋升/退役/tidy 定时化 | 无人值守 | 1.5 天 |
| P1-6 | 质量评估集：抽 200 篇人工标注，离线算 P/R/F1，进 CI | 每次改 prompt 都有回归数据 | 1.5 天 |
| P1-7 | 发布 v0.2.0 | — | — |

P1 是真正的机制改造，**必须先在本地用线上数据副本验证**（快照已经在云主机 `/home/user/papr-data/papr.db`），验证通过再上线。

---

## 7. 验收标准

上线前必须全绿，否则不发：

1. `GET /api/tags`（hot 200）p95 ≤ 100ms，payload ≤ 100KB —— 用线上库副本压测
2. `GET /api/tags?scope=all&limit=50` 翻页正常，深翻页（offset=3000）仍 ≤ 200ms
3. `article_tags` 与 `tag_stats` 一致性：随机抽 1,000 个标签，`total` 完全相等；`mark_all_read` 前后 unread 差值正确
4. 打标单次 prompt token ≤ 1,000（P99），超限计数为 0
5. 200 篇人工标注集：主题分类 micro-F1 ≥ 0.80；实体召回 ≥ 0.90
6. 连续 48 小时跑真实抓取：新标签日增 ≤ 30，其中直接 active 的 = 0
7. 合并/退役后，`/api/articles?tag=` 的过滤结果与合并前等价（抽 100 个被合并标签验证）
8. 线上回滚演练：单条命令退回 v0.1.28 二进制 + 库不迁移（v37 全部是加列/加表，向后兼容）

---

## 8. 风险

| 风险 | 影响 | 应对 |
|---|---|---|
| 合并误伤（把两个不同主题合了） | 用户按标签筛文章会丢结果 | `tag tidy` 产出计划文件，人工过一遍再 `--apply`；`merge_tags_keep_alias` 会把旧名钉成别名，筛旧名仍能命中 |
| `tag_stats` 与真实值漂移 | 计数不准 | 每日兜底全量刷新；提供一个后台"重算统计"按钮 |
| 闭集词表覆盖不足，模型硬塞 | 分类质量下降 | 保留 `@new:` 出口 + 每篇允许 1 个；评估集里专门监控"无合适主题"的比例 |
| 实体词典过大导致误匹配（`us`/`ai` 这种短词） | 每篇文章挂一堆无关实体 | 词典只收长度 ≥3 的非歧义词，短词走白名单；匹配要求词边界 |
| P0 合并期间线上写压力 | 影响响应 | 合并走 `apply_plan` 分批事务，每批 ≤200，批间 sleep；在低峰期跑 |

---

#### 计划文件的人工复核结果：LLM 聚类本身也不可靠

把 tidy 产出的 23 组逐条过了一遍，能直接用的只有 8 组（单复数/大小写/中英对照：`bond/bonds`、`bank/banks`、`flood/floods`、`poll/polling`、`ECB/european-central-bank`、`尼泊尔/Nepal`、`luxury/luxury goods`、`US Navy/navy`）。剩下 15 组是错合，而且错得不轻：

| 组 | 内容 | 问题 |
|---|---|---|
| Democrats / 共和党 | 民主党和共和党 | 语义相反 |
| latam / 墨西哥 | 拉美 vs 一个国家 | 上下位混淆 |
| supreme / court + supreme + law | 三个不同概念并成一个 | 过度合并 |
| interest / monetary | 利息 vs 货币 | 不同概念 |
| data breach / privacy | 事件 vs 概念 | 不同概念 |
| Treasury yields / 美国国债 | 收益率 vs 债券 | 不同概念 |
| 选举 / 政治 + 选举 | 政治把选举吞掉 | 上下位混淆 |
| 安全 / 安全 + public safety | 跨语言、跨层级 | 过度合并 |
| 货币政策 / 货币政策 + 利率 | 政策 vs 价格 | 不同概念 |
| 贸易 / 贸易 + 贸易战 | 贸易战被吞 | 丢失冲突性 |

结论：**23 组合并里只有 8 组可用，且都是零判断成本的形态归一**——这恰恰是 `deterministic_groups`（surface_key 折叠）能零成本做掉的部分，说明 LLM 聚类在这批数据上没有带来增量。P0-1 的 `--apply` 因此**没有在线上执行**：改动 16 个标签、收益可以忽略，风险却不为零。

真正的结论落在这里：**打标环节的"自由生成 + 事后聚类"这条路整体不成立**，不是聚类质量调参能救的。P1 的闭集主题 + 候选池要一次性做掉，别指望 tidy 兜底。

#### 实施记录（2026-12-07，v0.1.29 已上线）

| 项 | 结果 |
|---|---|
| 分支 | `feat/tag-scale-p0` → fast-forward 合入 `main`，tag `v0.1.29` |
| v37 迁移 | 线上库首次启动 `Database migrated to version 37`，含回填共约 2.5s；`tag_stats` 37,553 行、`tag_unread` 150,212 行 |
| `/api/tags?kind=ai&scope=hot&limit=200` | **29ms / 24.2KB**（改造前 0.85s / 4.2MB） |
| `/api/tags`（默认） | 8ms / 24.2KB |
| `/api/tags?scope=all&limit=200&offset=200` | 55ms / 22.5KB |
| `/api/tags?q=ai` | 23ms，命中 1,534 个 |
| 计数一致性 | 线上 top-3000 标签逐个对账，drift = 0 |
| 进程健康 | 重启后 4s 内 200，RSS 84MB，FD 23 |
| 部署前备份 | `/product/backup/papr-pre-v0.1.29.db.zst`（567MB，`sqlite3 .backup` 后 zstd） |

回滚路径：`bin.old`/`dist.old` 保留在 `/product/papr/`，回退即换目录 + 重启；v37 只加表，旧二进制能照常读。

---

## 8.1 P1 实施记录（2026-12-07，本地分支 `feat/tag-closed-vocab`，未上线）

### 做了什么

P0 解决了"读不动"，P1 解决"越写越乱"：不再让模型自由造词，改成闭集词表 + 候选检索 + 提案池。

| 组件 | 文件 | 要点 |
|---|---|---|
| v38 迁移 | `crates/papr-core/src/db.rs` | `tags.status`(active/trial/retired)、`tags.namespace`(closed/entity/free)、`tag_candidates` 提案池、`tag_gov_log` 审计表 |
| 闭集词表 | `data/topic-set.json` | 14 domain / 411 topic / 927 个 surface（含中英别名），单测保证任意两个 topic 不抢同一个拼写 |
| 词表投影 | `src/topic_set.rs` | `sync_closed_set` 启动时把词表 upsert 进 `tags`（幂等，第二次 0.6s），词表里删掉的 topic 置 retired |
| 候选检索 | `src/topic_set.rs::candidates_for` | 词法打分（多词 surface 允许成分词非相邻出现）→ 按 domain 聚分补齐到 90 个 |
| 实体词典 | `data/entities.txt` + `src/entity_dict.rs` | Aho-Corasick，含形容词别名（Russian→Russia）；每条最多 5 个实体，与 topic 共享 AI 标签预算 |
| 闭集写路径 | `src/auto_tag.rs` | `ai_tag_mode=closed` 时走候选内选 2–5 个 + `?token` 提议落提案池；超预算按 4/5 递减候选数 |
| 治理 | `src/tag_gov.rs` | 提案满 3 次晋升（trial）、60 天无新提议淘汰、30 天空 free 标签退休；server 每日跑一次 |
| 评测 | `src/tag_eval.rs` + `data/gold-sample.jsonl` | 50 条人工标注；CI 断言 item_hit ≥0.95、recall@90 ≥0.70、实体 P≥0.90 / R≥0.85 |

CLI：`papr tag sync | candidates | promote | reject | govern | eval`，`--corpus N` 直接采样线上库看词表命中情况。

### 与方案原稿的三处偏离（以及理由）

1. **闭集主题不存 `interest`**。原稿写"411 个主题作为 interest 标签"，实现改成 `kind='ai' + tag_type='topic' + namespace='closed'`。`interest` 是管理员手选的 shelf（有 `definition` 规则、走确定性挂载），混进来会污染那套语义。
2. **不把全量词表塞进 prompt**。411 个 topic 约 1.4k tokens，超了 1200 的预算，也违背 TELEClass 的结论。改成词法候选检索，每次给 90 个（≈300 tokens），模型只能从候选里选，选不出回 `@none`。
3. **词法检索补了 domain 补齐层**。纯词法在真实标题上召回不够：*"Fed holds rates steady"* 命中 `federal-reserve`，但 `interest-rates` 里既没有 "interest" 也没有 "rates"。所以先按 topic 打分、再按 domain 聚合打分、然后按 domain 顺序补齐同域兄弟——分类本质是先选领域再选主题。

### 实测（VM 上 2.7G 线上库副本，123,241 篇文章 / 37,542 个标签）

| 项 | 结果 |
|---|---|
| v36→v38 迁移 + 首次 sync | 4.0s（含词表投影 411 topic + 786 条别名） |
| 二次 sync（幂等） | 0.6s，created 0 / aliasesAdded 0 |
| 词表与存量标签的重合 | 391 个 topic 在库里已有同名 free 标签，直接转 closed，文章关联不断；新建 20 个 |
| 采样 3000 篇的覆盖率 | 87.9% 至少命中 1 个 topic，均值 2.59 个，均值 0.99 个实体；盲区 12.1% |
| 治理 dry-run（真实库） | 0.39s，无误报 |
| 治理 apply（注入夹具：5 次提议 / 70 天静默 / 40 天空标签） | 晋升 1、淘汰 1、退休 1，`tag_gov_log` 三条记录齐全 |
| 离线评测（50 条 gold） | item_hit 0.960、recall@90 0.768、实体 P 0.922 / R 0.959 / F1 0.940 |

两处踩到的坑，都已经落到代码注释里：

- sync 的第一版把 14 个 `interest` shelf 当成"词表里没有的 closed 标签"给 retired 了（v38 回填时 interest 的 namespace 也是 `closed`）。退休条件收紧为 `kind='ai'`。
- 同一版每次启动都把 status 重置成 `active`，"退休"等于没退。改成只在首次纳管时重置（`CASE WHEN namespace='closed' THEN status ELSE 'active' END`）。

### 没做 / 待拍板

- **`ai_tag_mode` 默认仍是 `free`**，闭集路径没有线上量。要切换得先定：存量 37.1k free 标签是保留标 `namespace='free'`（继续可见、不再新增），还是批量退休。建议先保留，观察两周再收。
- **真实 LLM 的闭集效果已补测**（见 8.2）：本地副本库 20 条端到端跑通，修掉 4 处问题后 avg 3.95 标签/篇。线上仍无闭集流量。
- **12.1% 的盲区**主要是文化/评论/地方新闻（书评、人物讣告、城市小事），词表本来就不该覆盖；语料里 8% 是日文，目前别名只收中英，日文一律进盲区。要不要补日文别名，看日文源的去留。
- 前端零改动：`status` / `namespace` / 提案池在设置页和侧栏都还没有露出，属于 P2 的 UI 收尾。

## 8.2 本地端到端实测（2026-12-07，Mac，副本库）

拿本机 `papr.1db.db` 的一份副本（v29 → v38 迁移，13,949 篇 / 27,735 标签）跑真实 LLM。模型走本机已有的 key（`DeepSeek-V4-Flash`，非 DeepSeek 官方域名），20 条国内外样本逐条调 `POST /api/articles/{id}/auto-tag`。

第一轮就撞出三个真问题，全在词表/实体字典，不在逻辑：

| 现象 | 原因 | 修法 |
|---|---|---|
| Chobani 酸奶的稿子被打上 `Greece` | 实体别名里人写了 `Greek`，`Greek yogurt` 命中 | 删掉形容词别名，只留 `Greece\|希腊` |
| 电动车稿只有 `China / batteries / energy transition`，没有电动车 | 词表根本没这个词 | 新增 `electric-vehicles`（Energy，中英别名 7 条） |
| 日文《日本半導体産業》拿不到 `semiconductors` | 别名收中英，日文全落盲区 | 给 9 个高频 topic 补日文别名（半導体/選挙/株価/金利/関税/地震/台風/決算 等） |

第四处不是词表问题：模型网关（非官方域名）拒绝 `thinking` 字段，直接 400。原来按 `provider == DeepSeek` 发，现在改成按 **endpoint** 判断（只对 `api.deepseek.com` 发），语义更对，也能直接用第三方兼容网关测。

还有一处结构问题：实体原来排在主题**之后**吃剩余预算，`ai_max=5` 时一篇被填满 5 个 topic 的稿子一个实体都拿不到（20 条里只有 9 个实体）。改成实体先落（字典匹配、零成本、高精度），主题再占剩下的槽位，实体数涨到 16，且不再挤掉真正的主语：

```
21530 日本半導体  → Japan, TSMC, Taiwan, semiconductors, technology
20840 SK 海力士  → Samsung, Singapore, South Korea, semiconductors, technology
```

第二轮 20 条结果（`ai_tag_mode=closed`）：

| 指标 | free（原） | closed（修完） |
|---|---|---|
| 成功率 | — | 20/20 |
| 单条耗时 | — | 0.68–1.7s，长尾 10–17s |
| 平均标签/篇 | 4.26 | 3.95（含实体） |
| 实体/篇 | — | 0.80 |
| 词表外标签 | — | 1（见下） |
| 跨篇复用 | 低 | 高（China / elections / semiconductors / Turkey 反复出现） |

`@none` 路径确认正常（`The Path to Development in a Post-Aid World` 只拿到 `politics` 一类泛标签，没有硬凑）。提议池收到 1 条 `european-far-right`——正是日文那篇极右稿，说明 `?token` 通路是活的。

- 遗留：模型返回的名字如果撞上一条**存量 free 标签**（如 `Japan`），会被当作合法复用挂上去，namespace 仍是 free。改成实体优先后基本被实体匹配抢在前面，但理论上还留着。

---

## 9. 参考

- AgenticTagger：开放式生成导致 high cardinality，改为"先建低基数层级词表，再在词表内分配" —— https://www.alphaxiv.org/abs/2602.05945
- TELEClass：LLM 无法理解过大的标签空间，需要先做候选类筛选 —— https://arxiv.org/html/2403.00165
- 自动打标工程实践：企业场景 100–2,000 个标签起步、维护定义与同义词、层级约束、按标签校准阈值 —— https://asoasis.tech/articles/2026-06-22-0838-ai-auto-tagging-classification-api/
- GA-Tag：LLM 生成后必须做标签聚合（聚类 + 代表词），否则不同数据几乎不共享标签 —— https://github.com/user-attachments/files/17083290/GA-Tags-.Data.Enrichment.with.an.Automatic.Tagging.System.Utilizing.Large.Language.Models.pdf
- cat-stack `collapse_themes`：Jaro-Winkler 去重 → 嵌入预合并 → 分批 LLM 合并 → 全局再合并，可作为 `papr tag tidy` 升级的算法参考 —— https://pypi.org/project/cat-stack/2.5.1/

---

## 附：这次没做但值得记一笔的

- 8 月那 993M tokens 的账没有复盘记录。建议在 `ai_usage` 加一条日预算告警（已有 `ai_tag_daily_budget` 设置但没有默认值，也没告警）。
- `tag_suppressions` 至今 0 条：用户移除 AI 标签的记录通道建好了，但前端很可能没有引导。如果这个闭环没人用，试用期机制的可信度就要靠治理 job 兜。
- `tag_type` 36,973 个 NULL：v32 的层级和 v35 的 domain 都已经在 schema 里，缺的是**谁来填**。P1-3 的闭集定稿正好顺手把 topic 的 domain 定下来，一次填完。
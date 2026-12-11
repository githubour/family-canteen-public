# mealtime-server（Rust 版后端，首个垂直切片）

family-canteen（今日菜单）Express 后端的 Rust 实现。覆盖点菜页启动、订单与库存写入、设置、家庭菜单、
营养报告、汇总概览与 SSE；同一份 SQLite、同一份 `web/dist`、同一份 `uploads`，接口逐字段对齐 Node 版。

规划与验收口径见 `_归档/2026-12-09-rust-refactor-roadmap`（B1 线）。

## 本次切片范围

| 已实现 | 说明 |
|---|---|
| `GET /api/health` | `time`/`node`/`build` 是各自实现的构建指纹，其余字段同形 |
| `GET /api/members` | `dislikes` 反序列化、排序 `sort_order, id` |
| `GET /api/settings` | 8 个 `SETTING_KEYS` + 缺行兜底（与 `routes/settings.ts` 的 KEY_FALLBACK 同值） |
| `GET /api/dishes` | 含配料、每人份营养（BOM×克数/100 后按位取整）、季节/歇菜过滤、`category`/`q`(含别名联想)/`tag`/`spicy`/`maxMinutes`/`includeInactive`、`tags`/`total`/`inactive_total`/`search_terms`/`substitute_groups` |
| `GET /api/fridge-stock` | 联表取食材名与分类，按 `created_at DESC, ingredient_id DESC` |
| `GET /api/nutrition?date=` | 每日营养报告：BOM 快照→人均摄入→膳食指南对照 + 建议文案（逐字对齐） |
| `GET /api/analytics/overview?range=` | 区间流水、菜品排行、分类分布、成员画像、做菜统计、每日趋势 |
| `GET /api/purchase?mealType=day\|breakfast\|lunch\|dinner&date=` | 采购清单读：按餐聚合（现配方优先、无配料回退 BOM 快照）→ 勾选/改量/备注/隐藏 → 必买/可选/常备分栏 + 成本估算；day 口径三餐折叠（交叉语义） |
| `GET /api/purchase/text?...` | 上面清单 + 可粘贴的纯文本（分组/勾选符号/可选加购/常备调料） |
| `PATCH /api/purchase/state` | 勾选/改量/备注（patch 语义：未传不改、null 恢复、改量 0<x≤100000）；day 口径按各餐原始量占比分摊、最后一餐吃舍入误差 |
| `POST /api/purchase/hidden` | 「这一餐不要」/恢复；day 口径三餐扇出 |
| `POST /api/purchase/batch-check` | 一键全勾/全不勾：INSERT..SELECT 批量落库（保留改量/备注/隐藏）+ 手动条目同改 |
| `POST /api/purchase/reset` | 清空该口径的 state 与手动条目（day = 三餐全清） |
| `POST /api/purchase/custom` / `custom/state` / `custom/remove` | 手动条目增/勾/删；day 口径按名称定位、三餐扇出/折叠 |
| `GET /api/purchase/range?from=&to=` | 跨日清单：区间内每个 (日期,餐次) 按单餐口径聚合后按食材折叠，勾选取交集、隐藏取交集、改量按各来源占比分摊；每项带 `usage_dates` 来源明细，最多 31 天 |
| `PATCH /api/purchase/range/state` | 勾选/改量/备注按来源扇出写回各日期餐次的 `purchase_state`（改量分摊同 day 口径） |
| `POST /api/purchase/range/hidden` | 区间内所有来源统一隐藏 / 恢复 |
| `GET /api/events` | SSE：`: connected` + `event: ping`，每 25s `: ping` 心跳，头与 Node 一致 |
| `/uploads/*` | 一年 immutable 强缓存 + `nosniff`，拒 `..` 穿越 |
| 静态站 / SPA 回退 | `/assets/*` 一年 immutable、`sw.js`/`registerSW.js` no-cache、其余 1h、未命中回 `index.html` |
| `/api/*` 兜底 | 404 `{"error":{"code":"NOT_FOUND","message":"接口不存在"}}` |

### 写路径（B1.3 第一批）

| 已实现 | 说明 |
|---|---|
| `POST /api/orders` | 幂等 `clientToken`、日期/截单校验（`CUTOFF_PASSED` 带 details）、菜品存在与下架校验、同菜合并（份数上限 20）、下单快照（菜名/emoji/分类/辣度/tags/每人份 kcal/BOM）、`orders`+`order_items` 同事务 |
| `GET /api/orders` / `GET /api/orders/recent` | 过滤与排序同 Node（含 `meal_type` 的 CASE 排序、`LIMIT` 只接受有限正整数） |
| `PATCH /api/orders/:id/status` | 状态机（`pending⇄cooking→done` 等）、做菜记录 `cook_logs` 的增/改/删、取消时清 `purchase_state` |
| `POST /api/orders/:id/defer` | 只有待接单可顺延；目标日期校验；清源餐次 `purchase_state` |
| `DELETE /api/orders/:id` | 删单 + 清空餐次采购状态（同事务） |
| `POST/DELETE /api/fridge-stock`、`/batch` | 登记/撤掉/清空/批量（先删后插、存在性校验、返回最新列表） |
| `PATCH /api/settings` | cutoff/away/headcount/notify 全量校验后一次事务落库；改 away 规则前先固化历史考勤 |
| `PUT /api/household-menus/:date/:meal` | 按餐次整份替换（member_id=NULL）、`CUTOFF_PASSED`/`HOUSEHOLD_MENU_LOCKED`/`HOUSEHOLD_MENU_CHANGED`/`HOUSEHOLD_SLOT_TAKEN` |
| `POST /api/household-menus/notify-summary` | 未来餐次摘要推送（无订单号，一次性去重键），返回 `{ok:true}` |

### 收尾批次（孤立食材 / 食材复核 / 通知 / 菜品写 / 启动前置）

| 已实现 | 说明 |
|---|---|
| `GET /api/purchase/orphans` | 未被任何菜谱引用的食材（含常备调料），按 `category, name` 排序 |
| `POST /api/purchase/ingredients` | 手工建食材（名称 ≤20、分类 ≤10、`nutrition_source='manual'`） |
| `DELETE /api/purchase/ingredients/:id` | 只允许删孤立食材（引用检查 `INGREDIENT_IN_USE`），连带清 `purchase_state`；删过库存则广播 `fridge:updated` |
| `GET /api/settings/ingredients` | 食材库全量（价格/营养/来源复核用） |
| `PATCH /api/settings/ingredients/:id` | 改 `is_pantry` / `price_per_100g`（null 或空串清空）/ `nutrition_source`（只认 ai/manual） |
| `GET /api/settings/notify-outbox?limit=` | 最近推送记录，`limit` 归一 1~100（非法/非整数回落 20） |
| 通知落库与推送 | 订单创建/顺延、家庭菜单、摘要触发 `notify_outbox`：pending → sent/failed；`dedupe_key = 订单号:事件`，`PUSH_GATEWAY_URL` 可配，失败不影响主流程 |
| `POST /api/dishes` | 建菜：全量校验（名称/分类/辣度/难度/分钟/份数/emoji/简介/tags/steps/餐别）、`newIngredients` 连营养 upsert、BOM 按名关联、同事务、`DISH_EXISTS` 409 |
| `PATCH /api/dishes/:id` | 只改显式传的键（名称查重、seasonMonths/hideUntil/active 等），空 patch 400 |
| `DELETE /api/dishes/:id` | 物理删除（历史订单走快照不受影响），返回 `name`/`removed_feedback`/`kept_orders`，顺手清实拍图 |
| `PUT /api/dishes/:id/ingredients` | 整表替换配料（先解析全部食材名再先删后插，同一事务） |
| `PATCH /api/dishes/:id/ingredients/:ingredientId` | 必有 / 可选标记 |
| `POST/DELETE /api/dishes/:id/photo` | data URL 校验（jpeg/png/webp + 文件头 + 3MB）、落盘 `<db>/uploads/dishes/dish-<id>-<ms>.<ext>`、清旧图、`image_url` 回退 |
| `GET /api/dishes/random` / `/recommend` | 随机/推荐（分层洗牌、按人数配菜结构）；结果本身随机，只保证结构/口径一致 |
| 启动前置检查 | 迁移/种子跑完后核 `schema_version >= 28` 且 `members` 非空 |

### B1.4 收尾（AI / 语音 / 建议反馈 / 部署生命周期）

| 已实现 | 说明 |
|---|---|
| `GET /api/ai/status` | 只报 `enabled` / `model`（不外泄 key） |
| `POST /api/ai/route` / `dish-match` / `draft` / `fridge-draft` / `ingredient-draft` / `dish-revision-draft` | 与 `lib/llm.ts` 同口径的 chat/completions 客户端（JSON Output、两次重试、503 `AI_UNAVAILABLE`）、六套系统提示词（由 `prompts.ts` 生成到 `ai_prompts.rs`）、宽容 readers、20 次/分钟/来源限流（与语音共用桶） |
| `POST /api/voice/transcribe` | multipart 解析（不引入 multipart 依赖）、8MB 上限、容器格式推断、`VOICEGW_TOKEN`/`VOICEGW_URL` 转发、上游状态码翻译成中文文案（401/413/415/429/504/502） |
| `GET/POST/DELETE /api/dish-requests` | 新菜建议收集、重名/已存在拦截、清空 |
| `GET /api/dish-feedback`、`/remove`、`GET/POST/DELETE /api/dish-feedback/:dishId` | 反馈聚合、单菜列表、提交、批量删除、单条删除，含成员引用快照与 SSE 广播 |
| **迁移** | Rust 自己顺序应用 26 条 DDL（`bootstrap/migrations.json`，由 `migrations.ts` 生成、不含私有数据），`schema_version` 记账；`--init-db <path>` 可独立建库 |
| **种子** | `build.rs` 在构建时从私有 TS 种子文件导出到 `OUT_DIR/seed.json`（不入库、不进公开仓）；`seed_if_empty()` 落 settings/members/ingredients/dishes/dish_ingredients，实测与 Node 种子逐行一致（2/8/136/102/659 行） |
| **自动备份** | 启动后按 `BACKUP_STARTUP_DELAY_MS` 做 `VACUUM INTO` 一致性快照 + uploads 镜像，6h 一轮，`BACKUP_KEEP_DAYS` 轮转，`BACKUP_ENABLED=false` 可关 |

| 未实现（更后） | |
|---|---|
| 认证/反代 | `TRUST_PROXY` 与按 IP 限流（当前用单桶，内网单客户端等价） |

## 部署前必看：Rust 已接管迁移/种子/备份

启动顺序：`PRAGMA` → `run_migrations()` → `seed_if_empty()` → `ensure_schema()` 复核 → 后台备份任务。
不再需要先跑 Node 版；`--init-db <path>` 可从空文件直接建出与 Node 一致 schema 与种子的库。
（历史：2026-12-05 的 migration 28 会重建 `orders` 表，未迁移的库落后一整版。）

## 与 Node 版的已知差异（不算回归）

- **搜索的 OR 优先级怪癖与 Node 同源保留**：Node 把联想展开后的多组 `(…) OR (…)` 直接拼进
  `conditions`，与 `active = 1` 用 `AND` 连接时不加整体括号，实际语义是
  `(active AND 词1) OR 词2 OR 词3`。Rust 版照抄这条 SQL 组装方式以保持结果一致；
  要修需两边同时改，单独改一边会造成结果分叉。
- 缺失文件的 404 响应体不同：`/uploads/*` 与静态资源，Node 回 Express 的 HTML 404，Rust 回纯文本 `Not Found`（状态码、缓存头一致）。
- `index.html` 明确带 `Cache-Control: no-cache`（Node 的 `sendFile` 不设缓存头但带 ETag）。
- 静态资源不带 ETag / Last-Modified（Node 的 `express.static` 会带）；缓存策略按路径写死，语义等价。
- `/api/health` 的 `node` 字段报 `rust <版本>`；`build` 由本 crate 的 `build.rs` 生成。
- **已接 SSE 广播**（order:created/updated/deleted、purchase:updated、fridge:updated、settings:updated），
  客户端计数与 Node 同口径。
- **手机推送已接**（`847efe6` 起）：订单创建 / 顺延、家庭菜单、家庭菜单摘要走 `notify::trigger` → push-gateway（`PUSH_GATEWAY_URL`），同 Node 的 `notifyService.ts` 口径；同步落 `notify_outbox(pending)`、后台 HTTP 完成后回填 sent/failed。开启条件 `settings.notify.enabled=true`。验证：`python3 server/rust/tests/tails_parity.py`。
- 数字序列化：整数值的 REAL 列（如配料 `amount`）JS 输出 `100`，serde 输出 `100.0`；
  JSON 语义相同，前端按数字消费。

## 工具链与构建

复用工作区根 `.toolchain`（rust 1.100.1 + zig + cargo-zigbuild，与 llmgw/rust / push-gateway 同一份）。

```bash
cd server/rust
. ./env.sh
cargo build --release          # 本机跑
./build.sh                     # 交叉编译到 x86_64-unknown-linux-gnu.2.17，产物落 dist/
```

## 运行

```bash
# 与 Node 版并行跑时用独立 DB 副本（Node 打开会跑迁移、写 WAL，不能共用同一个文件）
DB_PATH=/path/to/copy/mealtime.db WEB_DIST=$PWD/web/dist PORT=8788 \
  ./target/release/mealtime-server

# 环境变量：DB_PATH / WEB_DIST / PORT / MEALTIME_ROOT
# DB_PATH 的父目录下的 uploads/ 就是 /uploads 的根（与 Node 的 uploadsDir() 同规则）
```

## 生产部署（2026-12-05 起默认走 Rust）

`npm run deploy:nas` 已切到 Rust 二进制：本机 `npm run build:deploy`（前端 + seed.cjs）
+ `./build.sh`（cargo-zigbuild 交叉编译到 x86_64-unknown-linux-gnu.2.17）→
`deploy/Dockerfile` 只复制二进制与 web/dist，容器内不装 Rust 工具链（基座仍用 node:24-slim，
NAS 已缓存，`--seed` 的 seed.cjs 仍可执行）。版本号由 `build.rs` 编进二进制，
`/api/health` 的 `build.commit` 与 `dist/mealtime-server.commit` 一致，部署脚本据此核对。

- 数据库、迁移、种子、备份全由 Rust 启动时接管，不再需要先跑 Node 版（见「部署前必看」）。
- 线上推送走宿主 push-gateway（`PUSH_GATEWAY_URL=http://host.docker.internal:8655/notify`，compose 已配）。
- 回滚：`mealtime:previous` 仍是发布前自动留的上一版镜像。

## 差异测试

```bash
# 两个进程各指一份隔离副本 + 同一份 web/dist
DB_PATH=/tmp/a/mealtime.db PORT=18795 WEB_DIST=$PWD/web/dist npm run start -w server &
DB_PATH=/tmp/b/mealtime.db PORT=18796 WEB_DIST=$PWD/web/dist ./server/rust/target/release/mealtime-server &

UPLOADS_PROBE=/uploads/dishes/xxx.jpg WEB_DIST=web/dist python3 server/rust/tests/parity.py
```

覆盖：members / settings / dishes（默认、分类、`q` 含别名联想、`includeInactive`、`maxMinutes`、
`tag`、`spicy`）/ fridge-stock / `/api/*` 404 / `/order` 与 `/` HTML 字节 / `/assets/*` 的缓存头与字节 /
`/uploads/*` 的字节与缓存头。白名单只有 health 的 `time`/`node`/`build`。

2026-12-05 实测：**17 项全 PASS**（dishes 默认列表 166,736 字节逐值一致）。

写路径另有一份 `tests/write_parity.py`：同一串 24 个写请求（建单/幂等重放/各类 4xx/状态机/顺延/删单/
库存增删清空批量）逐条比对状态码与响应体，再比对 `orders`/`order_items`/`cook_logs`/`fridge_stock`/
`purchase_state`/`settings` 六张表；`created_at`/`updated_at` 归一化。

```bash
python3 server/rust/tests/write_parity.py --db-node /tmp/a/mealtime.db --db-rust /tmp/b/mealtime.db
```

2026-12-05 实测：**41 步 + 7 张表全 PASS**（含设置 PATCH 与家庭菜单整份替换；
`meal_attendance` 固化后 314 行逐条一致）。

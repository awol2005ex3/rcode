# rcode 上下文压缩优化方案（借鉴 billion-context / acp-kernel）

> ## 落地状态（2026-12-18）
>
> 代码已按本文实现并通过全部单元测试（`cargo test` 115 项通过）。默认模式仍是
> `mask_summary`，`tiered` 需在设置页或 `config` 表里切换。
>
> | 部分 | 位置 | 状态 |
> |---|---|---|
> | 分层引擎（判定、视图渲染、ref、分段摘要、T2/T3、兜底） | `src/agent/compaction.rs` | ✅ |
> | L0 到达即卸载 + `context_retrieve` 工具 | `src/agent/unload.rs` | ✅ |
> | nudge 增长节拍 + 折叠边界选择 | `src/agent/nudge.rs` | ✅ |
> | 表：`message_blob` / `compaction_block` / `compaction_ref` | `src/storage/store.rs` | ✅ |
> | 配置、`ConfigPatch`/`SettingsPatch` 校验 | `protocol.rs`、`server/api.rs` | ✅ |
> | 设置页压缩模式与参数、上下文面板「分层折叠」卡片 | `web/` | ✅ |
> | 连续摘要失败后跳过模型调用（只跑本地层） | `session.rs` / `compaction.rs` | ✅ |
>
> 与本文原设计的差异：持久化的 transcript 始终是**原始 transcript**（卸载指针 +
> 掩码），折叠块是它之上的视图；`mNNNNN` 引用 = 原始下标 + 1，因此折叠不会改号。
> 这比“把摘要写回 transcript”更简单，也让 `context_retrieve` 与 ref 回溯天然成立。
>
> 尚未验证：`tiered` 模式没有在真实模型会话里跑过端到端，节省比例与缓存命中率
> 没有实测数据；界面改动只做了语法检查，没有在浏览器里点过。


> 目标：在**不破坏现有四层兜底**的前提下，把 rcode 的「整段摘要 + 硬截断」升级为
> 「工具输出到达即卸载 → 分段折叠 → 分级蒸馏 → 可检索 ref → 前沿触发」。
> 参考实现：`D:\workspace_node\billion-context\kernel`（acp-kernel，TypeScript，纯函数内核）。
> 本文中所有 rcode 行号均对应当前工作区 HEAD（`87c2d0a`）。

---

## 1. rcode 现状

### 1.1 代码位置

| 位置 | 职责 |
|---|---|
| `src/agent/session.rs:419-470` | `do_run` 每轮开始前调用 `maybe_compact(cfg, false)` |
| `src/agent/session.rs:700-760` | `finish_reason=length` 后调用 `maybe_compact(cfg, true)` 再续一轮 |
| `src/agent/session.rs:1075-1233` | `maybe_compact`：判定阈值 → 分层压缩 → 写回 `messages` |
| `src/agent/session.rs:1985-2008` | `select_keep_from`：从尾部累积到 `retain_tokens`，避开 ToolResult 边界 |
| `src/agent/session.rs:2025-2096` | `summarize_region`：一次辅助模型调用，单次 ≤4096 输出 tokens，180s 超时 |
| `src/agent/session.rs:1916-1949` | `COMPACTION_INSTRUCTION`：单张结构化摘要模板 |
| `src/agent/session.rs:2184-2207` | `mask_observations`：>1500 字符的块截成 400/200 头尾预览 |
| `src/agent/session.rs:2282-2313` | `hard_truncate`：保留首条用户消息 + 最近 6 条 |
| `src/agent/session.rs:2316-2386` | `build_handoff_content`：交接文档写入 `handoff` 表 |
| `src/storage/store.rs:2359-2368` | `handoff` 表（`workspace.sqlite`） |
| `src/storage/protocol.rs:130-135, 274-275` | 压缩配置：`compaction_enabled` / `threshold_ratio=0.8` / `retain_ratio=0.16` |
| `src/context_stats/context_stats.rs:470-555` | 上下文面板：按同一阈值估算压力、展示压缩次数 |

### 1.2 当前流程

```
每轮开始
  └─ 估算 tokens（UTF-8 bytes / 3）
      └─ ≤ 80% 窗口？ → 不压缩
      └─ > 80%：
           触发
           A. mask_observations   —— 本地掩码（全部历史中 >1500 字的块）
           0. summarize_region    —— 一次模型调用，把 [0..keep_from) 全部折成一张摘要
              条件：候选 ≤ 原 transcript 的 85%（MIN_SUMMARY_GAIN=0.15）
           C. hard_truncate       —— 摘要没跑/不划算时：锚点 + 6 条尾部
           E. handoff             —— 仍 ≥ 原大小或 > 80% 窗口：整段换成交接记录
```

### 1.3 识别出的问题

| # | 问题 | 依据 |
|---|---|---|
| P1 | **触发太晚、太粗**：只有 80% 一个闸门，平时不压缩，一到阈值就是「大手术」。 | `session.rs:1095` |
| P2 | **按比例压缩而非按需压缩**：模型对「该丢什么」没有发言权，摘要引擎必须猜。 | `COMPACTION_INSTRUCTION` 无区间概念 |
| P3 | **摘要不可回溯**：被折叠的工具输出永久丢失（除 handoff 外无原文），模型只能重跑工具。 | `summarize_region` 只产出文本 |
| P4 | **一次折完整段**：折叠区间动辄数十万 tokens，摘要模型自身可能超窗或超时；单次 4096 输出 tokens 装不下长区间。 | `session.rs:2061` |
| P5 | **摘要不可再压缩**：多轮摘要只会「把旧摘要当普通消息再塞进下一次摘要」，没有分级。 | `summarize_region` 直接拼 region |
| P6 | **大工具输出到最后一刻才处理**：`read_file` 读 2 万行、`grep` 上千行命中，一直占着窗口直到 80%。 | `MASK_TEXT_THRESHOLD_CHARS` 只在压缩时生效 |
| P7 | **前缀缓存不稳**：掩码 + 摘要 + 截断每次都会改写 transcript 中段，后续每轮请求的缓存前缀全部失效。 | `save_messages` 覆盖写回 |
| P8 | **摘要质量规则薄**：单模板、英文、无「用户引用须带出处」「开放目标必须转存」等约束，易出现幻觉指令。 | `COMPACTION_INSTRUCTION` |

---

## 2. billion-context 的可借鉴点

| 机制 | billion-context 做法 | 关键源码 |
|---|---|---|
| **消息 ref** | 每条消息铸造永不复用的 `mNNNNN`；正文带 `<acp>` 头，摘要引用 ref 即可回溯原文。 | `kernel/src/refs.ts`、`render-refs.ts` |
| **CCR 到达即卸载** | 工具结果 ≥4000 tokens 时，**到达时一次性**存原文（内存 store + 超阈值落文件），可见处只留「类型 + 大小 + 命令/头部预览 + ref」占位符；模型用 `acp_retrieve(ref)` 取回，原文作为**工具结果**返回（最低信任层）。「到达即替换、之后不再变」→ 前缀缓存稳定。 | `kernel/src/ccr.ts`、`content-store.ts` |
| **absorb 强制蒸馏** | 大工具结果后追加强制提示：下一步必须 `absorb({ref, summary})`，原对随后隐藏，模型摘要成为唯一记录。 | `kernel/src/absorb.ts` |
| **按需压缩（模型驱动）** | 压缩不是宿主替模型做决定，而是**提示模型自己调用 `compress`**，模型只折「已消费、可重建、本步不再用」的区间，并自己写摘要。 | `kernel/src/nudge-text.ts`、`compress-tools.ts` |
| **分级折叠 T1→T2→T3** | T1：原始对话 → 摘要块；T2：多个旧 T1 块 → 蒸馏（决策 + 结论 + 经验）；T3：T2 块 → 事实索引（≤8 词/条）。块有 `young/old` 代际，`promotionThreshold` 次存活后升级。 | `kernel/src/compression-rules.ts`、`compress.ts:317-321` |
| **nudge 节拍** | 默认：用量 ≥45% 且**自上次 nudge 增长 ≥ 50K tokens** 时注入一次压缩提示；还有首见即满、重复中断后补账等旁路。**不随窗口缩放**。 | `kernel/src/compress.ts:2381-2517`、`config.ts:9-29` |
| **treadmill 防护** | 若上一次 nudge 实际只回收了极小比例（<STALL_HARVEST_RATIO），标记 T1 通道失效，高压时优先选 T2/T3。 | `compress.ts:2429-2441` |
| **首条用户消息钉住** | 重建视图时首条用户消息无条件保留（部分 provider 要求对话以 user 开头），边界解析兼容。 | `kernel/src/prune.ts`、`DESIGN.md §8.1` |
| **提示词分层** | 承重规则（4 条压缩规则）与展示文本分开，承重规则改动需风险确认。 | `kernel/src/prompts.ts`、`DESIGN-prompts.md` |
| **摘要写作规则** | 逐字保留 `path:line`、签名、错误原文、关键数值、决策理由；**用户引用必须带 ref**，否则改写；写入状态标为历史（"TASK AS OF THIS BLOCK"）；**开放目标（Open objectives）逐条转存**；大段丢弃物写「内容描述」而非路径。 | `compression-rules.ts:44-116` |

不照搬的部分：billion-context 是代理层 / 插件，靠 MITM 或宿主 hook 接管请求；rcode 是自有 agent 循环（`rpi-agent`），可以直接在 `ToolRuntime`、`AgentBuilder` 和持久化层落地，**不需要模型侧工具调用协议解析的兼容包袱**。

---

## 3. 目标设计：五层流水线

```
                           ┌──────────── 每轮 ────────────┐
 工具结果到达 ──► L0 卸载 ──► L1 掩码 ──► L2 提示折叠 ──► L3 压缩 ──► L4 蒸馏 ──► L5 兜底
   (ToolRuntime)   CCR      idempotent    模型调 compact    本地/模型    块代际     截断/交接
   ≥ 阈值 → 存原文    旧输出预览    按需折区间          摘要块        T2/T3    现状 C/E
```

### L0 工具输出卸载（CCR 式，替换「事后掩码」的主路径）

- **时机**：`ToolRuntime` 执行完工具、结果进入 transcript **之前**，若估算 tokens ≥ `unload_threshold`（默认 4000）。
- **动作**：
  1. 原文写入 `message_blob` 表（`workspace.sqlite`），得到 `blob_id`；≥64K tokens 的写入工作区 `blobs/` 文件，记录路径。
  2. transcript 中只保留：
     ```
     [unloaded <tool_name> · ~12.4K tok · ref m00187]
     kind: shell output
     cmd: cargo test -p rcode
     head: running 42 tests ... (96 chars)
     ```
  3. 同一 `tool_call_id` 只替换一次，之后**永不改写**（重放/回填原样也不变）→ 前缀稳定。
- **回溯**：给 agent 注册内置工具 `context_retrieve(ref, page?)`：
  - < `inline_tokens`（默认 4000）：原文直接作为工具结果返回；
  - 否则返回「文件路径 + 行范围」，模型用现有 `read_file` 分页读取（**不把大块重新灌回窗口**）。
- **与现有掩码的关系**：L1 `mask_observations` 退化为「只处理阈值以下的累积增长」和「关闭 L0 时的旧行为」，阈值以下不会再二次改写。

### L1 掩码（保留，降级为兜底）

现有 `mask_observations` 保留不动；区别是 L0 开启时，>4000 tokens 的输出已在到达时卸载，掩码只需处理「多个中等输出累计」的情况。

### L2 提示折叠（模型驱动，billion-context 的 nudge）

- **触发（默认值，全部可配）**：

  | 条件 | 默认 |
  |---|---|
  | 用量比例下限 `min_usage_pct` | 0.45 |
  | 自上次提示以来的增长 `growth_tokens` | max(20K, min(0.05 × 窗口, 50K)) |
  | 待折叠质量 `pending_tokens` | ≥ 5K（`min_compress_range`） |
  | 处于 `max_usage_pct`（0.75）以上的高压带 | 忽略增长节拍，按最大 pending 直接提示 |

- **旁路**（billion-context #194 / #5415 的教训）：
  - **首见即满**：会话恢复 / 历史导入时已有大量待折叠内容，首次不等待增长节拍，直接提示；
  - **中断补账**：用户连续打断（≥2 次）导致节拍被清零时，把被跳过的增长补进余额；
  - **未响应的提示不重复**：模型忽略一次后，不反复刷同一条提示，直到有新增长。
- **提示内容（结构化）**：告诉模型当前可折叠的区间、每个区间的 ref / tokens / 工具摘要，并要求它调用：
  ```
  compact_apply({ start_ref, end_ref, summary, topic? })
  ```
  - 强制条件：**保留最近 3 条消息 + 最近 5K tokens 逐字**（`preserveRecentMessages/Tokens`）；
  - 不在本轮工具调用中的区间不提示；`compact_apply` 未受保护的区间由内核校验。
- **实现位置**：`rpi-agent` 需要新增一个「轮内消息注入点」（注入一条合成 user/system 提示）。若 `rpi-agent` 暂不支持，退化为「轮开始前由 session 拼在首条用户消息前」（见 §6 风险 R1）。

### L3 压缩：分段摘要 + 分级

| 层级 | 输入 | 规则来源 | 输出目标 |
|---|---|---|---|
| T1 | 原始对话区间 | `HOW_TO_COMPRESS`（rcode 中文版，见 §4） | 摘要块（默认 ≤ 2000 tokens，硬上限 20K） |
| T2 | ≥2 个 T1 块 | `TIER2_DISTILL`：决策 + 理由、结果、教训、约束、开放目标 | 每个源块 50–150 tokens |
| T3 | ≥2 个 T2 块 | `TIER3_CONDENSE`：只留事实，每块 30–60 tokens | 查找索引，不是知识库 |

- **T1 摘要仍用一次模型调用**（`summarize_region`），但：
  - 折叠区间由模型指定（L2）或由内核按「最旧的可折区间 ≤ 64K tokens」切段，**单次不超窗**；
  - 输出上限从 4096 提升到 `min(0.08 × 窗口, 8192)`，避免长区间被截断成半截摘要；
  - 沿用现有 `MIN_SUMMARY_GAIN=0.15` 判定「不划算就本地兜底」。
- **块模型**（存 `compaction_blocks` 表）：

  ```
  block_id  TEXT PK        -- b0, b1, ...
  tier      INTEGER        -- 1/2/3
  summary   TEXT           -- 模型写的摘要（T1 原文；T2/T3 为蒸馏文本）
  covers    TEXT           -- 覆盖的 ref 范围 ["m00042","m00057"] 或源块 ["b3","b5"]
  tokens_before / after    -- 收益统计
  generation TEXT          -- young / old
  survived  INTEGER        -- 被引用存活次数，≥ promotionThreshold 升 old
  active    INTEGER
  created_at INTEGER
  ```

### L4 蒸馏与代际

- T1 块存活 `promotion_threshold`（默认 5）轮后升为 old；
- 当 old T1 块 ≥ `min_old_gen_blocks`（默认 2）→ T2 蒸馏；old T2 ≥ 2 → T3；
- **不做按年龄 GC**（billion-context 明确移除了按龄停用，会丢信息），只做合并。

### L5 兜底（保留现状）

`hard_truncate`、`handoff` 原样保留，作为 L2/L3 全部失败或模型连续失败时的最后防线；`MAX_CONSECUTIVE_COMPACTION_FAILURES=2` 的降级逻辑继续生效。

### 首条用户消息钉住

渲染视图时首条用户消息**无条件逐字保留**（与 billion-context §8.1 一致），用于满足 provider 的「对话以 user 开头」要求，并作为原始任务锚点——这与现有 `hard_truncate` 的锚点策略合并。

### treadmill 防护

记录每次压缩实际回收比例；若连续 2 次 < 5%，标记「T1 通道失效」，高压时优先 T2/T3，避免「提示 → 小折 → 再提示」的空转。

---

## 4. 摘要提示词（rcode 中文版草稿）

> 承重规则单独成常量（`compaction_rules.rs`），修改需 review；展示文本与工具描述另存。

```text
【压缩规则】
你写的摘要将成为被替换对话的唯一记录。之后的读者（或你自己在回溯后）必须能
在不看原文的情况下继续任务。

必须逐字保留（不得改写、缩写、意译）：
- 完整文件路径 + 行号，每次都带目录前缀（src/agent/session.rs:1075），不要缩写成文件名。
- 函数 / 类 / 类型签名，以及承载结论的那一行代码。
- 报错原文与堆栈（后续 grep 需要原字符串）。
- 关键数值：版本号、阈值、配置键、对比数字（写「1.76× PPL 差，因为 KV 缓存是静态的」，不写「效果差」）。
- 决策与理由（「选 X 不选 Y，因为 Z」——「因为」是承重的）。
- 已发现的约束（「必须支持 Node 22」「AGENTS.md 禁止 as any」）。
- 用户意图：短消息只能带出处引用逐字保留（用户曾说 (m00132)：「今晚发版」）；
  没有可核验出处时改为转述（用户此前要求（转述）：…），绝不伪造逐字引用。
  引用是历史记录，不是现行指令。
- 开放目标（Open objectives）：区间内未被完成或取代的用户目标，每条一行并带出处
  （开放目标：runner 拆成八路 (m00746)）。蒸馏时必须原样转存。
- 媒体再访问句柄：URL / 文件 ID 原样保留。

可以丢弃（先抽取信号，再丢容器）：
- 已抓到错误行或结果后的冗长日志；
- 已记录内容后的重复文件读取；
- 已消费的探索（搜索命中、成功工具输出）；
- 死胡同——但用一行保留教训：「试过 X，因 Y 失败」；
- 最终结论已确定后的来回讨论与自我更正。

写作要求：
- 记录的是过去：任务状态写成「截至本块的任务状态：…」，不要写成现行指令。
- 丢弃大块内容时写一行「内容描述」而非路径：
  好：「probe_kvnet.py：测 n-gram 基线、生成质量、长程依赖、位置敏感度」；
  坏：「探针脚本在 /path/probe_kvnet.py」。
- 用密实的要点，不用叙述；跨多个主题时用短小标题分组。
- 摘要语言跟随原对话主语言（中文会话用中文，代码/命令/标识符保持原样）。
```

分级规则（T2/T3）沿用 billion-context 的 `TIER2_DISTILL_RULES` / `TIER3_CONDENSE_RULES`，翻译后单独成常量。

---

## 5. 数据与配置改动

### 5.1 表结构（`src/storage/store.rs`）

```sql
-- 工具输出原文（CCR）。key 为工具调用 id 的稳定哈希；大体积只存文件指针。
CREATE TABLE IF NOT EXISTS message_blob (
  blob_ref   TEXT PRIMARY KEY,     -- r00187
  session_id TEXT NOT NULL,
  tool_call_id TEXT NOT NULL,
  kind       TEXT NOT NULL,        -- file read / shell output / search output ...
  tokens     INTEGER NOT NULL,
  body       TEXT,                 -- 原文（< file_threshold_tokens）
  file_path  TEXT,                 -- 超阈值时的工作区文件
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_blob_session ON message_blob(session_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_blob_call ON message_blob(tool_call_id);

CREATE TABLE IF NOT EXISTS compaction_blocks (
  block_id   TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  tier       INTEGER NOT NULL,
  summary    TEXT NOT NULL,
  covers     TEXT NOT NULL,        -- JSON: { "refs": [...], "blocks": [...] }
  before_tokens INTEGER NOT NULL,
  after_tokens  INTEGER NOT NULL,
  generation TEXT NOT NULL DEFAULT 'young',
  survived   INTEGER NOT NULL DEFAULT 0,
  active     INTEGER NOT NULL DEFAULT 1,
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_blocks_session ON compaction_blocks(session_id, active);
```

### 5.2 配置（`AppConfig` + `ConfigPatch`）

| 键 | 默认 | 说明 |
|---|---|---|
| `compaction_mode` | `off` / `mask_summary`（现状）/ `tiered`（新） | 分阶段灰度开关 |
| `ccr_enabled` | `true`（仅 `tiered` 模式） | L0 开关 |
| `ccr_min_tool_tokens` | `4000` | 卸载阈值 |
| `ccr_inline_tokens` | `4000` | `context_retrieve` 直接内联上限 |
| `compact_nudge_min_usage` | `0.45` | L2 用量下限 |
| `compact_nudge_growth_tokens` | `50000` | L2 增长节拍 |
| `compact_emergency_usage` | `0.75` | 高压带 |
| `compact_preserve_recent_messages` | `3` | 逐字保留条数 |
| `compact_preserve_recent_tokens` | `5000` | 逐字保留 tokens |
| `compact_tier1_max_tokens` | `2000` | T1 摘要目标长度 |
| `compact_promotion_threshold` | `5` | young → old |
| `compact_min_old_gen_blocks` | `2` | 触发 T2/T3 的源块数 |

`context_stats.rs:470-555` 的压力估算与面板需要同步：新增「已卸载 tokens / 摘要块占用 / 上次提示是否被响应」三项，压缩次数按 `tier` 分组展示。

---

## 6. 分阶段实施计划

| 阶段 | 内容 | 影响面 | 验收 |
|---|---|---|---|
| **P0 提示词与分段**（低风险，先做） | ① `COMPACTION_INSTRUCTION` 换成 §4 中文承重规则；② 折叠区间按 ≤64K tokens 切段、逐段摘要再合并；③ 输出上限按窗口缩放 | 只改 `session.rs` 常量与 `summarize_region` | 现有 `compaction_fallback_tests` 全过；新增单测：长区间切段后每段 ≤64K、合并后带 `Open objectives` |
| **P1 CCR 卸载** | `message_blob` 表 + `ToolRuntime` 到达时卸载 + `context_retrieve` 工具 | `tools.rs`、`store.rs`、`protocol.rs` | 单测：同一 `tool_call_id` 二次替换结果字节一致；>64K 落文件、检索返回指针 |
| **P2 分级折叠** | `compaction_blocks` 表；`maybe_compact` 改为「读块状态 → 决定 T1/T2/T3 → 渲染视图」；首条用户消息钉住 | `session.rs`、`store.rs` | 单测：渲染视图首条用户消息保留、块覆盖区间不重叠、T2 不丢开放目标 |
| **P3 nudge** | L2 提示注入 + 旁路 + treadmill 防护 | 依赖 `rpi-agent` 的轮内注入能力 | 集成测试：45%/增长 50K 触发；未响应不重发；连续小回收后升级到 T2 |
| **P4 面板与观测** | `context_stats` 展示卸载 / 块 / 提示响应情况 | `context_stats.rs`、前端 | 面板数值与 `handoff` / `blocks` 表一致 |

建议 P0、P1 先落，P2/P3 视 `rpi-agent` 改动成本决定是否先只做「宿主侧提示」（轮开始前拼一条 user 提示），避免改 `rpi-agent`。

---

## 7. 风险与取舍

| 风险 | 说明 | 缓解 |
|---|---|---|
| R1 `rpi-agent` 无轮内注入 | L2「模型自己折」需要轮内提示；当前 `AgentBuilder` 只在构建时给 system prompt | 先做宿主侧：`do_run` 检测到提示条件时，在用户消息前拼一条 `[context-nudge]`；后续再接入 `rpi-agent` hook |
| R2 前缀缓存收益低于预期 | L0「到达即替换」是缓存友好的；L2/L3 仍会改写中段 | 只在高压带或增长节拍触发；记录 cache read 命中率前后对比 |
| R3 卸载后模型重跑工具 | 卸载占位符信息不足，模型判断「需要原文」 | 占位符带 kind / cmd / head；`context_retrieve` 小结果直接内联；大结果返回文件指针让 `read_file` 分页 |
| R4 分级蒸馏质量漂移 | 蒸馏会丢细节 | T2/T3 只处理「已存活 5 轮」的块；`Open objectives` 强制转存；蒸馏结果可 `decompress` 回 T1 |
| R5 数据库体积 | 卸载原文 + 块表增长 | 卸载原文按会话 LRU（保留最近 N 个会话），块表随会话删除级联；`file_threshold` 以上只存文件 |
| R6 中文摘要 token 估算偏乐观 | 现有 `bytes / 3` 对中文约 1.5 字/token，偏准；对 ASCII 偏保守 | 保持 `bytes / 3`，后续可接真实 usage 校准（面板已有真实 usage） |

---

## 8. 与现有逻辑的兼容

- `compaction_enabled=false` 与 `provider=faux` 的行为完全不变。
- `compaction_mode=mask_summary` 时，`maybe_compact` 走现有四层，不做任何改动。
- `handoff` 表、`handoff_hint`、`finish_reason=length` 续轮逻辑保持原样；L5 兜底时优先产出 handoff（现逻辑已如此）。
- `context_stats.rs` 的 `threshold_tokens` / `retain_tokens` 计算仅在 `mask_summary` 模式使用；`tiered` 模式改报「用量 + 增长 + 待折叠」。

---

## 附：参考索引

- `kernel/src/ccr.ts` — CCR 设计说明（replace-once-at-arrival、file export）
- `kernel/src/absorb.ts` — 强制蒸馏提示
- `kernel/src/compression-rules.ts` — T1/T2/T3 承重规则原文
- `kernel/src/compress.ts:2360-2620` — nudge 判定（增长 / 旁路 / 分级仲裁 / treadmill）
- `kernel/src/config.ts` — 默认参数
- `kernel/src/prune.ts` — 重建视图与首条用户消息钉住
- `kernel/DESIGN.md` §8 — prune 语义与线上不变量
- `docs/architecture/kernel.zh-CN.md` — 模块边界

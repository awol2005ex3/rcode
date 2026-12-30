# AGENTS.md — rcode 开发规范

本文件是**给后续 AI Agent / 开发者的工作约定**，优先级高于一般直觉和通用最佳实践。改动代码前先读 `README.md` 了解产品形态，再读本文件确认不变量；两者与代码冲突时，**以代码为准，并顺手修正文档**。

## 1. 协作约定（用户明确要求，必须遵守）

1. **用户自己测试**。助手不编写/运行端到端脚本、不做回归验证、不反复刷接口。交付前只需要保证 `cargo build` 通过（改了 `web/` 下任一 JS 可对全部 JS 跑一次 `node --check web/core/core.js` 等），然后重启服务交给用户。用户反馈现象后按现象定位，不要先跑一遍复现。
2. **改 `web/` 必须重新编译 + 重启**。`api.rs` 用 `include_str!` 把全部 Web 静态文件（`index.html`、`web/core/{core,login,voice,app}.js` + `style.css`、`web/render/{markdown,transcript}.js`、`web/feature/{panels,sessions,search,settings,layout,plugins}.js` + `web/feature/panels/*.js`、`web/tinyasr/worker.js`、`vendor/mermaid.min.js`）编译进二进制，热更新不生效，直接改磁盘上的文件也不会被服务读到。**对外 URL 是扁平的**（`/core.js`、`/panels.js`…），目录只是源码组织。`router` 上的 `no_store` 中间件给所有响应（含 `/api/*` 和 SSE）加 `Cache-Control: no-store`，`index()` 再把 `asset_version()`（**全部 26 个** Web 文件内容的 FNV hash）注入 `__ASSET_V__` 占位符，让各 JS/CSS 的 `?v=...` 随内容变化。**不要删掉这两层，新增 JS 文件必须同步加进 `asset_version()` 的数组与路由**，否则新文件的更新永远无法失效缓存。URL 恒定 + 无缓存头会让浏览器长期复用上一版的 JS/JSON，症状是设置页字段显示旧值或把记录 id 显示成路径。用户从更早的版本升级时仍需 `Ctrl+F5` 一次以换掉已缓存的旧 `index.html`。例外：`/tinyasr/*` 的 WASM 与中文模型不编进二进制，运行时依次从 `RCODE_TINYASR_DIR`、`<rcode>/web/tinyasr`、`<rcode>/../tinyasr` 读取 tinyasr 仓库的 `web/` 与 `models/`，`no_store` 跳过该前缀以便浏览器缓存大模型。
3. **前端保持零构建的多文件拆分**：`web/` 下按职责拆为 `core/core.js`（全局状态 S、$/$$、api、esc、EVENT_KINDS、格式化工具、setState、轨迹 trace 助手 `tracePush`/`traceEnd`/`traceClose`）、`core/login.js`（登录遮罩、CAS/LDAP/OAuth2/admin 分流、`loadAuth`/`authGate`/`applyAuthUI`、`handleUnauthorized` 401 钩子）、`core/voice.js`（端侧 tinyasr 语音输入：AudioWorklet 采集 + Worker 识别 + 写入输入框）、`render/markdown.js`（Markdown 渲染 + mermaid + 表格导出 Excel）、`render/transcript.js`（消息流 DOM、SSE connect、applyEvent、工具卡片、审批、diff 摘要）、`feature/panels.js`（检查器外壳：标签可见性、`switchTab`、任务清单与变更记录两个面板）+ `feature/panels/`（`timeline.js` 时间线、`files.js` 文件树/预览/下载删除新建/分片上传、`capabilities.js` 能力、`context.js` 统计、`git.js` Git 状态与操作、`git-dialogs.js` Git 弹窗、`bench.js` 评测）、`feature/sessions.js`（顶栏模型/角色下拉、ACP profile 下拉、会话列表 CRUD、选择、发送/中断/ACP 接管/导出/分支）、`feature/search.js`（侧栏会话全文搜索：输入防抖、本会话与其他会话两组命中、片段高亮、点击跳到 `data-seq` 节点）+ `feature/settings.js`（设置面板外壳：标签切换、字段构造器、通用/杂项表单 `openSettings`/`saveSettings`、embedding 配置）+ `feature/settings/`（`list.js` 模型/工作区/角色表格与弹窗编辑器、`auth.js` 登录页 CAS/LDAP/OAuth2 与站点图标、`capabilities.js` MCP/技能/授权、`versions.js` 版本历史与对比）、`feature/layout.js`（三栏分隔条拖拽/折叠）、`feature/plugins.js`（前端插件注册 `RcodePlugins.register`）与入口 `core/app.js`（bindUI + init + 文件拖拽引用）。index.html 按依赖顺序 `<script>` 依次加载（core → login → markdown → transcript → panels → panels/* → sessions → settings → settings/* → layout → plugins → app），共享全局作用域（每文件头 `'use strict'`）；跨文件调用都发生在运行期回调里，新增文件时保证 core 最先、app.js 最后即可。不要引入打包器、ES modules 或 npm 依赖。
4. **本机产物路径**：全局 `~/.cargo/config.toml` 设了 `target-dir = "D:/cargo-target"`，可执行文件是 `D:/cargo-target/debug/rcode.exe`，**不在**项目 `target/`。别再去项目目录找 exe。
5. 服务默认 `0.0.0.0:7878`（可用 `--host`/`--port` 或 `RCODE_HOST`/`RCODE_PORT`/`RCODE_ADDR` 覆盖）；全局配置在 `~/.rcode/config.sqlite`，工作区数据在 `<workspace>/.rcode/workspace.sqlite`。重启会丢失内存中的待审批状态（历史审批卡片回放时会标记为失效），这是预期行为，不要为此设计内存恢复机制。
6. 后台任务里的长驻服务可能被宿主在轮次结束时回收，报 `exit 1` 且 stderr 为空时先查端口和进程再判断，不要当成崩溃去改代码。长时间测试建议用户自己在终端启动。

## 2. 产品边界

- 目标：用 rpi 库替代 dsh 的插件内核，做 Web 形态编码 Agent。支持**前端插件**（数据驱动的 JS/CSS 包，重新渲染 tool call 输出，见 `src/server/plugins.rs` / `web/feature/plugins.js`），但**没有原生插件体系**：不引入插件注册扩展点、动态加载库、在服务端执行插件代码。
- 已交付的四大能力（会话回放、工具时间线、文件树与 diff、审批与取消）是验收基线，改动不得让其中任何一个失效。
- Agent 内核只用 `rpi-ai` / `rpi-agent` / `rpi-tools` 三个核心 crate（当前 1.5.0）：
  - 不要引入 `rpi-harness`（会话树/JSONL 面向 CLI，Web 场景过重）；
  - 不要依赖 `rpi-runtime::builtin_catalog()`（`pub(crate)`，外部不可用）；
  - rpi-tools 1.5.0 **不再导出独立的 `grep` / `find` / `ls` 工具**，别再从它 import；用 `agent/lookup_tools.rs` 里自带的那份。`edit` 也已换成自写的 `agent/edit_tool.rs`。
- 存储固定为 SQLite（`rusqlite` bundled + `dirs`），**不要再引入 JSON 配置文件**：全局 `models` / `workspaces` / `roles` / `config` / `session_owner` / `memory` / 托管能力表 + 每工作区 `session` / `events` / `messages` / `memory` / `handoff` / `message_blob` / `compaction_block` / `compaction_ref` / 工作区能力表 / 评测四表（`bench_dataset` / `bench_case` / `bench_run` / `bench_result`）。状态外置（压缩交接记录、卸载原文、折叠块）优先走表，不落散文件；唯一例外是 `tiered` 模式 ≥64K tokens 的工具原文按设计导出到 `<工作区>/.rcode/blobs/<会话>/`，`message_blob.file_path` 只存路径——不要再扩大散文件的使用范围。
- 前端保持零构建：原生 JS + CSS，不引入框架、打包器、CDN、npm 依赖。
- `.agents/skills` 与 `.agents/mcp.json` 是**数据驱动的能力**（提示词片段 + 工具），不是代码插件：不允许注册扩展点、动态加载库或执行技能文件里的代码。`.agents/subagents/*.md` 同理，是子 agent 的**定义**（角色提示词 + 可选模型 / 工具白名单），仍然只是数据，不是插件。`mcp.json` 是外部 MCP 工具配置，rcode 自身配置仍只在 SQLite，不得把两者混成一套存储。
- **ACP 接管是「外部进程 + 标准协议」的外部工具，不是插件**：`agent/acp.rs` 以 client 身份启动外部 ACP agent 的 stdio 子进程（JSON-RPC 2.0），把过程翻成 `acp_*` 事件、把结论并入 `messages`。外部 agent 反弹的授权/文件请求必须走 rcode 自己的审批门与 `safe_join`（见不变量 52），不能给它一条绕过审批或越出工作区的通路。
- **会话全文搜索（`storage/search.rs`）是 `events` 的派生索引**：可整体重建、不参与回放/上下文恢复，不要把它当第二数据源（见不变量 51）。**语音输入是端侧能力**（浏览器里的 tinyasr WASM），服务端只按白名单回传静态资源，不做服务端语音识别，也不把音频上传。

## 3. 分层与模块职责

```
浏览器 (web/core|render|feature)  --SSE/REST-->  server/api.rs
                                      |
             +------------------------+---------------------------+
             |                        |                           |
       agent/session.rs        workspace/{workspace,git}.rs   storage/store.rs
       (Agent 生命周期)         (文件树/diff/上传/下载/git)   GlobalDb ~/.rcode/config.sqlite
             |                                    WorkspaceDb <ws>/.rcode/workspace.sqlite
     agent/capabilities.rs (装配)     storage/events.rs (EventBus / ApprovalBroker / QuestionBroker / ToolTimings)
     agent/interaction.rs (内置交互工具: todo_write / ask_user_question)
     agent/subagent.rs (子 agent 委派: subagent 工具)
     agent/compaction.rs (上下文压缩: mask_summary 四层 / tiered T1·T2·T3)
     agent/unload.rs (L0 卸载 + context_retrieve) / agent/nudge.rs (增长节拍 + 保留尾部 + mNNNNN refs)
     agent/ratelimit.rs (按模型频率闸门) / agent/search_tools.rs (免密钥 web_search · web_fetch)
     agent/memory.rs (记忆三工具) ── memory_embedding.rs (语义向量)
     agent/session_search.rs (session_search 工具：会话全文检索给模型)
     agent/acp.rs (ACP v1 client：外部 agent 接管、session/update 转事件、授权/文件反弹)
     storage/search.rs (会话全文搜索：events 的派生 FTS5 索引)
     bench/ (评测: dataset·runner·judge·snapshot·export，见第 3 节表)
        |          |                      ^
  skills.rs     mcp.rs                   |
 (.agents/skills)(.agents/mcp.json)      |
        |          |                      |
        +----> agent/tools.rs (GuardedTool + 平台命令工具 + 能力工具封装)
                   |            └─ lookup_tools.rs / edit_tool.rs（自带的 grep·find·ls / edit）
        sandbox/sandbox.rs (Linux Landlock，shell 子进程隔离)
                   |
        rpi-agent / rpi-ai / rpi-tools
```

`AppState` 持有：`global: Arc<GlobalDb>`、`workspaces: RwLock<HashMap<workspace_id, Arc<WorkspaceDb>>>`、
`config: SharedConfig`（由 DB 解析出的**内存投影**）、`sessions`（所有工作区的会话，扁平 map）、
`uploads: Mutex<HashMap<upload_id, UploadSession>>`（分片上传进行中会话，临时文件在 `<工作区>/.rcode/uploads/`，重启即丢，每次 init 清扫 24h 前残留）、`plugins: Arc<plugins::Discovered>`（启动时的前端插件快照，只读）。

| 文件 | 唯一职责 | 不要往里塞 |
| --- | --- | --- |
| `main.rs` | 读环境变量 / `--host` `--port`、装配 `AppState`、恢复历史会话、绑定端口 | 业务逻辑、路由 |
| `desktop.rs` | Tauri 桌面入口（`--features desktop`），内嵌同一个 axum 服务 | 业务逻辑 |
| `server/api.rs` | HTTP 路由、参数校验、`ApiError`、SSE 流编排、静态资源与 `asset_version()` | Agent 事件映射 |
| `server/auth.rs` | 票据 / 密码 / CAS、LDAP、OAuth2 客户端 | 路由注册 |
| `server/plugins.rs` | 前端插件发现：`plugin.yaml` 解析（name/type/tools/src）、路径校验、manifest 视图、资源读取 | 会话状态、原生代码加载 |
| `storage/protocol.rs` | WireEvent、Model/Workspace/Settings 结构、默认提示词、默认值与 clamp、脱敏 | IO |
| `storage/store.rs` | 两个 SQLite 库的表结构与全部 CRUD（含 memory / handoff / message_blob / compaction_block / compaction_ref / 能力版本）、effective config 解析 | 事件编号、广播 |
| `storage/events.rs` | 事件编号与广播、审批 broker、提问 broker、工具计时 | 业务语义 |
| `storage/search.rs` | 会话全文搜索：从 append-only `events` **增量派生**的 FTS5 索引（`search_doc` / `search_fts` trigram / `search_cjk` bigram / `search_progress` 水位 / `search_state` 版本）、折叠比对与相关性打分、摘录分段、跨会话与会话内两种查询 | 会话状态、HTTP、鉴权（过滤条件由 `api.rs` 传入） |
| `agent/session_search.rs` | 面向模型的 `session_search` 工具：`workspace`（默认，本工作区其它会话）/ `session`（调用会话内部）两种 scope，只持有本会话的 `Arc<WorkspaceDb>`，跨工作区/跨用户泄漏在构造上就不可能 | 鉴权（API 层负责）、写库 |
| `agent/acp.rs` | ACP v1 客户端：外部 agent stdio 子进程与 JSON-RPC、`session/update` → `acp_*` 事件、`session/request_permission` / `fs/read_text_file` / `fs/write_text_file` 反弹到原会话审批门与工作区路径校验、交接说明生成 | 会话状态机（在 `session.rs::acp_takeover`）、数据库表结构 |
| `agent/session.rs` | Agent 构建与缓存、`AgentEvent` → `WireEvent`、取消、上下文恢复、压缩入口（`maybe_compact` 转发到 `compaction.rs`；tiered 模式在构建 Agent 前 `prepare_tiered` / `sync_tiered` 重建视图）、记忆自动召回与总结、连接超时 watchdog 与可配重试 | 文件 IO 细节、压缩算法本身 |
| `agent/compaction.rs` | 两种压缩模式的判定与执行：mask_summary 四层（掩码 / 分段摘要 / 硬截断 / handoff）与 tiered（视图渲染与 ref、T1 分段折叠、T2/T3 蒸馏、块代际、L5 兜底）、提示词常量与 token 估算 | 数据库表结构、UI |
| `agent/unload.rs` | L0 到达即卸载：`message_blob` 落库 / ≥64K 导出文件、`[unloaded …]` 指针文案、`context_retrieve` 工具、`prune_blobs` | 压缩判定、会话状态 |
| `agent/nudge.rs` | tiered 的增长节拍判定（用量地板 / 增长地板 / 高压带 / 首见即满 / 未响应不重发）、可折区间与保留尾部选择、`mNNNNN` ref 映射 | 模型调用、持久化 |
| `agent/ratelimit.rs` | 按模型调用频率的节流闸门（最小间隔 + 每分钟令牌桶，可取消排队），进程内唯一实例，按 Base URL + 模型 ID + Key 指纹分桶 | 会话状态、重试策略（在 `session.rs`） |
| `agent/tools.rs` | 工具组装、审批门、快照 diff、平台命令工具（含 Windows 输出解码）与 `shell` 别名（`ShellAliasTool`） | HTTP |
| `agent/search_tools.rs` | 免密钥 `web_search` / `web_fetch`：Bing / DDG / SearXNG 兜底链、正文提取 + `htmd` 转 Markdown、SSRF 防护、沿用 `proxy_url` / `https_proxy` | 会话状态、写库 |
| `agent/lookup_tools.rs` | 自带的 `grep` / `find` / `ls`（rpi-tools 1.5.0 已移除这些导出） | 业务语义 |
| `agent/edit_tool.rs` / `edit_diff_util.rs` | 自写 `edit` 工具（行区间、`expectedOccurrences`、失败诊断）与 diff 辅助 | 审批、HTTP |
| `agent/interaction.rs` | 内置 `todo_write` / `ask_user_question`：事件广播 + 提问等待（经 QuestionBroker） | 会话状态、UI |
| `agent/subagent.rs` | 子 agent 委派：`.agents/subagents/*.md` 定义发现、`subagent` 工具（同步等子 agent 跑完）、子会话建立与审批转发 | 事件映射（复用 `session.rs` 的 `map_agent_event`）、会话 CRUD |
| `agent/memory.rs` / `memory_embedding.rs` | 记忆三工具与两个作用域；语义向量检索（失败退化为关键词） | 会话状态、UI |
| `agent/skills.rs` | `.agents/skills` 发现、frontmatter 解析、`load_skill` 工具 | MCP、网络 |
| `agent/mcp.rs` | `.agents/mcp.json` 解析、stdio/HTTP JSON-RPC 客户端、MCP 工具适配 | 会话状态、UI |
| `agent/capabilities.rs` | 装配提示词片段 + 额外工具、静态发现报告、事件 payload | IO 细节 |
| `agent/faux.rs` | 离线演示脚本 | 真实 provider 逻辑 |
| `bench/mod.rs` + `dataset.rs` / `runner.rs` / `judge.rs` / `snapshot.rs` / `export.rs` | 基准评测：xlsx 数据集导入、按用例建会话执行与判分、能力版本快照与 pin（恢复点按内容指纹定位）、xlsx 报告导出。运行串行执行、单例 15 分钟超时、工具自动批准；每条运行快照模型/角色/能力版本入 `bench_run` | 往事件流里发自定义事件、并行跑多个运行（版本 pin 是工作区级状态） |
| `context_stats/context_stats.rs` | 上下文统计：从 `messages` 汇总 provider 上报的 `Usage` + 无 usage 消息估算（UTF-8 字节/3，与压缩触发同一启发式），从 `events` 读 `compaction` / `tool_end` 事件（压缩历史、耗时、工具成功失败与失败原因 Top 5）→ 统计面板 payload；只读，不缓存。`tool_end` 按工具拆分 ok / failed / success_pct，失败原因按文案归类（审批未通过、路径越界、权限沙箱、超时、非零退出、文件不存在、参数/文本匹配、已取消、其他），不新增表 | 写库、UI |
| `workspace/workspace.rs` | 路径安全、树、预览、diff 计算、下载/新建/删除、分片上传（临时文件 + 原子改名） | 会话状态 |
| `workspace/git.rs` | Git 面板后端（固定参数数组调 `git`，不走 shell） | 会话状态 |
| `export/export.rs` | 会话导出：`AgentMessage` 流 → Markdown 转录、文件名与 Content-Disposition | 事件流、HTTP |
| `sandbox/sandbox.rs` | Linux Landlock shell 沙箱（自重启 helper、`RCODE_SANDBOX` 模式、状态行） | 业务语义 |

## 4. 不可破坏的不变量

1. **事件流 append-only**：`events` 表只 INSERT，不 UPDATE / 不逐行 DELETE（删会话时整会话事务删除除外）。`EventBus::emit` 必须**先写库成功再广播**，否则 SSE 重连会丢事件。主键 `(session_id, seq)`；seq 由 `EventBus` 的 `AtomicU64` 分配、启动时用 `WorkspaceDb::last_seq(id)` 初始化、会话内单调递增；前端靠 `seq > lastSeq` 去重。
2. **先订阅，再回放 / 再 prompt**：SSE 里 `bus.tx.subscribe()` 在遍历 `history_since` 之前；`session.rs` 里 `agent.subscribe()` 在 `prompt()` 之前。调换顺序会产生事件空洞。
3. **广播滞后要补齐**：`RecvError::Lagged` 时用 `history_since(last)` 重放，不能只丢一句日志。
4. **`AgentEvent` 不实现 `Serialize`**，一律经 `map_agent_event` 转成 `WireEvent`；不要把 rpi 内部类型直接塞进 payload 期望前端能解析。
5. **工具只能在 `AgentBuilder` 构建时注入**。改配置后通过 `Session::invalidate()` 丢弃缓存 Agent，下次 prompt 重建；不要试图给运行中的 Agent 换工具集。
6. **审批是异步竞态**：`approval_resolved` 事件可能**早于** `POST /approve` 的 HTTP 响应到达。前端禁止用 `card.innerHTML = ...` 全量替换审批卡片（会删掉 `.approval-actions`，按钮回调再写就抛 `Cannot set properties of null`）；只更新 head 文案、保留容器、用 `dataset.resolved` 做幂等。所有 `querySelector` 结果必须判空后用。
7. **回放期间的审批卡片是只读的**：`S.replaying = true` 直到收到 `replay_end`；`replay_end` 时把仍挂着的审批标为「审批已失效，请重新发起任务」，不要让用户点一个服务端早已不存在的 `request_id`。
8. **取消要干净**：`cancel()` = `agent.abort()` + 保存消息 + `cancel_requested = true` + `approvals.reject_all()` + `cancelled` 事件。`do_run` 在 `cancel_requested` 为真时停止转发尾部事件，避免中断后继续刷空转轮次；下一轮 `run_prompt` 必须把标志复位。
9. **`JoinHandle` 只能被 poll 一次**：`tokio::select!` 里已完成的任务若再 `timeout(handle).await` 会 panic `JoinHandle polled after completion`，导致 `save_messages` 和 `status idle` 静默不执行。用 `prompt_finished` 标志保护（当前实现已修，别改回去）。
10. **拒绝审批返回 `Ok(...)`，不是 `Err`**：`GuardedTool` 用 `AgentToolResult::text("工具 X 未执行：原因…")` 让模型知道被拒并自行调整，不要抛 `AgentError` 触发重试风暴。审批等待有 300 秒超时。
11. **API Key 不回显**：`GET /api/settings` 只给 `ModelView`（`api_key_set` + `api_key_masked`），`GET /api/config` 给 `ConfigView`；`PUT /api/settings` 中 `api_key` 为空表示保留库中原值、`"-"` 表示清除。任何接口都不要把 `AppConfig` / `ModelConfig` 整个 `Json(...)` 出去。
12. **路径安全**：Web 文件 API 一律走 `workspace::safe_join`（拒绝绝对路径、`..`、越界）。Windows `canonicalize()` 会返回 `\\?\` 前缀，`main.rs` 已做回落，别在 UI 里直接显示 verbatim 路径。
13. **上下文恢复与界面回放是两套数据**：`messages` 表（一行一条 `AgentMessage`，按 `idx` 排序）喂给 `AgentBuilder::messages`，`events` 表供前端重建。不要合并、不要从事件流反推上下文。
14. **删除会话的顺序不可调换**：`DELETE /api/sessions/{id}` 必须 `cancel()`（中断运行中的 Agent）→ 等待 `running` 结束 → `bus.mark_deleted()` → `WorkspaceDb::delete_session()`（单事务删 `session` / `events` / `messages` / `message_blob` / `compaction_block` / `compaction_ref` 各表的对应行；磁盘上的 `.rcode/blobs/` 不随事务删除）。否则后台任务收尾的 `save_messages` / `emit` 会写入孤儿行。`EventBus::emit` 与 `Session` 的 `invalidate` / `do_run` 收尾都要判断 `is_deleted()`。
15. **重命名只改 `session.title`**：`Session::rename` 更新内存 title 并 `UPDATE session`；`GET /api/sessions` 直接从各 `WorkspaceDb` 读表（权威数据源），不要只改内存、不要重建事件流。首次 prompt 的自动命名只在 title 仍为「新会话」时触发，用户手动改名后不得被覆盖。
16. **配置只在 SQLite，不在内存常量里**：`AppConfig` 是 `GlobalDb::effective_config()` 从 `models` / `workspaces` / `roles` / `config` 解析出的**内存投影**（角色的提示词与名称来自 `roles` 表，`config.system_prompt` 仅作兼容镜像），不是持久化对象。运行期改配置必须走 `PUT /api/settings` → `replace_settings`（单事务）→ `refresh_config`（更新 `SharedConfig`、`auto_approve`、invalidate 所有 Agent）。
17. **模型/工作区可多条，active id 必须有效**：`active_model_id` / `active_workspace_id` 存在 `config` 表；`active_ids()` 会校验并在失效时回退到第一行。`put_settings` 保存后必须重新解析并回写这两个 id，避免指向被删掉的行。
18. **会话始终绑定自己的工作区**：每个 `Session` 持有自己的 `Arc<WorkspaceDb>` 和 `workspace_path`，Agent 工具在该会话**创建时**的工作区运行，不要改用全局 active workspace。active workspace 只决定「新建会话的归属」与「文件树/文件预览根目录」；点选别的分组的会话时，前端先 `POST /api/workspaces/{id}/activate` 同步。
19. **设置保存后必须重建工作区连接与会话内存**：`put_settings` 要 `retain` 掉不属于新列表的 session、`WorkspaceDb::open` 新路径，再从所有 DB `list_sessions()` 补齐内存 Session（否则前端看得到会话但 `find_session` 返回 404）。移除工作区**不删磁盘上的 `workspace.sqlite`**，重新添加同一路径可恢复会话。
20. **模型连不上必须超时报错，不能无限等待**：`Session::do_run` 的 watchdog 从 prompt 起限时 `connect_timeout_secs` 等待首个真实模型事件，超时必须依次 `cancel_requested=true` → `agent.abort()` → `approvals.reject_all()` → `bus.emit("error", ...)` → `bus.emit("status", idle)` → `break`，否则界面会停在 running 且发送按钮永远禁用。`counts_as_model_response` **必须排除** `TurnStart` / user 消息（它们在 HTTP 完成前就发出），`RetryScheduled` 要重置窗口而不是标记已响应。底层 `make_stream_fn` 还要覆盖 `SimpleStreamOptions.stream_idle_timeout`（库默认 300s 太长）并保留 `opts.signal`（agent 的 abort token，用于取消在途 HTTP 与重试等待）；`reqwest` 用 `Client::connect_timeout` 而不是 `.timeout()`——后者覆盖整个流式 body，会截断长回复。不要给 `faux` 路径套上会误伤的短超时。
21. **失败必须分流：网络错误停，过载错误按配置重试**：`make_stream_fn` 是重试的唯一归属，`SimpleStreamOptions.max_retries = Some(0)` 必须保持（库内建重试是硬编码指数退避，且把传输错误视为可重试）。拦截 terminal `AssistantMessageEvent::Error` 时**绝不能先 `producer.push`**——producer 遇到第一个 terminal 就 `done = true`，之后 push 全部无效。`classify_model_error` 的三类规则不可混淆：`Overloaded`（408/409/429/>=500 或 rate-limit 文本）→ 固定间隔重试最多 `retry_max_attempts` 次；`Network`（`http error:` 无状态码、timeout、connection 等）→ 立即停止；`Other`（auth / abort / SSE 解析等）→ 原样报错停止。重试只在 `produced_any == false` 时允许，否则会重复半截回复。Agent 不知道重试发生，用户消息不得重复追加。
22. **重试等待不能被 watchdog 误杀**：`Session::first_event_deadline_ms` 存的是**绝对 unix-ms 最晚响应时刻**，每次重试设为 `now + retry_interval + connect_timeout`；watchdog 到期分支先读它，若仍大于 now 就把本地 deadline 顺延到该时刻并 `continue`。**重试 sleep 结束后不要把这个值清零**，否则 watchdog 会退回最初的 deadline、杀死仍在正常进行的第 N 次尝试。`do_run` 开头每次运行重置为 0。
23. **`.agents` 只在 Agent 构建时读取**：`capabilities::load` 在 `build_agent()` 里调用，产物（系统提示词片段 + 额外工具）随缓存 Agent 一起存活；`Session::invalidate()` / `POST /api/agents/reload` 丢弃缓存后，下一次 prompt 重新扫描。不要在运行时给 Agent 换工具集（不变量 5），也不要让 `GET /api/agents` 启动任何 MCP 进程。技能/MCP 工具仍需挂在 `AgentBuilder::tools()` 上，不能另开执行路径。
24. **能力发现失败不能阻断提问**：技能解析失败、`mcp.json` 损坏、单个 server 握手失败一律记入 `errors` / `tracing::warn`，`build_agent()` 仍要成功。MCP 工具必须经 `tools.rs::wrap_tool(..., force_approval = true)` 包装；工具名 `mcp_<server>_<tool>` 要 sanitize、≤64 字符、跨 server 去重；`env` / `headers`（常含密钥）绝不回显到 `/api/agents`、事件流或日志。
25. **MCP 子进程随 Agent 回收**：stdio `Child` 由后台 pump task 持有并 `kill_on_drop(true)`，task 的 `JoinHandle` 用 `DropTask` 在最后一个 `Arc<Client>` 释放时 abort。不要改成全局长驻连接池，否则 `invalidate()` 后子进程泄漏。Windows 上 `npx` 等 `.cmd` shim 必须走 `cmd.exe /C`（见第 9 节）。
26. **MCP `isError` 以文本返回**：`tools/call` 结果里的 `isError` 用 `AgentToolResult::text(...)` 让模型自行调整，不要抛 `AgentError` 触发重试风暴（同不变量 10）；传输层 / JSON-RPC 层的失败才返回 `Err(AgentError::Tool)`。`load_skill` 找不到技能时也返回带目录清单的 `Ok(...)`。
27. **文件树默认折叠、按层懒加载**：`workspace::tree` 每次只返回 `rel` 的**直接子项**（`WalkDir` `min_depth(1).max_depth(1)`，`depth` 是相对工作区的绝对层级），不要退回深度 3 的全量平铺，否则左侧栏会被深层目录撑满。前端 `S.treeExpanded` / `S.treeChildren` 维护展开态与缓存，`loadTree()` 时清空（刷新、切工作区都回到全折叠），`renderTree()` 必须同时更新 `#side-tree` 与 `#pane-tree`；行点击用 `document` 上的事件委托，因为每次展开都会重建行 DOM。
28. **上下文统计只读、不加新表**：`GET /api/sessions/{id}/context-stats` 由 `context_stats::compute` 现场从 `messages`（provider `Usage` + 估算）与 `events`（`compaction` / `tool_end` 事件）计算，不写库、不缓存、不在 `AppState` 里存结果；新增统计字段只改 `ContextStats` 与 payload，不要为它开表。`tiered` 模式额外用 `compaction::build_view` 组装模型实际收到的视图，并从 `message_blob` / `compaction_block` 聚合卸载量与块数量（仍是只读查询，`blob_stats` / `block_tier_counts`）。压缩历史读的是结构化 `compaction` 事件，**不要**去解析 `status` 文案。
29. **分片上传的顺序与原子性**：客户端顺序发 chunk，服务端按 `chunk_index` 追加写**同一个**临时文件（无分片目录、无 merge 阶段、不在内存攒整文件）；`received[i]` 必须在字节落盘之后才置位；`complete` 先校验全部分片齐全再 `rename` 入位（跨盘降级 copy+delete），未完成的半成品永远不出现在文件树里。临时文件放 `<工作区>/.rcode/uploads/`（在 `IGNORED` 列表内，树不可见），会话过期由 `upload_init` 的清扫逻辑删除。
30. **轨迹 trace 与 S.tools 是两套数据**：`S.trace`（按序的用户/助手/思考/工具/上下文条目，供时间线面板渲染）与 `S.tools`（仅工具，供 badge 计数）各自维护、不要合并；流式事件（`message_delta` / `thinking_delta` / `tool_update`）靠 `key` 命中已有条目**原地更新**，不要每个 delta 追加一行；计时只用浏览器时钟（`Date.now()`），start/end/duration 同钟且不为负；`traceClose()` 保证瞬时步骤（user prompt / 上下文注记）不会永远停在「进行中」。
31. **登录默认关闭、开启必须设 admin 密码**：`auth_enabled=false` 时所有请求都是隐式 admin，`owns_session` 全放行，旧部署行为零变化。开启的硬性前提（在 `auth_put_settings` 校验）：admin 密码已设；`user_mode` 为 `"cas"` 或 `"ldap"`，且对应模式已配置服务器地址（CAS 填地址；LDAP 填地址 + DN 模板）；`auth_secret` 首次开启时随机生成并落库，丢失它会使全部票据失效。密码是 `HMAC-SHA256(salt,password)` 十六进制，`admin_password` 留空=保留、`-`=清除；任何接口都不得回传 salt / hash / secret，只回 `AuthView`（布尔标志 + 脱敏 CAS/LDAP 配置）。
31a. **CAS / LDAP / OAuth2 三者互斥，`user_mode` 是唯一开关**：`user_mode == "cas"` 时 `/api/auth/cas/login` 生效，`/api/auth/login` 仅识别 admin；`user_mode == "ldap"` 时 `/api/auth/login` 同时识别 admin（本地密码）和普通用户（LDAP simple bind）；`user_mode == "oauth2"` 时 `/api/auth/oauth2/login` + `/api/auth/oauth2/callback` 生效（换 token、拉 userinfo、用 `oauth2_userinfo_username_field` 取用户名）。不可能同时用多套，保存设置时服务端强制校验。三组配置字段相互独立，均持久化到 SQLite `config` 表，密钥字段一律脱敏、不回显。
32. **票据是无状态签名 Cookie，不存会话表**：`issue_token` = `base64url(json principal).base64url(hmac_sha256(secret, body))`，principal 含 `username/role/source/exp/jti`。`HttpOnly; SameSite=Lax`；`verify_token` 校验签名、过期、撤销表（`AuthRuntime.revocations`，进程内，重启即全员下线）。**不要在持有 `std::sync::MutexGuard`（auth_runtime）时跨 `.await`**——会让 future 变 `!Send`、axum Handler 编译失败；缓存 CAS ticket 时先把锁内值取出来再 await。
33. **CAS 与 admin 是两个独立入口，admin 永不跳 CAS**：普通用户走 `/api/auth/cas/login` → CAS `/login?service=` → `/api/auth/cas/callback` 用 `/validate`（CAS 2.0 明文 `yes\nuser`）校验 → 建立 `role=user,source=cas` 票据；admin 走 `/api/auth/login` 账号密码 → `role=admin,source=local`。前端登录页 `?admin=1` 只显示密码表单、隐藏 CAS 按钮（`login.js::renderLogin`），两者不要合并或互相跳转。CAS 票据缓存 60 秒防重放，`service` 用请求 Host 拼、两端必须一致。
34. **工作区按用户解析，不要用全局 active workspace 覆盖**：`auth_gate` 把 Principal 注入请求 extensions，`CurrentUser` 读取它。所有文件 / git / 能力 handler 一律用 `state.workspace_for(&user.0).await?`（admin 走配置的活动工作区，普通用户走 `<临时目录>/<用户名>/workspace` 并首次自动建库注册），**不要再调用 `workspace_path()` 处理这些请求**（仅 `AppState::workspace_for` 内部对 admin 分支用它）。`activate_workspace` 等改工作区的接口是 admin-only。
35. **会话归属隔离，admin 也不例外**：全局 `session_owner` 表记录 owner；`list_sessions` 按 owner 过滤（`enforced=false` 时放行）、`create_session` 在 auth 开启时 `claim_session`、`delete_session` 校验后 `unclaim_session`、`find_session(state,id,user)` 用 `owns_session` 拦截（跨用户访问 `403`）。新增任何按会话 id 操作的接口都必须走 `find_session` 或显式 `owns_session`；开启登录前的无主会话开启后对所有人不可见。`session_ttl_secs` 之外的鉴权配置改动通过 `/api/auth/settings`（单独端点，不属于整份 `PUT /api/settings`）。
36. **普通用户的模型/角色是管理员指定的默认值**：`user_default_model_id` / `user_default_role_id` 存 `config` 表，由 `PUT /api/settings` 写入并在保存后 `normalize_user_defaults()` 校验回写；`AppState::effective_config_for(user)` 只给「登录开启 + 非 admin」覆盖模型字段与系统提示词，超时/重试/压缩等仍用全局值。每次 `post_prompt` 重新解析并注入 `Session::run_prompt(..., cfg)`（存在 `config_override` 里供 `build_agent()` 读取），**不要**把普通用户默认值写进全局 `SharedConfig`（那会改掉 admin 的 active 选择）。`GET /api/config` 按身份返回对应的 active ids；前端顶栏下拉对普通用户 disabled，两个 onchange 还要判空 `isAdmin()` 兜底。
37. **max_tokens 截断走压缩后续跑，不是直接结束**：`do_run` 的 `AgentEnd` 若为 `StopReason::Length`，压缩开启、非 faux、未取消且未超 `MAX_LENGTH_CONTINUES`（当前 1）时，必须在截断点调用 `maybe_compact()`、用「继续完成未完成部分」的 user 消息重建 Agent 再跑一次，并临时把 `config_override.max_tokens` 翻倍（下轮 prompt 会被覆盖，不改库）。续跑前必须 `invalidate()` 并快照/恢复 `managed_mcp` / `managed_skills`，否则能力会丢失；watchdog 的 `first_event_deadline_ms` 也要复位。faux / 压缩关闭 / 已续跑一次时保持原来的 `status idle` + 截断说明。压缩事件与 `agent_end` 的文案要同步反映「正在继续」，不要出现「运行结束」与「已压缩继续」自相矛盾。
38. **推理模型的思考必须留在卡片里**：`models.reasoning` 是每模型开关（默认关）。开启后 `build_openai_provider` 给 `Model` 设 `reasoning=true` 并挂 `OpenaiCompletionsCompat`（`thinking_format=Deepseek`、`requires_reasoning_content=true`、`reasoning_counts_toward_max_tokens=true`、`max_tokens_field=MaxTokens`），`make_stream_fn` 同步设 `opts.reasoning=Medium`。根因：rpi-ai 虽无条件解析 `reasoning_content` 为 `thinking_delta`，但**默认不回传**历史思考，且只有思考、没有文本/工具调用的 assistant 消息在重放时会被整条丢弃——截断续跑/压缩后模型丢失自己的思考，就把思考以纯文本写进 `content`（「思考跑到回答外面」）。开关关闭时不改任何请求形状，普通模型保持原样。
39. **压缩必须每轮有确定收益，不许退回「本轮不压缩」**：入口 `compaction::maybe_compact` 按 `compaction_mode` 分流——`mask_summary`（默认）固定为 **观察掩码（本地）→ 摘要检查点（模型）→ 硬截断（本地）→ handoff（本地）**，后面的层只在前面的层不够时生效；`tiered` 为 **L0 卸载 → L1 掩码 → T1 折叠 → T2/T3 蒸馏 → 硬截断 / handoff**（细则见不变量 48）。`mask_summary` 的收益约束不变：摘要只有在压缩后 ≤ 原值 × `MIN_SUMMARY_GAIN`（0.15）时才采用，**不要恢复成「收益不足就 `bail!`」**；摘要失败要累加 `Session.compaction_failures`，连续 `MAX_CONSECUTIVE_COMPACTION_FAILURES`（2）次后跳过模型调用（熔断），成功一次即清零（两种模式共用这套计数）。只有 `after >= before` 或仍高于窗口阈值（`compaction_threshold_ratio`）才升级到 handoff——**不要用截断续跑那个低门槛当升级条件**，否则一次 max_tokens 截断就会把整段历史换掉。压缩结果落库顺序仍是先 `invalidate()` 再 `store.save_messages()`。
40. **掩码与硬截断不能破坏 tool_call / tool_result 配对**：`mask_blocks` 只改内容（文本 / 思考 / 工具参数），**绝不动 `tool_call_id`、消息顺序与条数**；`hard_truncate` 的保留边界若落在 `ToolResult` 上必须向前回退到它的调用所在的 assistant 消息，`keep_from == 0` 时返回 `None` 而不是切出孤儿结果。硬截断必须保留「原始任务」锚点（第一条 user 消息）与最近若干条原文。`tiered` 模式的视图层同样不许拆配对：`build_view` / `render_view` 必须在覆盖区间**末尾**插入摘要块、首条 user 消息无条件钉住、视图永远不结束在摘要上；`<r ref="…">` 头只加在文本块上，工具调用参数与工具结果字节保持不变。
41. **状态外置走表，不走散文件**：压缩兜底的交接记录写进工作区库 `handoff` 表（`save_handoff` / `latest_handoff` / `list_handoffs` / `mark_handoff_consumed`），**不要改成 `.rcode/handoff/*.md` 之类文件**——建表已在 `SCHEMA_WORKSPACE` 里，老库靠 `CREATE TABLE IF NOT EXISTS` 自动补。transcript 被替换成单条引用 handoff id 的 user 消息，事件流（`events`）不动。
42. **记忆的失败路径必须优雅退化**：`memory_embedding` 的每一步（开关关闭 / 缺 key / 网络失败 / 响应形状不对 / 向量维度或模型不匹配）都退化为关键词检索，不得报错中断提问；向量按 `embedding_model` + `embedding_dim` 隔离比较。`memory_enabled` 关闭时工具与自动召回/总结都不启用。运行后的自动总结必须用静默 bus（`EventBus::open_silent`），不能往可见事件流里写第二个 Agent 回合；`memory_saved` / `memory_recalled` / `memory_deleted` 三条事件必须在 `web/core/core.js` 的 `EVENT_KINDS` 里注册。
43. **前端插件只是资源，不是代码扩展点**：`server/plugins.rs` 只解析 manifest 并按**预校验过的资源清单**提供 JS/CSS（`..` 与绝对路径请求不到），Rust 进程不加载任何插件代码；`type` 目前只有 `tool-call-render`。
44. **分支只能锚在已完成轮次**：`POST /api/sessions/{id}/fork` 的 `at_seq` 必须是 `agent_end` 事件（缺省取最近一次），复制 `messages` 时按最近一条 `compaction` 事件截断，源会话与事件流都不改。`fork_session` 必须同时复制 `message_blob` / `compaction_block` / `compaction_ref`，否则子会话里会出现取不回原文的 `[unloaded …]` 指针和失去来源的摘要块。
45. **沙箱只在 Linux，且不要用 `pre_exec`**：Landlock 通过自身隐藏子命令 `__rcode_sandbox_exec` 自重启后 `exec` 真实 shell（多线程进程里 `pre_exec` 有死锁风险）；`RCODE_SANDBOX` 未设=尝试+降级、`on`=fail-closed、`off`=关闭，降级必须打警告而不是静默。Windows / macOS 分支直接返回"不启用"，别在那边引入平台依赖。
46. **评测运行必须串行、单例有硬超时、工具自动批准**：`bench::runner` 每个（模型 × 变体）组合是一条独立 `bench_run`，批次在后台任务里**按序执行**（两个原因：并行会抢 provider 限流扭曲耗时；变体 pin 会改工作区级能力状态必须互斥）。每个用例新建干净会话（标题带 `[bench]` 前缀、auth 开启时 `claim_session` 归属发起人），`cfg.auto_approve = true` 后跑 prompt，`tokio::time::timeout(CASE_TIMEOUT = 15 分钟)` 到点 `cancel()` 并记失败，绝不能让单个用例挂死整个批次。变体 pin 用快照恢复点回滚：恢复按**内容指纹**（FNV-1a 64 位）找“内容相同的最新版本”，不要改成按版本号回退——rollback API 是追加新版本行，版本号无法指回；应用失败只记 `tracing::error` 并继续跑（快照里如实记录实际状态），恢复失败逐条记警告不中断。判分取最后一条助手文本消息；`passed=NULL` 表示待人工，不算失败。
47. **子 agent 是同步委派、独立会话、审批回父会话**：`subagent` 工具**等子 agent 跑完**再把结论作为 tool result 交回同一轮（`rpi-agent` 的工具批次本身并发执行，父 agent 一条消息里发起多个委派仍然并行）；不要改成「立即返回 started subagent <name>、稍后再唤醒父 agent」——rcode 的会话一次 prompt 只有一轮 run，再唤醒需要额外的注入通道。子 agent 必须是**独立会话**（落库、可回放），事件写在它自己的 `EventBus` 上；只有审批事件转发到父会话（共享 `ApprovalBroker`），否则子 agent 的写文件 / 执行命令会卡在没人能批的状态。子 agent **不继承父 agent 的对话历史**，需要的信息由 `task` / `context` 参数显式交代；子 agent 内部不加载 MCP / 技能（每次握手都要起子进程），也不给 `todo_write` / `ask_user_question`（它们的等待会打在错误的会话上）。委派深度由 `subagent_max_depth` 控制，子 agent 只有在深度预算允许时才拿到 `subagent` 工具。
48. **`tiered` 卸载指针只替换一次、原文必须可回溯，持久化 transcript 永远是原始 transcript**：L0 在工具结果**到达时**（`tools.rs` 的 `UnloadHook`）把 ≥ `ccr_min_tool_tokens` 的结果写进 `message_blob` 并换成 `[unloaded …]` 指针；同一 `tool_call_id` 再遇到时直接跳过（`is_unloaded_text`），**不要事后改写已卸载的指针**——「到达即替换、之后不变」是前缀缓存稳定的前提，也正因如此不能再退回「压缩时才掩码」作为 tiered 的主路径。原文 ≥ `BLOB_FILE_THRESHOLD_TOKENS`（64K）时导出到 `<工作区>/.rcode/blobs/<会话>/<ref>.txt`，DB 只存路径。检索统一走内置 `context_retrieve(ref, offset?, limit?)`：≤ `ccr_inline_tokens` 内联、更大的按行分页、导出文件返回路径让 `read_file` 读；ref/原文缺失时以**文本**返回让模型重跑工具，不抛错。卸载只在 `tiered` + `ccr_enabled` + 非静默 bus 时启用（记忆总结的 Agent 不卸载）；`compaction_block.start..end` 永远针对原始 transcript，`clamp_blocks` 在硬截断缩短历史后失活越界块，不要让块与视图错位。`mNNNNN` = 原始下标 + 1（存 `compaction_ref`），折叠不得给后面的消息重新编号；折叠块是视图，**绝不把摘要写回 `messages`**。视图必须在**构建 Agent 之前**重建（`prepare_tiered` / `sync_tiered` 先 `invalidate()`），否则缓存 Agent 会拿原始 transcript 覆盖视图。

49. **模型调用频率限制是「发送前」的进程级闸门，不是事后重试**：有些端点不接受高频调用，只靠 `retry_max_attempts` 事后补救 429 会在连续触发时反复失败。`models.min_interval_ms` / `models.rpm_per_min`（每模型，`0` = 不限，走 `clamp_model_min_interval_ms` / `clamp_model_rpm`）由 `AppState.limiter`（`agent/ratelimit.rs::RateLimiter`，进程内唯一）执行，`Session::new` 必须传入同一个实例，子 agent 通过 `SubagentHost.limiter` 共享。闸门**按 Base URL + 模型 ID + Key 指纹分桶**（不同模型/端点不互相拖慢，Key 只存 FNV 指纹、绝不落日志或回显），所有发起模型请求的路径都要过：`session.rs::make_stream_fn`（每次尝试前，含重试）、`compaction.rs::summarize_region`（压缩摘要）、`git.rs::generate_message`（AI 提交信息）。排队是预期静默：`first_event_deadline_ms` 要顺延到「等待 + 连接窗口」之后（与重试等待同一规则，不变量 22），状态推 `status`（`state: retry`）说明排队；取消必须能丢弃排队中的请求。新增任何直接调用 `provider.stream_simple` 的路径都要同步接入，否则该路径会绕过限流。模型块字段随 `cfg` 走（子 agent 覆盖模型时同步 `min_interval_ms` / `rpm_per_min`），不要改回全局一个值。

50. **`shell` 别名与平台命令工具是同一个实现，必须一起过审批门**：上游模型常按 Responses API 的内置 `shell` 工具发起调用，只声明 `powershell` / `bash` / `cmd` 的网关会以「declared no such tool」整条拒掉。`tools.rs::push_shell_tool` 因此把平台工具再包一层 `ShellAliasTool`，以 `shell` 名声明、`execute` 直接委托内层；**它不是第四个 shell 实现**，不许绕过 `GuardedTool`、不许单独指定 cwd / 沙箱。`needs_approval` / `approval_reason` 必须同时覆盖 `shell`（否则别名会变成免审批的执行入口），`builtin_tool_views` 会把它列进能力面板；系统提示词仍只提示平台工具名（`ShellKind::hint()`）。

51. **会话全文搜索的索引只是 `events` 的派生物，永远不许当第二数据源**：`storage/search.rs` 从 append-only `events` 按会话水位（`search_progress.last_seq`）**增量**抽取语义字段（`title` / `prompt` / `response` / `thinking` / `tool_call` / `tool_result`）写进同库的 `search_doc` + 两张 contentless FTS5 表（`search_fts` trigram 折叠文、`search_cjk` bigram）。规则：① 索引可以随时整体重建，所以**不做迁移**——`search_state.version` 与 `INDEX_VERSION` 不符就 `reset()` 清空重来；② 只读 `events` / `session.title`，绝不反过来改它们，也不去读 `messages`（不变量 13）；③ 删除会话时 `search::forget(&tx, id)` 必须挂在 `delete_session` 的**同一个事务**里，且顺序在 `DELETE FROM session` 之后（`sync_titles` 会把还存在的会话标题补回去）；④ 重命名要同步标题行（`WorkspaceDb::rename` → `search::sync_title`），旧标题不得继续可搜；⑤ FTS5 只负责**提名候选**，每条命中必须在 Rust 侧用折叠文做精确子串校验（`analyze`）后才返回，短于 3 个码点且非 CJK 的词没有 trigram，走「按时间倒序限量扫描 + 校验」，此时 `complete: false` 表示只覆盖了已索引部分——不要为了省事直接把 MATCH 结果当答案；⑥ 索引与查询都是同步 SQLite，走 `spawn_blocking` / 每次搜索的有限批量（`INDEX_BATCH_ROWS`），别放进 async 上下文阻塞运行时。搜索**接口层必须自己做可见性过滤**：`GET /api/search/sessions` 按 `session_owner` 收窄（admin 也不能看别人的会话，不变量 35），`GET /api/sessions/{id}/search` 一律先 `find_session(state,id,user)`；模型侧的 `agent/session_search.rs` 只持有本会话的 `Arc<WorkspaceDb>`，跨工作区/跨用户泄漏在构造上就不可能。前端 `web/feature/search.js` 用服务端返回的 `segments` 高亮，不在浏览器里重做分词。

52. **ACP 接管是「外部进程 + 原会话缝合」，不是第四种 agent 内核**：`agent/acp.rs` 只做 client（`PROTOCOL_VERSION = 1`，stdio JSON-RPC 2.0），把外部 agent 的过程翻成带 `acp_` 前缀的事件、用**原会话的 `EventBus`** 发出（先写库再广播，不变量 1），结论压成单条交接说明写进 `messages`——`events`（回放）与 `messages`（上下文）的缝合点只在这里，不要把两者混起来。规则：① 外部 agent 反弹的 `session/request_permission` 必须走原会话的 `ApprovalBroker`（用户在原界面批准），`fs/read_text_file` / `fs/write_text_file` 必须经 `resolve_workspace_path` 限制在会话工作区（ACP 的绝对路径先转相对、越界拒绝），读文件回传 ≤ 512 KiB——不要给外部 agent 绕过审批或越出工作区的通路；② 单条 `session/update` 文本块 ≤ 64 KiB、交接说明 ≤ 12 KiB，防止灌爆事件表 / 上下文；③ 接管作为独立后台任务跑（`Session::acp_takeover` 持有 `running` 标志），期间再发 prompt 或再次接管必须拒绝；④ **单向**：跑完一轮把结果交回原会话，不实现双向会话同步。⑤ profile（命令 / 参数 / 模型 / 思考程度 / 环境变量 / 模式 / 超时）存 `config` KV 的 `acp_config`，ACP v1 没有标准模型/思考字段，只能靠 `{model}` / `{effort}` 占位符展开，占位符为空时连同悬空的选项 flag 一起丢弃；超时走 `clamp_acp_timeout_secs`（默认 900，30–7200）。
53. **工具调用的 `reason` 只用于界面展示，执行前必须剥离，且绝不能传给内层工具或 MCP**：`GuardedTool` 在 provider 看到的 schema 里加一个顶层可选 `reason`（`schema_with_reason`：非 object / 无 `properties` / `$ref` / `oneOf`/`anyOf`/`allOf` / 封闭 `additionalProperties` / 工具已有 `reason` 参数时**不改 schema**，原样暴露），`execute` 与 `prepare_arguments` 里先 `take_reason`（去空白、截 200 字符）把它从参数里摘掉，再进审批门 / 路径检查 / 快照 / 内层工具。审批事件把这句话放进 `approval_request.purpose`，`tool_start.args` 里模型填的 `reason` 仅作展示。不要把它当真实参数写入 args 落库回放给工具，否则 MCP server 会收到未知字段、`edit` 的参数归一化也会被带偏。

### 4.1 SQLite 表结构速查

| 库 | 表 | 关键列 |
| --- | --- | --- |
| 全局 `~/.rcode/config.sqlite` | `models` | `id, name, provider, model_id, base_url, api_key, api_key_from, enabled, supports_vision, reasoning, min_interval_ms, rpm_per_min, sort_order, created_at`（`api_key_from` 指向源模型 id，由前端克隆模型后填写，服务端按需解析源模型 key，前端不回显 key；`min_interval_ms` / `rpm_per_min` 是调用频率限制，`0` = 不限，老库靠 `pragma_table_info` 补列） |
| | `workspaces` | `id, name, path, created_at, last_used_at` |
| | `roles` | `id, name, prompt, description, builtin, sort_order, created_at` |
| | `config` | `key PRIMARY KEY, value`（`active_model_id` / `active_workspace_id` / `active_role_id` / `user_default_model_id` / `user_default_role_id` / `system_prompt` / `auto_approve` / `connect_timeout_secs` / `stream_idle_timeout_secs` / `retry_max_attempts` / `retry_interval_secs` / `max_tokens` / `proxy_url` / `https_proxy` / `compaction_enabled` / `compaction_threshold_ratio` / `compaction_retain_ratio` / `compaction_mode`(`mask_summary`\|`tiered`) / `ccr_enabled` / `ccr_min_tool_tokens` / `ccr_inline_tokens` / `compact_nudge_min_usage` / `compact_nudge_growth_tokens` / `compact_emergency_usage` / `compact_preserve_recent_messages` / `compact_preserve_recent_tokens` / `compact_promotion_threshold` / `compact_min_old_gen_blocks` / `memory_enabled` / `embedding_config`(JSON) / `acp_enabled` / `acp_command` / `acp_args` / `acp_timeout_secs` / `acp_config`(JSON：启用开关 + 当前 agent + profile 列表) / `site_title` / `site_icon`；登录 `auth_enabled` / `auth_admin_user` / `auth_admin_salt` / `auth_admin_hash` / `auth_secret` / `auth_user_mode`(`cas`\|`ldap`\|`oauth2`) / `auth_session_ttl_secs` / `cas_*` / `ldap_*` / `oauth2_*`） |
| | `session_owner` | `session_id PRIMARY KEY, owner, created_at`（会话归属，全局库；开启登录后每会话必有 owner） |
| | `memory` | `id, scope, kind, title, content, keywords, session_id, created_at, expires_at, hits, embedding, embedding_model, embedding_dim`（全局作用域；向量列由 `ensure_memory_embedding_columns` 补齐） |
| | `mcp` / `mcp_versions` / `mcp_version_config` / `skills` / `skill_versions` / `skill_version_body` / `user_capability` | 管理员托管能力（带版本）与按用户授权 |
| 工作区 `<path>/.rcode/workspace.sqlite` | `session` | `id, title, created_at, updated_at, provider, model, workspace_id, workspace, status` |
| | `events` | `session_id, seq, ts, type, payload`，主键 `(session_id, seq)` |
| | `messages` | `session_id, idx, json`，主键 `(session_id, idx)` |
| | `memory` | 与全局 `memory` 同列（工作区作用域） |
| | `handoff` | `id, session_id, reason, content, files`(JSON), `before_tokens, created_at, consumed_at` + `idx_handoff_created` |
| | `message_blob` / `compaction_block` / `compaction_ref` | tiered 模式：`message_blob`(`blob_ref PRIMARY KEY, session_id, tool_call_id` 唯一, `tool_name, kind, tokens, body, file_path, position, created_at`)；`compaction_block`(`block_id PRIMARY KEY, session_id, tier, summary, start_idx, end_idx, covers`(JSON), `before_tokens, after_tokens, generation, survived, active, created_at`)；`compaction_ref`(`session_id, idx, ref` 复合主键)。三张表 `CREATE TABLE IF NOT EXISTS`，删会话 / fork 会话时一并复制或删除 |
| | `bench_dataset` / `bench_case` | `bench_dataset`: `id, name, source_file, created_at`；`bench_case`: `id, dataset_id, seq, name, prompt, expected, judge`(contains/regex/exact/manual), `note` + `idx_bench_case_dataset(dataset_id, seq)` |
| | `bench_run` / `bench_result` | `bench_run`: `id, name, dataset_id, dataset_name, status`(running/done/error), `config_json`(模型/角色快照), `capabilities_json`(技能/MCP 版本快照), `variant_json`(pin + 恢复点，`ensure_bench_run_columns` 补列), `created_at, finished_at, total, done, passed, failed, error`；`bench_result`: 主键 `(run_id, case_id)`，`seq, session_id, answer, judge, passed`(NULL=待人工), `detail, manual_note, duration_ms` + 用量七列 `input_tokens, output_tokens, cache_read_tokens, total_tokens, turns, tool_calls, usage_reported`（`ensure_bench_usage_columns` 补列） + `idx_bench_result_run(run_id, seq)` |
| | `mcp` / `mcp_versions` / `mcp_version_config` / `skills` / `skill_versions` / `skill_version_body` | 工作区级能力库（带版本） |
| | `search_state` / `search_doc` / `search_fts`(+影子表) / `search_cjk` / `search_progress` | 会话全文搜索的**派生索引**（不变量 51）：`search_state`(`singleton=1, version`)、`search_doc`(`id` 兼 FTS rowid, `owner`=会话 id, `seq, time, field, text`)、`search_progress`(`session_id PRIMARY KEY, last_seq` 水位)、`search_fts` / `search_cjk` 是 contentless FTS5（trigram / bigram），随时可整体清空重建 |

首次建库由 `GlobalDb::seed()` 播种一个 `faux` 模型和以启动目录为路径的工作区；`OPENAI_*` 环境变量只在首次播种时额外生成一个 `openai` 模型，**之后不再读环境变量覆盖 DB**。旧 `config.json` / `sessions/` 数据不迁移。所有连接用 `Arc<Mutex<Connection>>`，锁毒化时用 `unwrap_or_else(|e| e.into_inner())`；批量写用事务。

## 5. 平台命令工具（用户明确指定，不得改回 bash-only）

| 平台 | 首选 | 降级 | 实现 |
| --- | --- | --- | --- |
| Linux / macOS | `bash` (`/bin/bash` 等) | `/bin/sh`（精简容器） | `create_bash_tool` + `OsExecutionEnv::with_shell_path()` 显式指定 |
| Windows | `powershell` | `cmd`（无 PowerShell 的老系统） | `create_powershell_tool` / 自写 `CmdTool` (`cmd.exe /C`) |

- 起因：本机没有标准 Git for Windows，`bash.exe` 只存在于 WorkBuddy 的 PortableGit 里；rpi-tools 的 `windows_probe_bash()` 只查 `%ProgramFiles%\Git` 和 PATH，从普通终端启动就会报 `shell_unavailable: bash not found`。**不要重新引入对 `bash.exe` / Git Bash 的依赖**。
- `ShellKind::hint()` 会追加到系统提示词，告诉真实模型用哪个工具、哪种语法；`agent/faux.rs` 的演示第 4 步用 `shell.tool_name()` / `demo_command()` 生成。新增平台分支要同时改这三处。
- 覆盖开关：`RCODE_SHELL=cmd|dos|powershell|pwsh`（Windows）、`RCODE_SHELL=sh|bash`（Linux）、`RCODE_SHELL_PATH`（POSIX 自定义路径）。
- 需要审批的工具名集合在 `agent/tools.rs::needs_approval`：`bash` / `powershell` / `cmd` / `shell` / `write` / `edit`。新增命令工具必须同步加入，否则会绕过人工确认（`shell` 别名也必须在集合里，见不变量 50）。
- `shell` 别名（`ShellAliasTool`）：`push_shell_tool` 先 push 平台工具、再 push 它的 `shell` 包装，两者共享同一 `Arc` 内层。不要为了「让模型认得」把平台工具改名成 `shell`（`ShellKind::hint()`、`faux` 演示和审批文案都按平台名走），也不要只声明别名不声明真名。
- 工具调用 `reason` 字段（不变量 53）：`wrap_tool` 包成 `GuardedTool` 时由 `schema_with_reason` 加可选的 `reason`，`take_reason` 在执行前剥离，审批事件放到 `approval_request.purpose`、`tool_start.args` 里模型填的值仅作展示。改工具 schema / 参数归一化时不要把它当真参数传进去。

## 6. 事件协议：新增一种事件要改哪些地方

`WireEvent = { seq: u64, ts: i64, type: string, payload: object }`。新增/修改事件类型时按清单逐项改，漏一项通常表现为「后端发了但界面没反应」：

1. `src/storage/protocol.rs` — 若新增了数据结构或请求体，加类型；
2. 发射方（`agent/session.rs::map_agent_event` / `agent/tools.rs` / `agent/interaction.rs` / `agent/memory.rs` / `agent/acp.rs` / `server/api.rs`）— `bus.emit("kind", json!({...}))`；
3. `web/core/core.js` 的 `EVENT_KINDS` 数组 — SSE 是按 `addEventListener(kind)` 逐个注册的，**没列进来的事件浏览器收不到**；
4. `web/render/transcript.js` 的 `applyEvent` `switch` — 加渲染分支；若该事件属于轨迹（用户 / 助手 / 思考 / 工具 / 上下文五类之一），同步调 `core/core.js` 的 `tracePush` / `traceEnd` 维护 `S.trace`，时间线面板才会显示这一步；
5. `web/core/style.css` — 新卡片/状态的样式；
6. `README.md` 的事件表 — 补一行；
7. 若事件代表运行态变化，确认 `setState` / `replay_end` 的状态恢复逻辑仍正确。

`replay_end` 是 SSE 流里现造的控制事件，**不写入 `events` 表、不经过 EventBus**，payload 只有 `{"running": bool}`。别把它当成需要持久化的业务事件。

`compaction` 事件由 `session.rs` 按 `CompactionReport` 发出，`strategy` 取值见 `compaction::strategy_label()`：`mask` / `summary` / `truncate` / `handoff`（mask_summary）与 `tier1` / `tier2` / `tier3`（tiered）。新增策略要同步 `strategy_label()`、README 的事件表与压缩章节；统计面板读结构化字段，不解析 `status` 文案。

ACP 接管的事件带 `acp_` 前缀（`acp_started` / `acp_tool_start` / `acp_tool_update` / `acp_usage` / `acp_plan` / `acp_mode` / `acp_prompt` / `acp_finished` / `acp_failed`），一律用**原会话的 `EventBus`** 发出（先进库再广播），由 `agent/acp.rs::translate_update` 翻译 `session/update`。新增 ACP 事件同样要进 `EVENT_KINDS` 与 `applyEvent`；它们走 `acp_` 前缀是为了和内置 agent 的 `tool_start` / `tool_end` 区分（前端把外部 agent 的过程渲染成独立一段轨迹）。

## 7. 扩展指南

- **加工具**：在 `agent/tools.rs::build_tools` 里 `create_*_tool(&ctx, ...)` 加入 `raw`，`GuardedTool` 会自动包装；判断是否需要进 `needs_approval`；若会改文件，扩展 `GuardedTool::snapshot`（当前只识别 `write` / `edit` 且依赖 `params["path"]`，相对路径与绝对路径均可，工作区外文件以绝对路径标注 diff）才能生成 diff；同步 `README.md` 与 `DEFAULT_SYSTEM_PROMPT` 的工具列表。纯事件型的内置交互工具（如 `agent/interaction.rs` 的 `todo_write` / `ask_user_question`）不走 `build_tools`：在 `agent/session.rs::build_agent` 里直接 push，不经 `GuardedTool`（无审批、不改文件）；需要等待用户输入的工具用 `storage/events.rs::QuestionBroker`（oneshot + `reject_all`，取消 / watchdog 超时都要 reject），前端答案经 `POST /answer` → `questions.resolve()` 回灌，工具把答案作为普通 tool result 返回（不抛错，避免重试风暴）；`tool_views()` 要并入 `agent/capabilities::report` 的 `builtin_tools`。
- **加 provider**：在 `agent/session.rs::build_agent` 的 `(provider, model)` 分支里加；`provider` 必须能转成 `Arc<dyn Provider>`，模型用 `Model::new(...)` 并配好 `Api`；同时把新值加进设置页 `renderSettingsList` 的 provider 下拉（`models.provider` 是自由文本，DB 不校验枚举）。注意 `make_stream_fn` 负责把 async `stream_simple` 桥接到同步 `StreamFn`（返回 consumer 立刻交回、spawn 任务推事件），换 provider 不要破坏这个桥。
- **加 REST 接口**：`server/api.rs::router` 注册路由，返回 `Result<Json<Value>, ApiError>`（错误统一 400 + `{"error":...}`）；文件相关一律走 `workspace_for(&user).await?` + `safe_join`，并按需要加 `user: CurrentUser` 参数。登录态接口经 `auth_gate` 注入 Principal，公开接口挂 `/api/auth/` 前缀。
- **改会话管理**：重命名/删除涉及 `storage/protocol.rs`（请求结构体）、`server/api.rs`（路由 + `rename_session` / `delete_session`）、`storage/store.rs`（`WorkspaceDb::rename` / `delete_session` 多表事务：session / events / messages / message_blob / compaction_block / compaction_ref）、`storage/events.rs`（deleted 标志）、`agent/session.rs`（收尾抑制写库）、`web/feature/sessions.js`（`renderSessions` / `startRename` / `deleteSession`）、`web/core/style.css`（`.s-actions` / `.s-act` / `.s-edit`）。删除是破坏性操作，前端必须保留二次确认；行内重命名必须保持幂等（`settled` 标志）并阻止事件冒泡到选中会话。当前不做多标签页间的会话列表实时同步，其他标签需刷新。
- **加配置字段**：`config` 表是 KV，无需改表结构。要动的是 `storage/protocol.rs`（`AppConfig` + `Default`、`ConfigView`/`ConfigPatch` 若兼容接口也要支持、`SettingsView` / `SettingsPatch`）、`storage/store.rs`（`seed` 里 `INSERT OR IGNORE` 默认值、`effective_config()` / `settings_view()` 读取，数值类走 `clamp_*` 兜底）、`server/api.rs`（`put_settings` 的 `kv` 组装 + `put_config`，都经 `clamp_timeout_secs` / `clamp_retry_attempts` / `clamp_retry_interval_secs` 之类的校验）、设置页 `index.html` 表单 + `web/feature/settings.js` 的 `openSettings` / `saveSettings`。只有运行时真正需要的值才加进 `AppConfig`（它只是投影）。改完必须 `refresh_config()` + invalidate 所有 Agent 才能生效。三个 active id（`active_model_id` / `active_workspace_id` / `active_role_id`）都要经 `active_ids()` 校验回写；角色字段（`roles` 表、内置角色种子、`restore_builtin_roles`）改动要同步 `POST /api/roles/reset` 语义与顶栏角色下拉。
- **改设置面板**：模型/工作区列表由 `renderSettingsList()` 渲染，`data-kind` / `data-idx` / `data-field` 三个属性驱动就地编辑；重渲染会重建 DOM，所以输入值必须实时写回 `S.settings`（`oninput` / `onchange`），否则「设为当前」「删除」后用户填写的内容会丢。新增行要给一个非空临时 id，否则无法被设为当前。
- **改 `faux` 演示**：`demo_steps` 里每个 `FauxStep` 对应一次 `stream_simple` 调用（一次工具回合 = 一步），改动步数要确认最后一轮仍是文本回复，否则 Agent 可能不停调用工具；每次 prompt 前会 `script.set_responses(...)` 重置共享队列。
- **改压缩**：入口在 `agent/compaction.rs`（`maybe_compact` 按 `compaction_mode` 分流），三层分工——`compaction.rs` 管算法、提示词、视图与两个模式的执行；`agent/nudge.rs` 管 tiered 的节拍判定（用量地板 / 增长地板夹取到 20K–50K / 高压带 / 首见即满 / 未响应不重发）与保留尾部选择；`agent/unload.rs` 管 L0 卸载与 `context_retrieve`。本地层（`mask_observations` / `hard_truncate` / `build_view` / `clamp_blocks`）保持纯函数、不依赖模型调用；改阈值先动 `MIN_SUMMARY_GAIN` / `MAX_CONSECUTIVE_COMPACTION_FAILURES` / `HARD_KEEP_RECENT_MESSAGES` / `TIER1_MAX_FOLD_TOKENS` / `MIN_FOLD_TOKENS` 这几个常量。新增策略或一层时同步 `strategy_label()`、`compaction` 事件的 `strategy`、README 压缩章节与事件表；新配置键按第 7 节「加配置字段」走 `AppConfig` / `ConfigPatch` / `SettingsPatch` / `settings_view` 与 `apply_tiered_patch` 的校验夹取。落库字段只加 `handoff` / `message_blob` / `compaction_block` / `compaction_ref` 这几张既有表（`CREATE TABLE IF NOT EXISTS` 自动补）；**不要**把交接记录改成写文件，也**不要**让折叠摘要写回 `messages`（持久化的永远是原始 transcript，见不变量 48）。
- **改记忆**：`agent/memory.rs` 负责三工具与作用域路由，`agent/memory_embedding.rs` 只负责向量；检索失败必须退化为 `store.rs` 里的关键词打分，不要把向量服务变成硬依赖。新增记忆事件按第 6 节清单同步 `EVENT_KINDS` 与 `applyEvent`。`POST /api/memory/promote`（`api.rs::promote_memory`）只做「工作区 → 全局」的复制：新 id、`scope=global`、按 title + content 去重、不删原件、不写事件流；不要把语义改成移动或直接改 scope。
- **改工作区文件接口 / 搜索**：`workspace/workspace.rs` 的 `tree` / `read_file` / `search` 只收工作区相对路径，共享 `IGNORED` / `MAX_ENTRIES`（600）/ `MAX_FILE_BYTES`（512 KiB）；`search` 的 `mode` 只认 `name` / `content`（`content` 只 grep UTF-8 文本文件，二进制与超大文件只按文件名命中），返回 `{root, items:[{path,name,match}]}` 并按路径排序。路由 `GET /api/workspace/search`（`SearchQuery`）；前端在 `web/feature/panels/files.js`：`🔍` 切换输入框、每次打开在 name/content 间交替、回车搜索、Esc 退出，搜索期间隐藏文件树。预览高亮必须**先 `esc()` 再 `highlightTerm()`**（term 做正则转义），不要在未转义 HTML 上替换。
- **改 ACP 接管**：`agent/acp.rs` 是协议客户端（`initialize` → `session/new` → `session/prompt`，stdio JSON-RPC 2.0），`session.rs::acp_takeover` 管一轮接管的生命周期（起进程、转发 `session/update`、处理反弹请求、交接入上下文）。外部 agent 反弹的能力必须走原会话的审批门与 `resolve_workspace_path` 工作区约束，不要把授权或文件通路开到 `acp.rs` 之外（不变量 52）。profile 存 `config` KV 的 `acp_config`，字段增删同步 `AcpAgentConfig` / `AcpConfig::normalize` / `apply_acp_patch` / `acp_kv_entries` / 设置页 `settings.js` + `settings/list.js` 的 `acp` 编辑器；占位符展开在 `expand_agent_args` / `expand_agent_env`（空值丢弃含悬空 flag）。新增 ACP 事件按第 6 节清单同步前端与 README。
- **改会话全文搜索**：算法与索引在 `storage/search.rs`（`INDEX_VERSION` / `INDEX_BATCH_ROWS` / `search_doc`+两张 contentless FTS5），模型侧在 `agent/session_search.rs`（`workspace` / `session` 两 scope、`MAX_LIMIT=40`），接口在 `api.rs::search_sessions` / `search_one_session`（都是 `spawn_blocking`、自己做可见性过滤），前端在 `web/feature/search.js`（服务端 `segments` 高亮，不在浏览器重做分词）。改 `events` 的语义字段要同步抽取与 `INDEX_VERSION`（旧索引整体重建），不要把它变成第二数据源（不变量 51）。
- **改语音输入**：端侧识别在 `web/core/voice.js`（`getUserMedia` + AudioWorklet 采集 16 kHz PCM）+ `web/tinyasr/worker.js`（WASM Worker）；WASM 与中文模型**不进二进制**，`api.rs::tinyasr_asset` 按白名单从 `RCODE_TINYASR_DIR` → `<rcode>/web/tinyasr` → `<rcode>/../tinyasr` 读取，`no_store` 对 `/tinyasr/*` 前缀跳过以便浏览器缓存大模型。新增静态资源要同步 `asset_version()` 与路由，但不要试图把 WASM/模型 `include_str!` 进二进制。
- **改子 agent**：`agent/subagent.rs` 管三件事——定义发现（frontmatter 复用 `skills::split_frontmatter`，工作区覆盖用户目录）、委派工具、子会话与审批转发。新增委派事件要同步 `web/core/core.js` 的 `EVENT_KINDS`、`web/render/transcript.js` 的 `applyEvent` 与 README 事件表（漏一项就是「后端发了但界面没反应」）。改「子 agent 能用哪些工具」时要同时看 `tools.rs::needs_approval` 与审批转发链路：子 agent 的工具集合默认与父 agent 相同，敏感工具的审批会转发到父会话，子进程没人批就会卡死。
- **改技能 / MCP**：`agent/skills.rs` 只做发现与解析（`split_frontmatter` 是极简实现，只取标量字符串和 `>` / `|` 折叠值，别为两个键引入 YAML 依赖）；`agent/mcp.rs` 做配置解析、两种 transport 的 JSON-RPC 和工具适配；`agent/capabilities.rs` 做装配与静态报告。新增 transport 要保持 `Client::request(method, params, expect, timeout)` 单一入口，并同步 `configs_view` 的脱敏视图与 README 支持矩阵。新增能力工具必须明确 `wrap_tool` 的 `force_approval`，且系统提示词片段要追加到 `cfg.system_prompt` 之后——用户自定义提示词不能丢掉能力目录。新增事件按第 6 节清单同步前端。
- **改评测模块**：`src/bench/` 五个文件各司其职——`dataset.rs` 只管 xlsx 解析（`calamine`；判分方式归一化在 `normalize_judge`，新判分方式要同时改 `judge.rs`）、`runner.rs` 管调度与执行（批次必须串行、单例 `CASE_TIMEOUT` 15 分钟、`auto_approve=true`，见不变量 46）、`judge.rs` 管四种判分（异常转人工，返回 `passed=None`）、`snapshot.rs` 管能力快照与版本 pin（恢复点按内容指纹定位）、`export.rs` 管 xlsx 报告（`rust_xlsxwriter`）。数据表与 CRUD 在 `store.rs`（`bench_*` 方法与四张建表语句；老库列变更靠 `ensure_bench_run_columns` / `ensure_bench_usage_columns`）。接口在 `api.rs` 的 `bench_*` handler。新增 `bench_run` / `bench_result` 字段时必须同步加进对应的 `ensure_bench_*_columns` 老库补列逻辑，否则旧工作区库打开即报错。评测会话走完整 `Session` 生命周期，改动会话/压缩/审批逻辑时要确认评测路径不受影响。

## 8. 编码风格

**Rust**

- edition 2024，模块用 `//!` 文件头说明职责；公开类型/函数必要的文档注释，注释写「为什么」而不是「做了什么」。
- 错误处理：库内部用 `anyhow::Result` + `Context`，HTTP 边界统一 `ApiError`；不要 `unwrap()` 处理用户输入或 IO。`Mutex::lock()` 用 `unwrap_or_else(|e| e.into_inner())` 避免毒化后 panic。
- 共享状态用 `Arc` + `tokio::sync`；原子标志用 `Ordering::SeqCst`（`auto_approve` 用 `Relaxed` 即可）。区分 `std::sync::RwLock`（纯内存短临界区）与 `tokio::sync::RwLock`（跨 await 持有）。
- 不要在持有锁的情况下做同步文件 IO 或 await 网络请求。
- 平台差异用 `#[cfg(windows)]` / `#[cfg(not(windows))]` 成对实现，两边都要能编译（当前 CI 只有 Windows，改动后至少保证另一端语法与类型自洽）。
- 保持 `cargo build` 零警告；新增依赖前先确认真的需要，优先用现有依赖。

**前端**

- `'use strict'`，函数式组织，全局状态集中在 `S` 对象；DOM 查询统一 `$` / `$$`。
- **所有插入 HTML 的动态文本必须经 `esc()`**；Markdown 渲染 `md()` 内部已转义，不要绕过它拼 `innerHTML`。
- `applyEvent` 必须幂等且对缺失节点宽容：回放与实时走同一条路径，任何元素都可能还没创建或已被替换。
- 不引入第三方库；保持深色 IDE 主题，浅色/深色变量在 `style.css` 顶部集中定义。

## 9. 已知坑（不要再踩）

| 现象 | 根因 / 处理 |
| --- | --- |
| `Cannot set properties of null (setting 'innerHTML')` | 审批卡片被 `approval_resolved` 抢先全量替换（见不变量 6） |
| `JoinHandle polled after completion` / 没有 `status idle` | `select!` 后重复 poll 已完成 handle（见不变量 9） |
| `shell_unavailable: bash not found` | Windows 无 Git Bash；按平台策略走 PowerShell/CMD（见第 5 节） |
| 改了 `web/` 下任一文件页面没变化 | 忘记 `cargo build` + 重启 |
| 设置页字段显示旧值 / 绝对路径变成记录 id | 浏览器缓存了上一版 `app.js` 或 `/api/settings` JSON；先查库与接口确认数据正确，再 `Ctrl+F5`，并确认 `no_store` 中间件与 `__ASSET_V__` 还在 |
| 界面显示 `\\?\D:\...` | `canonicalize()` 的 verbatim 路径，用 `main.rs` 的回落逻辑 |
| 回放后出现还能点的「允许执行」 | `S.replaying` / `replay_end` 逻辑被破坏（见不变量 7） |
| 旧会话里仍显示历史报错 | `events` 表是 append-only 历史，重启不会抹掉；测试请新建会话 |
| 删除会话后出现孤儿事件/消息行 | 后台任务尾部写库；按不变量 14 的顺序处理并置 `mark_deleted()` |
| 保存设置后点会话报「会话不存在」 | `put_settings` 重建工作区连接后没有从各 DB 补齐内存 Session（见不变量 19） |
| 切换模型后下一次提问仍用旧模型 | 忘记 `refresh_config()` / `Session::invalidate()`；`AppConfig` 只是内存投影 |
| 多标签页同时保存设置互相覆盖 | `/api/settings` 是整份列表提交，没有版本号或合并逻辑；当前设计如此 |
| 模型连不上，界面一直转圈 / 显示空闲但没回复 | rpi-ai 默认 600s 请求 / 300s idle 超时太长；按不变量 20 加连接 watchdog 与 stream idle 覆盖，超时必须推 `error` + `status idle` |
| 429 被当成网络失败直接停 / 网络不通却反复重试 | 错误分流在 `classify_model_error`；`http error 429:` 有状态码走 Overloaded，`http error:` 无状态码走 Network。不要把两类关键词顺序颠倒 |
| 重试后 Agent 无响应 / 出现重复的半截回复 | terminal `Error` 被提前 push（producer 已关闭），或在 `produced_any == true` 后仍重试。见不变量 21 |
| 第 2、3 次重试被「连接超时」打断 | 重试 sleep 后清掉了 `first_event_deadline_ms`，watchdog 退回原 deadline。见不变量 22 |
| 用 `reqwest .timeout(30s)` 后长回复被截断 | 该 timeout 覆盖整个流式 body，首次连接只用 `Client::connect_timeout`，首事件等待交给 session watchdog |
| Windows 上 MCP stdio server 起不来 / `npx` 找不到 | `npx` / `npm` 是 `.cmd` shim，CreateProcess 不能直接执行；`mcp.rs::build_process` 对非 `.exe` 命令改走 `cmd.exe /C` 并加 `CREATE_NO_WINDOW`，别改回去 |
| 改了 `.agents` 但 Agent 没用上新技能/MCP 工具 | 能力只在 `build_agent()` 扫描并随缓存 Agent 存活；在「能力」面板点「重新加载」或调 `POST /api/agents/reload` 让缓存失效 |
| 演示没生成 diff | `faux` 写入内容带时间戳，通常只在上一次内容完全相同时才不产生 diff（属正常） |
| 压缩「只压掉很小一部分」/ 每轮都压缩但历史不变大 | 保留尾部预算被单条大工具结果撑满、或边界落在 `ToolResult` 上一路回退到 0；摘要本身比折叠掉的区间还大时旧实现直接 `bail!`。现在先做观察掩码、摘要收益不足就降级到硬截断、再不行写 handoff（见不变量 39–41）。`tiered` 模式下同理：可折内容不足 `MIN_FOLD_TOKENS` 时不折，先确认保留尾部预算是否被单条大输出撑满 |
| 压缩后模型报「tool_call 没有对应结果」/ 请求被拒 | 掩码/截断/`render_view` 动了 `tool_call_id` / 消息顺序，或边界落在 `ToolResult` 上没回退，或折叠块 `start..end` 与原始下标错位（见不变量 40、48） |
| `tiered` 模式下模型看到 `[unloaded …]` 却取不回原文 | `message_blob` 行被删（删会话/换库）或导出的 `.rcode/blobs/<会话>/` 文件被手动清理；指针文案已说明「原文可能已被清理」，让模型重跑工具即可，不要伪造原文或改用 `read_file` 猜路径 |
| 切到 `tiered` 后统计面板数字对不上 / 上下文没变小 | 面板按 `build_view` 视图计算，持久化的 `messages` 是原始 transcript；先确认 `compaction_mode=tiered` 且 `ccr_enabled`，再看「分层折叠」卡片里卸载量 / T1·T2·T3 块数量。视图重建发生在构建 Agent 之前，不要在运行中手工改块表 |
| 改了 `compaction_mode` 行为没变 / 保存报 400 | 合法值只有 `mask_summary` / `tiered`，未知模式被 `apply_tiered_patch` 拒绝（整个 patch 不落库）；改完必须 `refresh_config()`，下一次提问重建 Agent 才生效 |
| `tiered` 折叠后模型「忘了」刚做过的事 / 摘要块内容错位 | 摘要按覆盖区间**末尾**插入、首条 user 消息钉住，且视图不结束在摘要上；`clamp_blocks` 在历史缩短后应失活越界块。不要为了「省空间」把摘要写回 `messages`（会破坏 `mNNNNN` 与回溯） |
| 记忆保存/召回后时间线没反应 | `memory_saved` / `memory_recalled` / `memory_deleted` 没加进 `web/core/core.js` 的 `EVENT_KINDS`，SSE 不会转发 |
| 记忆检索报网络错误 / 换向量模型后结果乱 | 向量后端不可用必须退化为关键词；向量按 `embedding_model` + `embedding_dim` 隔离比较，不要跨模型比余弦（见不变量 42） |
| 从 `rpi-tools` import `grep` / `find` / `ls` 编译不过 | 1.5.0 已移除这些独立工具，用 `agent/lookup_tools.rs`（见第 2 节） |
| Windows 命令工具输出中文乱码 | PowerShell 5.1 / cmd.exe 写重定向管道用的是系统 OEM 代码页；`tools.rs::console_encoding()` 用 `GetConsoleOutputCP()` + `codepage` + `encoding_rs` 解码，别改回按 UTF-8 读 |
| Linux 上 shell 命令莫名报权限错误 | Landlock 沙箱生效中（工作区外默认拒绝、系统目录只读）；`RCODE_SANDBOX=off` 可临时关闭，`on` 是 fail-closed（见不变量 45） |
| 老工作区库打不开 / 查评测表报 `no such column` | 新增 `bench_run` / `bench_result` 字段没同步加进 `ensure_bench_run_columns` / `ensure_bench_usage_columns`（见不变量 46 与第 7 节评测条目） |
| 评测运行里的变体跑成了“当前版本” / 跑完能力版本没恢复 | 变体 pin 应用失败只记日志继续跑（快照里如实记录）；恢复失败看 `tracing` 的 `bench variant restore` 警告。恢复按内容指纹找版本，别改成按版本号回退 |
| 评测运行中途卡住不动 | 某个用例把整个批次挂死了？单例有 `CASE_TIMEOUT`（15 分钟）硬超时，到点会 `cancel()`；若真卡住先查该用例会话的运行状态与 provider 是否限流重试中 |
| `cargo add 多 crate --features pkg/feat` 报错 | 本机 cargo 1.99 上的已知行为，直接编辑 `Cargo.toml` 更省事 |
| Docker 构建报 `include_str!` 找不到 `web/...` | `.dockerignore` 只放行 `Cargo.toml` / `Cargo.lock` / `build.rs` / `src` / `web`；构建 context 必须是仓库根（`docker/build.sh` 已算好），不要在 `docker/` 里直接 `docker build .` |
| 容器里建库失败 / 数据丢失 | 镜像用 `RCODE_HOME=/data`；把 `/data` 挂成只读或宿主用户不可写的目录会失败，`/workspace` 同理（镜像内 uid 10001） |
| 模型回复整条报 `declared no such tool` | `push_shell_tool` 只 push 了平台工具、没包 `ShellAliasTool`，或 `needs_approval` 漏了 `shell`（见不变量 50） |
| 工作区搜索漏文件 / 结果 0 条 | 只搜 `IGNORED` 之外、≤512 KiB 的 UTF-8 文本；`name` 模式只匹配路径；命中上限 600；无索引，每次重走树 |
| 「推送全局」后全局出现两条同样内容 | `promote_memory` 只在 title + content 完全相同时去重，改过正文再推就是新条目（预期），不要另加合并逻辑 |
| ACP 接管报「未启用 / 未配置」或按钮一直是灰 | `acp_enabled` 关闭或当前 profile 的 `command` 为空；顶栏按钮由 `S.settings.acp_enabled` + 当前 profile 的 command 决定，设置保存后要重新读 `/api/settings`（`initVoice` / `renderAcpSelect` 才拿到），见不变量 52 |
| ACP 外部 agent 的工具输出恒为空 / 名字被「ACP 工具」覆盖 | `tool_call_update.content` 可能是数组且文本嵌在 `content[i].content.text`（OpenCode），`title` 在 completed 更新里被省略、`rawInput` 到 in_progress 才出现；`tool_output_text` / `translate_update` 已合并，不要把判断改回只读 `block.text` |
| ACP 接管读文件越界 / 拒绝合法路径 | `resolve_workspace_path` 只接受落在工作区内的**绝对**路径（先规范化相对化），`..` 越界拒绝；不要为了绕过报错直接放开 `safe_join` |
| 点语音按钮没反应 / 首次一直转圈 | tinyasr 的 WASM/模型没在 `RCODE_TINYASR_DIR` / `<rcode>/web/tinyasr` / `<rcode>/../tinyasr` 找到，或浏览器不支持 `getUserMedia` / AudioWorklet / WASM；`/tinyasr/*` 不编进二进制，见第 1.2 节例外 |
| 工具调用卡片上「用途」串到了真实参数里 / MCP 报未知字段 | `take_reason` 没在 `prepare_arguments` 与 `execute` 之前剥离，或 `schema_with_reason` 给本不该加的工具加了 `reason`（见不变量 53） |
| 会话搜索第一次很慢 / 老会话搜不到 | 首次搜索要先把该会话的事件补进派生索引（`INDEX_BATCH_ROWS` 批量）；短词 / 非 CJK 走限量扫描，`complete: false` 只是覆盖已索引部分，不是没命中 |

## 10. 改动检查清单

提交/交付前逐项确认：

- [ ] `cargo build` 通过、无新增警告；改过 JS 时对 `web/` 下全部 JS 跑 `node --check`（`core/core.js`、`core/login.js`、`core/app.js`、`render/markdown.js`、`render/transcript.js`、`feature/panels.js`、`feature/panels/*.js`、`feature/sessions.js`、`feature/settings.js`、`feature/settings/*.js`、`feature/layout.js`、`feature/plugins.js`）。
- [ ] 前端拆分未被破坏：新增 JS 文件已同步加进 `asset_version()` 的数组、api.rs 的扁平路由与 index.html 的 `<script>` 加载序列（core 最先、app.js 最后）。
- [ ] `events` 表仍 append-only、seq 单调、先写库再广播；新增事件已同步 `EVENT_KINDS` 与 `applyEvent`（轨迹类事件另需 `tracePush`/`traceEnd`）。
- [ ] 工作区文件管理端点（下载 / 分片上传 init·chunk·complete·abort / mkdir / delete）仍全部走 `workspace_for(&user).await?` + `safe_join`，无路径穿越且普通用户锁定在临时工作区；上传临时文件在 `.rcode/uploads/` 且完成后原子入位。
- [ ] 上下文统计仍只读、不为它开新表（`mask_summary` 读 `messages` + `events`；`tiered` 再用 `build_view` 与 `message_blob` / `compaction_block` 聚合）；压缩历史读结构化 `compaction` 事件而非 `status` 文案。
- [ ] 压缩仍是两种模式且每轮有确定收益：`mask_summary` 保持「掩码 → 摘要 → 硬截断 → handoff」四层（摘要收益不足不 `bail!`、失败计数达阈值后跳过模型调用、升级 handoff 只看窗口阈值）；`tiered` 保持 L0 卸载 → L1 掩码 → T1 折叠 → T2/T3 蒸馏 → L5 兜底，卸载指针只替换一次、`context_retrieve` 可取回、`build_view` 钉住首条 user 且视图不结束在摘要、`mNNNNN` 不重编号、折叠摘要不写回 `messages`（不变量 39–41、48）。
- [ ] 压缩事件的 `strategy` 已覆盖实际产生它的层（`mask`/`summary`/`truncate`/`handoff`/`tier1`/`tier2`/`tier3`），README 事件表与压缩章节同步。
- [ ] 记忆相关改动保持失败退化（向量不可用退化为关键词）、自动总结走静默 bus、三条 `memory_*` 事件已在 `EVENT_KINDS` 注册（不变量 42）。
- [ ] `.agents` 仍在 `build_agent()` 装配、经 invalidate 刷新；MCP 工具强制审批、名称 sanitize/去重、`env`/`headers` 不回显；能力发现失败不阻断 Agent 构建，stdio 子进程随 Agent 回收。
- [ ] 审批门覆盖新增的敏感工具（含 `shell` 别名）；审批卡片渲染仍然幂等、null-safe。
- [ ] 内置工具变更已同步 `builtin_tool_views` / `needs_approval` / 能力面板与 README 工具列表；`push_shell_tool` 仍同时声明平台工具与 `shell` 别名（不变量 50）。
- [ ] 工作区搜索与文件接口仍走 `workspace_for(&user).await?` + 相对路径校验，沿用 `IGNORED` / `MAX_ENTRIES` / `MAX_FILE_BYTES`；前端命中高亮先 `esc()` 再正则转义。
- [ ] 记忆推送全局只复制不移动、按 title + content 去重、不写事件流。
- [ ] ACP 接管仍是单向、外部进程 + 原会话缝合：`acp_*` 事件进 `EVENT_KINDS`（`acp_` 前缀）、反弹授权走 `ApprovalBroker`、文件读写经 `resolve_workspace_path` 限制在工作区、单块 ≤64 KiB / 交接 ≤12 KiB；profile 增删已同步 `AcpAgentConfig` / `normalize` / `apply_acp_patch` / 设置页（不变量 52）。
- [ ] 会话全文搜索仍从 `events` 增量派生、可整体重建、删除/重命名同步索引；接口层自己做 `session_owner` 过滤，索引/查询走 `spawn_blocking`（不变量 51）。
- [ ] 工具调用 `reason` 仍是展示字段：`schema_with_reason` 对不兼容 schema 不改、`take_reason` 执行前剥离、审批事件放 `purpose`（不变量 53）。
- [ ] 语音输入仍是端侧识别：`/tinyasr/*` 不编进二进制、从三个目录白名单读取、`no_store` 对该前缀跳过；新增静态资源同步 `asset_version()` 与路由。
- [ ] `docker/` 改动后 `docker/build.sh` 可构建（`web/` 在构建上下文、`.dockerignore` 不放行密钥与库文件），`RCODE_HOME` / `RCODE_WORKSPACE` 语义未变。
- [ ] 取消路径仍然 `abort` + `reject_all` + 抑制尾部事件 + 复位标志；连接超时路径同样能复位 idle 且推送 `error`（见不变量 20）。
- [ ] 失败分流仍为「网络停 / 过载按配置重试 / 其他原样报错」，`max_retries = 0` 未被改动，重试不在有输出后进行（不变量 21）；watchdog 在重试等待期间会顺延且不清零（不变量 22）。
- [ ] 会话删除仍是「先中断 → `mark_deleted` → 多表事务删除（session / events / messages / message_blob / compaction_block / compaction_ref）」；重命名仍 `UPDATE session.title` 且不改 `events`。
- [ ] 设置保存走 `replace_settings` 单事务，`active_*_id` 与 `user_default_*_id` 已校验回写，工作区连接与内存 Session 已补齐；新字段未泄漏 `api_key`。
- [ ] 每个 Session 仍用自己的 `workspace_path` 构建 Agent，未被全局 active workspace 覆盖。
- [ ] 平台命令工具策略未被破坏，POSIX 无 bash 的容器仍可降级。
- [ ] 评测模块未被破坏：运行仍串行、单例硬超时与 `auto_approve` 保留、变体 pin 恢复点按内容指纹回滚、`bench_run`/`bench_result` 新字段已同步老库补列（不变量 46）。
- [ ] `README.md` 的 API/事件/配置表与本文件的不变量描述同步更新。
- [ ] 没有引入原生插件体系（动态加载 / 扩展点 / 服务端执行插件代码）、`rpi-harness`、`rpi-runtime`、前端构建工具或无关依赖；前端插件仅走 `plugins.rs` 发现 + `plugins.js` 注册的 JS/CSS 包。
- [ ] **没有运行端到端/回归测试**；如重启过服务，告知用户需要新建会话再测。

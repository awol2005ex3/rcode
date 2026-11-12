# AGENTS.md — rcode 开发规范

本文件是**给后续 AI Agent / 开发者的工作约定**，优先级高于一般直觉和通用最佳实践。改动代码前先读 `README.md` 了解产品形态，再读本文件确认不变量；两者与代码冲突时，**以代码为准，并顺手修正文档**。

## 1. 协作约定（用户明确要求，必须遵守）

1. **用户自己测试**。助手不编写/运行端到端脚本、不做回归验证、不反复刷接口。交付前只需要保证 `cargo build` 通过（改了 `web/app.js` 可加一次 `node --check`），然后重启服务交给用户。用户反馈现象后按现象定位，不要先跑一遍复现。
2. **改 `web/` 必须重新编译 + 重启**。`api.rs` 用 `include_str!` 把三个静态文件编译进二进制，热更新不生效，直接改磁盘上的文件也不会被服务读到。
3. **本机产物路径**：全局 `~/.cargo/config.toml` 设了 `target-dir = "D:/cargo-target"`，可执行文件是 `D:/cargo-target/debug/rcode.exe`，**不在**项目 `target/`。别再去项目目录找 exe。
4. 服务默认 `127.0.0.1:7878`；会话数据在项目 `.rcode/sessions/<id>/`。重启会丢失内存中的待审批状态（历史审批卡片回放时会标记为失效），这是预期行为，不要为此设计内存恢复机制。
5. 后台任务里的长驻服务可能被宿主在轮次结束时回收，报 `exit 1` 且 stderr 为空时先查端口和进程再判断，不要当成崩溃去改代码。长时间测试建议用户自己在终端启动。

## 2. 产品边界

- 目标：用 rpi 库替代 dsh 的插件内核，做 Web 形态编码 Agent。**明确不做插件体系**，不要引入插件注册、扩展点、动态加载。
- 已交付的四大能力（会话回放、工具时间线、文件树与 diff、审批与取消）是验收基线，改动不得让其中任何一个失效。
- 依赖只用 `rpi-ai` / `rpi-agent` / `rpi-tools` 三个核心 crate：
  - 不要引入 `rpi-harness`（会话树/JSONL 面向 CLI，Web 场景过重）；
  - 不要依赖 `rpi-runtime::builtin_catalog()`（`pub(crate)`，外部不可用）。
- 前端保持零构建：原生 JS + CSS，不引入框架、打包器、CDN、npm 依赖。

## 3. 分层与模块职责

```
浏览器 (web/app.js)  --SSE/REST-->  api.rs
                                      |
             +------------------------+------------------------+
             |                        |                        |
         session.rs              workspace.rs              store.rs
       (Agent 生命周期)         (文件树/diff)          (.rcode 落盘)
             |                                             ^
        events.rs (EventBus / ApprovalBroker / ToolTimings) |
             |                                             |
        tools.rs (GuardedTool + 平台命令工具) ---------------+
             |
        rpi-agent / rpi-ai / rpi-tools
```

| 文件 | 唯一职责 | 不要往里塞 |
| --- | --- | --- |
| `main.rs` | 读环境变量、装配 `AppState`、恢复历史会话、绑定端口 | 业务逻辑、路由 |
| `api.rs` | HTTP 路由、参数校验、`ApiError`、SSE 流编排、静态资源 | Agent 事件映射 |
| `protocol.rs` | 前后端共享的数据结构、默认配置、系统提示词 | IO |
| `store.rs` | `.rcode/` 下 config/meta/events/messages 的读写 | 事件编号、广播 |
| `events.rs` | 事件编号与广播、审批 broker、工具计时 | 业务语义 |
| `session.rs` | Agent 构建与缓存、`AgentEvent` → `WireEvent`、取消、上下文恢复 | 文件 IO 细节 |
| `tools.rs` | 工具组装、审批门、快照 diff、平台命令工具 | HTTP |
| `workspace.rs` | 路径安全、树、预览、diff 计算 | 会话状态 |
| `faux.rs` | 离线演示脚本 | 真实 provider 逻辑 |

## 4. 不可破坏的不变量

1. **事件日志 append-only**：`events.jsonl` 只追加，不重写、不删行、不重排。`EventBus::emit` 必须**先写盘成功再广播**，否则 SSE 重连会丢事件。`seq` 从 `store.last_seq()` 初始化、单调递增；前端靠 `seq > lastSeq` 去重。
2. **先订阅，再回放 / 再 prompt**：SSE 里 `bus.tx.subscribe()` 在遍历 `history_since` 之前；`session.rs` 里 `agent.subscribe()` 在 `prompt()` 之前。调换顺序会产生事件空洞。
3. **广播滞后要补齐**：`RecvError::Lagged` 时用 `history_since(last)` 重放，不能只丢一句日志。
4. **`AgentEvent` 不实现 `Serialize`**，一律经 `map_agent_event` 转成 `WireEvent`；不要把 rpi 内部类型直接塞进 payload 期望前端能解析。
5. **工具只能在 `AgentBuilder` 构建时注入**。改配置后通过 `Session::invalidate()` 丢弃缓存 Agent，下次 prompt 重建；不要试图给运行中的 Agent 换工具集。
6. **审批是异步竞态**：`approval_resolved` 事件可能**早于** `POST /approve` 的 HTTP 响应到达。前端禁止用 `card.innerHTML = ...` 全量替换审批卡片（会删掉 `.approval-actions`，按钮回调再写就抛 `Cannot set properties of null`）；只更新 head 文案、保留容器、用 `dataset.resolved` 做幂等。所有 `querySelector` 结果必须判空后用。
7. **回放期间的审批卡片是只读的**：`S.replaying = true` 直到收到 `replay_end`；`replay_end` 时把仍挂着的审批标为「审批已失效，请重新发起任务」，不要让用户点一个服务端早已不存在的 `request_id`。
8. **取消要干净**：`cancel()` = `agent.abort()` + 保存消息 + `cancel_requested = true` + `approvals.reject_all()` + `cancelled` 事件。`do_run` 在 `cancel_requested` 为真时停止转发尾部事件，避免中断后继续刷空转轮次；下一轮 `run_prompt` 必须把标志复位。
9. **`JoinHandle` 只能被 poll 一次**：`tokio::select!` 里已完成的任务若再 `timeout(handle).await` 会 panic `JoinHandle polled after completion`，导致 `save_messages` 和 `status idle` 静默不执行。用 `prompt_finished` 标志保护（当前实现已修，别改回去）。
10. **拒绝审批返回 `Ok(...)`，不是 `Err`**：`GuardedTool` 用 `AgentToolResult::text("工具 X 未执行：原因…")` 让模型知道被拒并自行调整，不要抛 `AgentError` 触发重试风暴。审批等待有 300 秒超时。
11. **API Key 不回显**：`GET /api/config` 只给 `ConfigView`（`api_key_set` + 掩码）；`PUT` 时 `""` 表示保持、`"-"` 表示清除。任何新增接口都不要把 `AppConfig` 整个 `Json(...)` 出去。
12. **路径安全**：Web 文件 API 一律走 `workspace::safe_join`（拒绝绝对路径、`..`、越界）。Windows `canonicalize()` 会返回 `\\?\` 前缀，`main.rs` 已做回落，别在 UI 里直接显示 verbatim 路径。
13. **上下文恢复与界面回放是两套数据**：`messages.json`（`Vec<AgentMessage>`）喂给 `AgentBuilder::messages`，`events.jsonl` 供前端重建。不要合并、不要从事件日志反推上下文。
14. **删除会话的顺序不可调换**：`DELETE /api/sessions/{id}` 必须 `cancel()`（中断运行中的 Agent）→ 等待 `running` 结束 → `bus.mark_deleted()` → `store.delete_session()`。否则后台任务收尾的 `save_messages` / `emit` 会把刚删掉的 `events.jsonl`、`messages.json` 和目录重新创建出来。`EventBus::emit`（含 `io_lock` 内的二次检查）与 `Session` 的 `invalidate` / `do_run` 收尾都要判断 `is_deleted()`。`Store::delete_session` 对 id 有 `[A-Za-z0-9_-]` 白名单校验，**不要去掉**——它阻止构造 id 逃出 `sessions_dir`。
15. **重命名只改 `meta.json`，不碰事件日志**：`Session::rename` 更新内存 title 并重写 meta；`list_sessions` 从磁盘读 meta，所以不要只改内存。首次 prompt 的自动命名只在 title 仍为「新会话」时触发，用户手动改名后不得被覆盖。

## 5. 平台命令工具（用户明确指定，不得改回 bash-only）

| 平台 | 首选 | 降级 | 实现 |
| --- | --- | --- | --- |
| Linux / macOS | `bash` (`/bin/bash` 等) | `/bin/sh`（精简容器） | `create_bash_tool` + `OsExecutionEnv::with_shell_path()` 显式指定 |
| Windows | `powershell` | `cmd`（无 PowerShell 的老系统） | `create_powershell_tool` / 自写 `CmdTool` (`cmd.exe /C`) |

- 起因：本机没有标准 Git for Windows，`bash.exe` 只存在于 WorkBuddy 的 PortableGit 里；rpi-tools 的 `windows_probe_bash()` 只查 `%ProgramFiles%\Git` 和 PATH，从普通终端启动就会报 `shell_unavailable: bash not found`。**不要重新引入对 `bash.exe` / Git Bash 的依赖**。
- `ShellKind::hint()` 会追加到系统提示词，告诉真实模型用哪个工具、哪种语法；`faux.rs` 的演示第 4 步用 `shell.tool_name()` / `demo_command()` 生成。新增平台分支要同时改这三处。
- 覆盖开关：`RCODE_SHELL=cmd|dos|powershell|pwsh`（Windows）、`RCODE_SHELL=sh|bash`（Linux）、`RCODE_SHELL_PATH`（POSIX 自定义路径）。
- 需要审批的工具名集合在 `tools.rs::needs_approval`：`bash` / `powershell` / `cmd` / `write` / `edit`。新增命令工具必须同步加入，否则会绕过人工确认。

## 6. 事件协议：新增一种事件要改哪些地方

`WireEvent = { seq: u64, ts: i64, type: string, payload: object }`。新增/修改事件类型时按清单逐项改，漏一项通常表现为「后端发了但界面没反应」：

1. `src/protocol.rs` — 若新增了数据结构或请求体，加类型；
2. 发射方（`session.rs::map_agent_event` / `tools.rs` / `api.rs`）— `bus.emit("kind", json!({...}))`；
3. `web/app.js` 的 `EVENT_KINDS` 数组 — SSE 是按 `addEventListener(kind)` 逐个注册的，**没列进来的事件浏览器收不到**；
4. `web/app.js` 的 `applyEvent` `switch` — 加渲染分支；
5. `web/style.css` — 新卡片/状态的样式；
6. `README.md` 的事件表 — 补一行；
7. 若事件代表运行态变化，确认 `setState` / `replay_end` 的状态恢复逻辑仍正确。

`replay_end` 是 SSE 流里现造的控制事件，**不落盘、不经过 EventBus**，payload 只有 `{"running": bool}`。别把它当成需要持久化的业务事件。

## 7. 扩展指南

- **加工具**：在 `tools.rs::build_tools` 里 `create_*_tool(&ctx, ...)` 加入 `raw`，`GuardedTool` 会自动包装；判断是否需要进 `needs_approval`；若会改文件，扩展 `GuardedTool::snapshot`（当前只识别 `write` / `edit` 且依赖 `params["path"]`）才能生成 diff；同步 `README.md` 与 `DEFAULT_SYSTEM_PROMPT` 的工具列表。
- **加 provider**：在 `session.rs::build_agent` 的 `(provider, model)` 分支里加；`provider` 必须能转成 `Arc<dyn Provider>`，模型用 `Model::new(...)` 并配好 `Api`；`protocol.rs` 的 `AppConfig.provider` 和设置页下拉同步加选项。注意 `make_stream_fn` 负责把 async `stream_simple` 桥接到同步 `StreamFn`（返回 consumer 立刻交回、spawn 任务推事件），换 provider 不要破坏这个桥。
- **加 REST 接口**：`api.rs::router` 注册路由，返回 `Result<Json<Value>, ApiError>`（错误统一 400 + `{"error":...}`）；文件相关一律走 `workspace_path()` + `safe_join`。
- **改会话管理**：重命名/删除涉及 `protocol.rs`（请求结构体）、`api.rs`（路由 + `rename_session` / `delete_session`）、`store.rs`（`delete_session` 的 id 校验与目录删除）、`events.rs`（deleted 标志）、`session.rs`（收尾抑制写盘）、`web/app.js`（`renderSessions` / `startRename` / `deleteSession`）、`style.css`（`.s-actions` / `.s-act` / `.s-edit`）。删除是破坏性操作，前端必须保留二次确认；行内重命名必须保持幂等（`settled` 标志）并阻止事件冒泡到选中会话。当前不做多标签页间的会话列表实时同步，其他标签需刷新。
- **加配置字段**：`AppConfig`（含 `Default`）、`ConfigPatch`、`ConfigView::from_config`、`api.rs::put_config`、`store.rs` 无需改（整份 JSON 存取）、设置页表单 + `web/app.js` 的保存逻辑，五处都要动。
- **改 `faux` 演示**：`demo_steps` 里每个 `FauxStep` 对应一次 `stream_simple` 调用（一次工具回合 = 一步），改动步数要确认最后一轮仍是文本回复，否则 Agent 可能不停调用工具；每次 prompt 前会 `script.set_responses(...)` 重置共享队列。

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
| 改了 `web/app.js` 页面没变化 | 忘记 `cargo build` + 重启 |
| 界面显示 `\\?\D:\...` | `canonicalize()` 的 verbatim 路径，用 `main.rs` 的回落逻辑 |
| 回放后出现还能点的「允许执行」 | `S.replaying` / `replay_end` 逻辑被破坏（见不变量 7） |
| 旧会话里仍显示历史报错 | 事件日志是 append-only 历史，重启不会抹掉；测试请新建会话 |
| 删除会话后目录/事件日志又出现 | 后台任务尾部写盘重建；按不变量 14 的顺序处理并置 `mark_deleted()` |
| 演示没生成 diff | `faux` 写入内容带时间戳，通常只在上一次内容完全相同时才不产生 diff（属正常） |
| `cargo add 多 crate --features pkg/feat` 报错 | 本机 cargo 1.99 上的已知行为，直接编辑 `Cargo.toml` 更省事 |

## 10. 改动检查清单

提交/交付前逐项确认：

- [ ] `cargo build` 通过、无新增警告；改过 JS 时 `node --check web/app.js` 通过。
- [ ] 事件日志仍 append-only、seq 单调、先写盘再广播；新增事件已同步 `EVENT_KINDS` 与 `applyEvent`。
- [ ] 审批门覆盖新增的敏感工具；审批卡片渲染仍然幂等、null-safe。
- [ ] 取消路径仍然 `abort` + `reject_all` + 抑制尾部事件 + 复位标志。
- [ ] 会话删除仍是「先中断 → `mark_deleted` → 删目录」，id 白名单未被绕过；重命名仍同步 `meta.json` 且不改事件日志。
- [ ] 配置变更后 `Session::invalidate()` 生效；新字段未泄漏 `api_key`。
- [ ] 平台命令工具策略未被破坏，POSIX 无 bash 的容器仍可降级。
- [ ] `README.md` 的 API/事件/配置表与本文件的不变量描述同步更新。
- [ ] 没有引入插件体系、`rpi-harness`、`rpi-runtime`、前端构建工具或无关依赖。
- [ ] **没有运行端到端/回归测试**；如重启过服务，告知用户需要新建会话再测。

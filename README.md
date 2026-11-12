# rcode

基于 [rpi / pi-rust](https://github.com/bigfish1913/pi-rust) 系列库构建的 **Web 形态编码 Agent**。

思路上对齐 DeepSeek Harness（dsh）的「可回放会话事件流 + Web 面板」，但**用 rpi 的 library-first 运行时直接组装内核，没有实现插件体系**。浏览器里可以看到 Agent 的每一步：消息、工具调用、审批、文件变更，刷新页面后从事件日志完整重建。

---

## 功能

| 能力 | 说明 |
| --- | --- |
| 会话与事件流回放 | 多会话，支持新建、重命名（列表 ✎ 或双击顶栏标题）、删除（列表 ✕，需二次确认）；每个会话一份 append-only `events.jsonl`；SSE 支持 `?since=<seq>` 增量回放，刷新页面从 seq 0 重建界面 |
| 工具调用时间线 | 右侧面板记录每次调用的参数、状态、耗时；消息流内是可展开的工具卡片（参数 + 输出） |
| 文件树与 diff | 工作区文件树、内容预览；`write` / `edit` 成功前后自动快照，生成结构化 unified diff |
| 权限确认与取消 | 敏感工具执行前在 Web 上询问批准；随时中断，中断会 `abort()` 并拒绝所有待审批调用 |
| 真实模型 / 离线演示 | `faux` 脚本化 provider 无需密钥即可跑通全流程；`openai` 兼容协议可接任意 OpenAI 兼容服务 |

界面是深色 IDE 风格单页应用：左侧会话列表、中间消息流、右侧面板含「时间线 / 变更 / 文件」三个标签页，另有设置面板。

## 技术栈

- **内核**：`rpi-ai` 0.22.1（`features = ["providers"]`，消息/流类型 + faux / OpenAI 兼容 provider）、`rpi-agent` 0.22.1（Agent 循环、事件、工具 trait、取消）、`rpi-tools` 0.22.1（read / write / edit / grep / find / ls / bash / powershell 及执行环境）。
- **服务端**：Rust edition 2024、axum 0.8、tokio、SSE（`tokio::sync::broadcast`）、`similar` 生成 diff、`walkdir` 遍历文件树。
- **前端**：纯 HTML / CSS / 原生 JS，通过 `include_str!` 编译进二进制，**无需 Node、无构建步骤、无 CDN 依赖**。

> 选型说明：未使用 `rpi-harness`（会话树/JSONL 接口面向 CLI，Web 场景过重），改为自建 append-only 事件日志 + `AgentBuilder::messages` 持久化 `Vec<AgentMessage>` 恢复上下文，反而更贴近 dsh 的回放语义。`rpi-runtime` 的模型目录是 `pub(crate)`，外部不可调用，故未纳入依赖。

## 快速开始

```bash
cargo build
cargo run
# 或：cargo build --release && ./target/release/rcode
```

打开 **http://127.0.0.1:7878**，默认 `faux` 离线演示模式，不需要任何 API Key。点左侧「＋」新建会话，输入任意一句话即可看到完整流程。

> 本机备注：全局 `~/.cargo/config.toml` 把 `target-dir` 指向 `D:/cargo-target`，所以产物实际是 `D:/cargo-target/debug/rcode.exe`，不在项目 `target/` 下。改过 `web/` 下任一文件后，必须重新 `cargo build` 并重启服务才会生效（静态资源是编译进二进制的）。

## 配置

在界面「设置」面板中可修改，配置持久化到 `<workspace>/.rcode/config.json`：

| 字段 | 默认值 | 说明 |
| --- | --- | --- |
| `provider` | `faux` | `faux`（离线脚本演示）或 `openai`（OpenAI 兼容协议） |
| `model_id` | `deepseek-chat` | 模型 ID |
| `base_url` | `https://api.deepseek.com/v1` | 任意 OpenAI 兼容服务的 base URL |
| `api_key` | 空 | 明文存本地 config.json，**不会回显到浏览器**，只返回掩码提示；提交 `-` 可清除、留空表示保持不变 |
| `workspace` | 启动时的当前目录 | Agent 工具的工作根目录，同时是文件树/diff 的根 |
| `system_prompt` | 内置默认提示词 | 会追加一行当前平台命令工具的语法提示 |
| `auto_approve` | `false` | 为 `true` 时跳过所有审批门 |

环境变量：

| 变量 | 作用 |
| --- | --- |
| `RCODE_ADDR` | 监听地址，默认 `127.0.0.1:7878` |
| `RCODE_WORKSPACE` | 工作区根目录，默认进程当前目录 |
| `OPENAI_API_KEY` | 首次启动时注入密钥（config 中为空才生效） |
| `OPENAI_BASE_URL` | 覆盖 base URL（provider 为 faux 或 base_url 为空时生效） |
| `OPENAI_MODEL` | 覆盖模型 ID（同时设置了 `OPENAI_API_KEY` 时才生效） |
| `RUST_LOG` | tracing 过滤，默认 `rcode=info,axum=warn` |
| `RCODE_SHELL` | 强制命令工具，见下节 |
| `RCODE_SHELL_PATH` | POSIX 下自定义 shell 绝对路径 |

### 命令工具的平台策略

Agent 看到的命令工具随宿主平台变化，不依赖 Git Bash：

- **Linux / macOS**：`bash`，优先 `/bin/bash`；探测不到（精简容器）自动降级 `/bin/sh`，并提示模型只用 POSIX sh 语法。通过 `OsExecutionEnv::with_shell_path()` 显式指定，绕开 rpi-tools 的 `which bash` 探测。
- **Windows**：`powershell`（rpi-tools 自带，走 `ShellOverride`）；检测不到 PowerShell 的老系统降级为自写 `cmd` 工具（`cmd.exe /C`，含超时、中断、隐藏控制台窗口）。

手动覆盖：`RCODE_SHELL=cmd|dos|powershell|pwsh`（Windows）、`RCODE_SHELL=sh|bash`（Linux）、`RCODE_SHELL_PATH=/path/to/shell`。

> 工具以宿主用户权限在工作区运行，**没有沙箱隔离**。不要把它直接暴露到公网或不可信输入。

## 数据与落盘

```
<workspace>/.rcode/
├── config.json                 # 配置（含明文 api_key，已被 .gitignore 排除）
└── sessions/<session-id>/
    ├── meta.json               # 会话元信息
    ├── events.jsonl            # append-only 事件日志，一行一个 WireEvent
    └── messages.json           # rpi AgentMessage 数组，用于恢复上下文
```

`events.jsonl` 是界面回放的唯一数据源；`messages.json` 只用于给 `AgentBuilder::messages` 恢复对话上下文，两者不要混用。界面里删除会话会移除整个 `<id>/` 目录（不可恢复）；想批量清空历史，停掉服务后删除 `.rcode/sessions/` 即可（保留 `config.json` 可保留配置）。

## HTTP API

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/`、`/app.js`、`/style.css` | 编译进二进制的静态资源 |
| GET | `/api/config` | 读取配置（脱敏） |
| PUT | `/api/config` | 局部更新配置；会让所有会话的 Agent 缓存失效 |
| GET | `/api/sessions` | 会话列表 |
| POST | `/api/sessions` | 新建会话，body 可选 `{"title":"..."}` |
| PUT | `/api/sessions/{id}` | 重命名 `{"title":"..."}`（trim 后 1–80 字），返回更新后的 SessionMeta |
| DELETE | `/api/sessions/{id}` | 删除整个会话目录（meta / 事件日志 / 上下文）；运行中会先中断并等待收尾 |
| GET | `/api/sessions/{id}/events?since=N` | SSE：先回放 seq > N 的历史，再推实时事件 |
| POST | `/api/sessions/{id}/prompt` | 发送任务 `{"text":"..."}`，异步执行 |
| POST | `/api/sessions/{id}/approve` | 审批 `{"request_id":"...","allow":true}`，返回 `{"ok":<是否命中待审批>}` |
| POST | `/api/sessions/{id}/cancel` | 中断当前运行 |
| GET | `/api/sessions/{id}/diffs` | 该会话的全部 diff 事件 |
| GET | `/api/workspace/tree?path=` | 文件树（最多 600 项、深度 3、忽略常见构建目录） |
| GET | `/api/workspace/file?path=` | 文件内容预览（上限 512 KiB，UTF-8） |

错误统一返回 `400 {"error":"..."}`。SSE 回放结束后会推一个**不落盘**的控制事件 `replay_end`，其 `payload.running` 告诉前端当前是否仍在运行；心跳 15 秒一次。

### 事件类型

所有落盘事件都是 `{ "seq": u64, "ts": i64, "type": string, "payload": object }`。`seq` 单调递增，前端用它去重。

| type | 来源 | 主要 payload |
| --- | --- | --- |
| `session_created` | api | `title`, `workspace` |
| `user_message` | session | `text`, `provider`, `model` |
| `status` | session | `state` (`running`/`idle`/`retry`), `text` |
| `agent_start` / `turn_start` / `turn_end` | AgentEvent | — / — / `pending` |
| `message_start` / `message_end` | AgentEvent | `kind`, `text`, `json` |
| `message_delta` / `thinking_delta` | AgentEvent | `delta`, `index` |
| `tool_start` | AgentEvent | `id`, `name`, `args` |
| `tool_update` | AgentEvent / GuardedTool | `id`, `partial` |
| `tool_end` | AgentEvent | `id`, `name`, `result`, `is_error`, `duration_ms` |
| `approval_request` | GuardedTool | `request_id`, `tool_call_id`, `tool_name`, `reason`, `args` |
| `approval_resolved` | GuardedTool | `request_id`, `tool_call_id`, `tool_name`, `allow`, `reason` |
| `diff` | GuardedTool | `tool_call_id`, `diff`（`path`/`before`/`after`/`lines`/`added`/`removed`） |
| `agent_end` | AgentEvent | `message_count` |
| `error` | session / AgentEvent | `message` |
| `cancelled` | session | `text` |

新增事件的完整改动清单见 [AGENTS.md](AGENTS.md)。

## 演示模式做了什么

`faux` 每次 prompt 会重置一个 5 步脚本，每一步对应一次 `stream_simple`：

1. `ls .` → 2. `read Cargo.toml` → 3. `write RCODE_NOTES.md`（触发审批 + diff）→ 4. 平台命令工具输出一行（触发审批）→ 5. 最终文本回复（含流式增量和代码块）。

它会真的读写工作区文件（`RCODE_NOTES.md`，已被 `.gitignore` 排除），所以能验证文件树、diff、审批、时间线的完整链路。切到 `openai` 后这些脚本不再生效，由真实模型决定调用哪些工具。

## 已知边界

- 只接了 OpenAI 兼容协议，未接 Anthropic 原生协议。
- 单进程、会话状态在内存中，无鉴权、无多用户隔离，默认只监听 loopback。
- 工具以宿主用户权限执行，无沙箱；Web 文件 API 做了路径穿越防护，但 Agent 工具本身使用 rpi-tools 自己的 `cwd`。
- `faux` 是确定性脚本，不是模型推理。
- 会话恢复靠 `messages.json`；跨版本升级若 `AgentMessage` 结构变化，旧的 `messages.json` 可能被安全忽略（读取失败会退化为空上下文）。

## 目录

```
src/
  main.rs       启动、配置装配、会话恢复、axum 绑定
  api.rs        REST + SSE 路由，静态资源
  protocol.rs   WireEvent / 配置 / 请求响应结构体
  store.rs      .rcode 目录读写、事件日志追加、消息持久化
  events.rs     EventBus、ApprovalBroker、ToolTimings
  session.rs    Agent 构建、事件映射、取消、上下文恢复
  tools.rs      GuardedTool、平台命令工具、审批门、diff 快照
  workspace.rs  路径安全、文件树、文件预览、diff 生成
  faux.rs       离线演示脚本
web/
  index.html / app.js / style.css
```

后续开发规范（不变量、扩展步骤、历史坑）见 [AGENTS.md](AGENTS.md)。

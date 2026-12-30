<div align="center">

# rcode

### Web 形态编码 Agent · Event-Sourced · Library-First

基于 [rpi / pi-rust](https://github.com/bigfish1913/pi-rust) 系列库直接组装内核，
对齐 DeepSeek Harness（dsh）的「可回放会话事件流 + Web 面板」——
浏览器里看得到 Agent 的每一步，刷新页面从事件日志完整重建。

`Rust 2024` · `axum 0.8` · `SQLite` · `SSE` · `零 Node / 零构建 / 零 CDN` · `Mermaid 原生渲染`

</div>

---

![截图1](docs/截图1.png)
![截图2](docs/截图2.png)
![截图3](docs/截图3.png)

> **导航**：[架构总览](#架构总览) · [功能](#功能) · [快速开始](#快速开始) · [配置](#配置) ·
> [上下文压缩](#上下文自动压缩compaction) · [基准评测](#基准评测) · [登录与权限](#登录与权限) ·
> [数据与存储](#数据与存储) · [HTTP API](#http-api) · [事件类型](#事件类型) · [已知边界](#已知边界)

---

## 架构总览

### 系统分层

```mermaid
flowchart TB
    subgraph Client["浏览器 · 纯原生 SPA，include_str! 编译进二进制"]
        UI["三栏 IDE 界面<br/>会话列表 / 消息流 / 右侧九标签"]
        Render["轨迹时间线 · 任务卡片 · 统计环图<br/>Markdown + Mermaid 懒加载 + 前端插件"]
    end

    subgraph Server["axum 服务 · 单进程，可选 Tauri 桌面窗口"]
        Gate["auth_gate 鉴权<br/>HMAC 签名 Cookie · owner 隔离"]
        API["REST + SSE 路由<br/>src/server/api.rs"]
        Bus["EventBus · ApprovalBroker · QuestionBroker<br/>SSE broadcast / ?since 增量回放"]
        Sess["Session 编排<br/>取消 · watchdog · 失败分类与重试 · 按模型限流"]
        ACP["ACP 接管<br/>外部 agent stdio 子进程 · session/update → acp_* 事件"]
        Agent["rpi-agent 循环 + GuardedTool<br/>审批门 · diff 快照 · 卸载钩子"]
        Caps["能力装配<br/>Skills · MCP · 子 Agent · 记忆 · 内置工具"]
        Comp["上下文压缩<br/>mask_summary / tiered 双模式"]
    end

    subgraph Storage["持久化 · SQLite 双库"]
        Global["&lt;用户目录&gt;/.rcode/config.sqlite<br/>models · workspaces · roles · config · memory · 能力版本"]
        Ws["&lt;工作区&gt;/.rcode/workspace.sqlite<br/>session · events · messages · memory · blobs · 折叠块 · bench"]
    end

    subgraph World["外部世界"]
        LLM["OpenAI 兼容端点 / faux 离线演示"]
        FS["工作区文件系统 + Git"]
        MCP["MCP Server<br/>stdio / Streamable HTTP"]
        ACPx["外部 ACP Agent<br/>Claude Code / Gemini CLI …（stdio JSON-RPC）"]
        Net["免密钥联网搜索<br/>Bing · DDG · SearXNG"]
    end

    UI -->|"HTTP / SSE"| Gate
    Gate --> API
    API --> Sess
    Sess --> Agent
    Sess --> Comp
    Sess --> ACP
    ACP --> ACPx
    ACP <--> Bus
    ACP <--> FS
    Agent --> Caps
    Agent --> Bus
    API <--> Bus
    API <--> Global
    API <--> Ws
    Sess <--> Ws
    Comp <--> Ws
    Bus -->|"SSE ?since=seq"| UI
    Render --- UI
    Agent --> FS
    Agent --> LLM
    Caps --> MCP
    Caps --> Net
```

### 事件流与回放

`events` 表是界面回放的**唯一数据源**（append-only，`seq` 单调递增）；`messages` 表保存 `Vec<AgentMessage>` 用于恢复模型上下文。两条流各司其职：

```mermaid
sequenceDiagram
    autonumber
    participant B as 浏览器
    participant A as axum API
    participant E as events 表
    participant S as Session / Agent
    participant P as 模型 Provider

    B->>A: GET /api/sessions/{id}/events?since=0
    A->>E: 按 seq 顺序读取历史
    E-->>B: 回放 WireEvent 序列
    A-->>B: replay_end { running }
    B->>B: 重建消息流 / 时间线 / 任务 / 文件变更

    B->>A: POST /api/sessions/{id}/prompt
    A->>S: 异步启动 do_run
    S->>P: stream_simple（连接超时 · 过载重试 · 按模型限流）
    P-->>S: 流式增量 + 工具调用
    S->>E: user_message / message_delta / tool_start ...
    E-->>B: SSE 实时推送
    opt 敏感工具需要批准
        S->>B: approval_request
        B->>A: POST /approve { allow }
        A-->>S: 放行 / 拒绝
    end
    S->>E: tool_end / diff / agent_end
    E-->>B: SSE 实时推送
    S->>S: 增量写回 messages 表
```

### 一次提问的完整生命周期

```mermaid
flowchart LR
    Q["用户提问"] --> R["记忆自动召回<br/>memory_recalled"]
    R --> C{"上下文超限?"}
    C -->|"是"| CP["mask_summary 四层<br/>或 tiered 节拍折叠"]
    C -->|"否"| B
    CP --> B["build_agent<br/>角色提示词 · 技能清单 · 工具 · MCP"]
    B --> L["频率闸门 + 首事件 watchdog"]
    L --> P["模型流式输出"]
    P --> T{"工具调用?"}
    T -->|"是"| G["GuardedTool 审批门"]
    G --> D["执行 + diff 快照<br/>大输出到达即卸载"]
    D --> P
    T -->|"否"| E["agent_end + 消息落库"]
    E --> SM["后台静默记忆总结"]
```

### 模块速查

| 层 | 目录 | 职责 |
| --- | --- | --- |
| 入口 | `src/main.rs`、`src/desktop.rs` | 配置装配、会话恢复、axum 绑定 / Tauri 桌面壳 |
| 服务 | `src/server/` | REST + SSE、鉴权与 CAS/LDAP/OAuth2、前端插件发现 |
| Agent | `src/agent/` | 会话编排、压缩、卸载、工具、能力、记忆、MCP、子 Agent、会话全文检索、ACP 接管 |
| 存储 | `src/storage/` | WireEvent 协议、两个 SQLite 库、EventBus 与审批/提问 Broker |
| 周边 | `src/bench/`、`src/context_stats/`、`src/workspace/`、`src/export/`、`src/sandbox/` | 评测、统计、文件树与 Git、会话导出、Linux Landlock 沙箱 |

---

## 功能

```mermaid
mindmap
  root((rcode))
    会话与回放
      事件流 SSE
      会话全文搜索
      分支 fork
      导出 Markdown
    Agent 内核
      工具调用时间线
      审批与中断
      任务清单
      向用户提问
      ACP 接管
      语音输入
    上下文工程
      mask_summary 四层
      tiered 分层折叠
      统计面板
      记忆系统
    能力扩展
      Skills
      MCP
      子 Agent
      前端插件
    工程与运维
      文件树与 diff
      工作区搜索
      Git 面板
      基准评测
      登录与权限
      Docker 部署
```

| 能力 | 说明 |
| --- | --- |
| 会话与事件流回放 | 多会话，支持新建、重命名（列表 ✎ 或双击顶栏标题）、删除（列表 ✕，需二次确认）；每个会话一条 append-only 的 `events` 表事件流；SSE 支持 `?since=<seq>` 增量回放，刷新页面从 seq 0 重建界面 |
| 工具调用时间线 | 右侧「时间线」标签渲染**轨迹**（trajectory trace）：用户 / 助手 / 思考 / 工具 / 上下文五类事件按序成行，顶部密度条 + 图例一览本轮全过程，行可展开看时间与内容，流式更新时就地刷新该行（不整表重绘）；每条工具调用带模型填写的一句 `reason`（用途说明，仅界面展示，执行前被剥离），助手与思考行标注**实际生成模型**；`S.tools` 仍单独保留喂工具计数徽标 |
| 文件树与 diff | 工作区文件树、内容预览；`write` / `edit` 成功前后自动快照（相对 / 绝对路径均可，工作区外文件以绝对路径标注），生成结构化 unified diff |
| 权限确认与取消 | 敏感工具执行前在 Web 上询问批准；随时中断，中断会 `abort()` 并拒绝所有待审批调用 |
| 任务清单 | 模型用内置 `todo_write` 维护三态（pending / in_progress / completed）任务清单，消息流里实时渲染进度卡片，右侧「任务」标签同步显示同一份清单（含进度徽标）；整表替换、每轮用户消息重置，回放时按事件还原到最新状态 |
| 向用户提问 | 模型用内置 `ask_user_question` 在半途提出结构化问题（单选 / 多选 / 自由文本），Web 上以选项卡片作答，答案作为 tool result 回灌给模型继续；中断 / 超时 / 回放均有兜底 |
| 工作区文件管理 | 「文件」标签与文件树行内操作：上传（大文件自动 2 MiB 分片，先落临时文件、完成后原子改名入位）、下载（≤512 KiB，文件名 RFC 5987 编码）、新建文件夹（含缺失父目录）、删除（目录递归，前端二次确认）；全部经 `safe_join` 路径安全检查 |
| 工作区文件搜索 | 「文件」标签的 🔍 打开搜索框，一次性遍历整棵工作区树（`GET /api/workspace/search`）：`mode=name`（默认）按路径 / 文件名匹配，`mode=content` 再 grep UTF-8 文本文件内容；命中按路径排序、最多 600 条，行尾「名」/「文」标注匹配来源，点击用同一预览面板打开并高亮命中词；每次点 🔍 在「文件名 / 文件内容」之间交替，回车执行、Esc 退出，搜索期间隐藏文件树 |
| 上下文统计 | 右侧「统计」标签展示当前会话的上下文窗口占用（真实 provider 用量 + 估算）、消息构成环图、逐请求用量趋势柱状图、工具结果 token 排行与压缩历史；`tiered` 模式另有原始 transcript / 已卸载结果 / T1·T2·T3 折叠块卡片；数据按需计算，无额外存储 |
| 上下文压缩（双模式） | 默认 `mask_summary`：到阈值后按「观察掩码 → 摘要检查点 → 硬截断 → handoff」四层兜底；可选 `tiered`（分层折叠）：大工具输出**到达即卸载**成指针（`context_retrieve` 可取回）、按用量增长节拍把早期段落折成 T1 摘要块并逐级蒸馏 T2/T3、折叠区间用 `mNNNNN` ref 保持可回溯，首条用户消息钉住、视图永不结束在摘要上 |
| 真实模型 / 离线演示 | `faux` 脚本化 provider 无需密钥即可跑通全流程；`openai` 兼容协议可接任意 OpenAI 兼容服务 |
| 多模型 / 多工作区 | 模型和工作区都可在设置里配置多条并随时切换；会话按工作区分组展示 |
| 技能（Skills） | 发现 `<工作区>/.agents/skills` 与 `<用户目录>/.agents/skills` 下的 `SKILL.md`；系统提示词只放名称与描述清单，模型用只读 `load_skill` 工具按需取回正文 |
| ACP 接管 | rcode 作为 ACP v1 **client** 启动外部 agent（stdio JSON-RPC，命令 / 参数 / 环境变量 / 模型 / 思考程度可按多套 profile 配置），把它的 `session/update` 帧翻译成带 `acp_` 前缀的事件写进**原会话**时间线；外部 agent 反弹回来的 `session/request_permission` / `fs/read_text_file` / `fs/write_text_file` 走 rcode 既有审批门与工作区路径校验；结束后把结论写进 `messages`，原会话模型下一轮接着干。顶栏「ACP 接管」按钮 + profile 下拉，当前实现是**单向接管**（跑完一轮把结果交回原会话） |
| 子 Agent 委派 | 模型用内置 `subagent` 工具把独立子任务交给子 agent：子 agent 用**全新上下文**、跑在**独立会话**里（可在会话列表打开、回放、导出），父会话只收到一张摘要卡片；同一轮里多个互不依赖的委派**并发执行**；子 agent 的敏感操作（写文件 / 执行命令）仍在**父会话**里等用户批准。类型来自内置「通用研究员」与 `.agents/subagents/*.md`（frontmatter 指定 `name` / `description` / `model` / `tools`，正文即系统提示词） |
| MCP 工具 | 读取两处 `.agents/mcp.json`，连接 stdio / Streamable HTTP server，把 `tools/list` 的每个工具映射成带 `mcp_` 前缀、走审批门的 Agent 工具 |
| 免密钥联网搜索 | 内置 `web_search` / `web_fetch`，参考 `dsh-free-search` 的免 key 引擎（Bing HTML、DuckDuckGo HTML/Lite、SearXNG 公共实例），无需任何 API key；`engine=auto` 按兜底链自动切换，搜索只返回候选，抓取单页可读正文并带 SSRF 防护 |
| 消息渲染 | 助手消息支持 Markdown 渲染（标题 / 列表 / 表格 / 引用 / 代码块 / 任务列表 / 链接 / 图片 / 分隔线，默认转义防 XSS）；推理过程在消息流中以可折叠的「思考过程」块实时输出（纯文本，不按 Markdown 解析），完成后自动收起；` ```mermaid ` 代码块通过内嵌的官方 Mermaid 库（本地、按需懒加载、无运行时 CDN）渲染成图表；表格带「导出 Excel」按钮（零依赖生成 `.xlsx`，表头样式 / 列宽 / 数值识别） |
| 会话导出 | 顶栏「导出」按钮把当前会话下载为 Markdown 文件：用户消息引用块、最终回复正文，中间的助手说明与工具调用/结果折叠进 `<details>`；数据来自 `messages` 表（Agent 的真实上下文），运行中会话导出已提交的部分 |
| 会话全文搜索 | 左侧栏 🔍 搜索会话历史（`GET /api/search/sessions` / `GET /api/sessions/{id}/search`）：索引是 append-only `events` 的**增量派生物**（trigram + CJK bigram 折叠文的 FTS5），覆盖标题 / 用户提问 / 助手回复 / 思考 / 工具调用与结果；本会话与其他会话两组命中、服务端返回片段高亮、点击跳到对应 `data-seq` 节点；模型侧另有 `session_search` 工具在本工作区历史里找线索。索引随时可整体重建，删除 / 重命名会话同步清理标题 |
| 文件拖拽引用 | 把操作系统里的文件拖进输入框（或从文件树拖文件行）会插入 `@路径` 引用：工作区内的文件用工作区相对路径，工作区外的用本地绝对路径 |
| 语音输入（端侧） | 输入框麦克风按钮：端侧 tinyasr（WASM + 中文模型，跑在 Web Worker + AudioWorklet）把语音识别成文字插入输入框；WASM 与模型**不编进二进制**，运行时从 `RCODE_TINYASR_DIR` / `<rcode>/web/tinyasr` / `<rcode>/../tinyasr` 读取，首次使用下载模型；浏览器需支持 `getUserMedia` / AudioWorklet / WASM |
| 登录与权限（可选） | 开关式登录：关闭时与旧版完全一致（所有人即管理员）；开启后**必须设置 admin 账号密码**。普通用户走 CAS 单点登录，管理员用**单独的密码入口**（登录页 `?admin=1` 只显示密码表单，不跳 CAS）。管理员才可看设置界面；普通用户工作区锁定在 `<临时目录>/<用户名>/workspace`。**每个用户（含 admin）只能看到自己创建的会话**，按 `session_owner` 过滤 |
| Git 面板 | 「变更」标签内直接做日常 git 操作：暂存 / 提交（含 AI 起草提交信息）/ push / pull（`--ff-only`）/ fetch / 切分支 / stash，丢弃文件改动需二次确认；**最近提交可点击展开**该提交的文件级明细（状态字母、每个文件的增删行数、二进制标记，只读 `/api/git/show`）；**多 remote 仓库 push 时弹层多选要推送的 remote**（逐个推送、单个失败不影响其他，无上游则逐 remote `--set-upstream`）；不提供 force push、不改写已推送历史、不写 git config |
| 记忆系统 | 内置 `memory_save` / `memory_search` / `memory_delete` 三个工具，模型主动沉淀可复用经验与坑；分 **global**（`~/.rcode/config.sqlite`）与 **workspace**（工作区库）两个作用域，带过期时间与命中计数；检索优先走向量语义（可配 OpenAI 兼容 `/embeddings` 后端，按模型 id + 维度隔离），不可用时自动退化为关键词打分；每轮提问前自动召回相关记忆注入上下文，运行结束后后台再跑一次静默总结尝试落库；`memory_saved` / `memory_recalled` / `memory_deleted` 事件在时间线可见；「记忆」标签里每条**工作区**记忆带「↑ 推送全局」按钮（`POST /api/memory/promote`）：复制进全局库并生成新 id，同 title + content 已存在时不重复插入（返回 `created:false`） |
| 会话分支（fork） | 在某一轮回答下方点「从此分支」从该轮结尾派生新会话：复制截至该 `agent_end` 的 `messages`（并按最近一次 `compaction` 事件截断），事件流重新开始，源会话不受影响；锚点必须是已完成轮次，运行中的半截转录不会被复制 |
| 基准评测 | 右侧「评测」标签：上传 `.xlsx` 数据集（首个工作表，表头需含「提示词」，可选「名称 / 期望 / 判分 / 备注」，中英文表头均可，未知列忽略；可下载空白模板）。运行时为**每个用例新建独立会话**（干净上下文），自动批准工具调用，跑完后按判分方式自动打分：`contains`（包含）/ `regex`（正则）/ `exact`（精确）/ `manual`（人工，界面上一键判过/不过并留备注）。单用例硬超时 15 分钟。可一次勾选多个模型（每个模型一条独立运行），也可选一项带版本历史的技能 / MCP，勾选多个版本 → 每个版本各跑一次（version pin 基于能力版本库，跑前应用、跑完按内容指纹恢复）。运行快照模型 / 角色 / 能力配置，结果页展示逐用例答案、tokens、耗时、轮次与工具调用数；勾选多条运行可页内对比（通过率 / tokens / 耗时 / 能力版本差异表），单次运行与多运行对比都可导出带样式的 `.xlsx` 报告；数据集本身也可导出 xlsx，编辑后可重新上传 |
| 前端插件 | `<用户目录>/.rcode/plugins/<name>/plugin.yaml`（或 `--plugins-dir`）声明 `name` / `type: tool-call-render` / `tools` / `src`，浏览器按需拉取 JS/CSS 重新渲染对应工具调用的输出；**纯数据驱动，不向 Rust 进程加载任何代码** |
| Linux shell 沙箱 | Linux 上用 Landlock 把命令工具的子进程（及其所有后代）限制在会话工作区内：工作区全权限、系统目录只读可执行、其余默认拒绝；通过自身 `__rcode_sandbox_exec` 隐藏子命令自重启后 `exec` 真实 shell（避免在多线程进程里 `pre_exec` 死锁）；`RCODE_SANDBOX` 控制开关。**Windows / macOS 没有这层隔离** |
| 桌面模式（可选） | `cargo build --features desktop` 用 Tauri v2 起一个原生窗口，内嵌同一个 axum 服务（随机 localhost 端口）；默认的 web-only 构建完全跳过 |

界面是 IDE 风格单页应用，提供**深色 / 浅色两套主题**（顶栏 ☀/☾ 按钮切换，选择存浏览器 localStorage，首屏由 index.html 内联脚本提前应用避免闪烁）：左侧会话列表、中间消息流、右侧面板含「文件 / 时间线 / 变更 / 任务 / Git / 统计 / 能力 / 记忆 / 评测」九个标签页，另有设置面板（按「模型 / 工作区 / 角色 / MCP / 技能 / 授权 / 登录 / 其他」八个标签页分组，后五项仅管理员可见）。

## 技术栈

- **内核**：`rpi-ai` 1.5.0（`features = ["providers"]`，消息/流类型 + faux / OpenAI 兼容 provider）、`rpi-agent` 1.5.0（Agent 循环、事件、工具 trait、取消）、`rpi-tools` 1.5.0（read / write / edit / bash / powershell 及执行环境）。**rpi-tools 1.5.0 删掉了独立的 `grep` / `find` / `ls` 工具**，rcode 在 `src/agent/lookup_tools.rs` 里自带一份（从 0.22.1 移植、只读、走 `FileSystem` trait），`edit` 也换成了自写的 `src/agent/edit_tool.rs`（支持行区间替换、`expectedOccurrences`、更详细的失败诊断）。
- **服务端**：Rust edition 2024、axum 0.8、tokio、SSE（`tokio::sync::broadcast`）、`rusqlite` 0.42（bundled，自带 SQLite，无需系统库）、`dirs` 定位用户目录、`similar` 生成 diff、`walkdir` 遍历文件树、`uuid`（v4，分片上传会话 ID）；登录用 `hmac` + `sha2` 做票据签名与密码哈希、`subtle` 常量时间比较、`hex` / `base64` 编解码、`reqwest`（rustls）请求 CAS `/validate`、LDAP bind、OAuth2 token/userinfo 与记忆向量 `/embeddings`；`regex` / `globset` / `schemars` 供自带的 lookup 工具与工具 schema 使用；`encoding_rs` + `codepage` 解码 Windows 控制台输出（PowerShell 5.1 / cmd.exe 重定向管道走系统 OEM 代码页，中文 Windows 是 GBK）；Linux 额外用 `landlock` 做 shell 沙箱；`chrono` / `evalexpr` 是内置小工具；`htmd` 0.8.1 把 `web_fetch` 的 HTML 转成 Markdown（Turndown 的 Rust 等价实现）。
- **前端**：纯 HTML / CSS / 原生 JS，通过 `include_str!` 编译进二进制，**无需 Node、无构建步骤、无 CDN 依赖**。JS 按职责拆成 `web/core/`（`core.js` 状态与工具、`login.js`、`voice.js` 端侧语音输入、`app.js` 入口、`style.css`）、`web/render/`（`markdown.js`、`transcript.js`）、`web/feature/`（`panels.js` 检查器外壳、`panels/` 下的时间线/文件/能力/统计/Git/评测分片、`sessions.js`、`search.js` 会话全文搜索、`settings.js` 与 `settings/` 下的列表/登录/能力/版本分片、`layout.js`、`plugins.js`）与 `web/tinyasr/worker.js`（tinyasr WASM 识别 Worker，WASM/模型运行时外部读取、不参与 hash），由 index.html 按依赖顺序以 `<script>` 依次加载，共享全局作用域；除 `vendor/mermaid.min.js` 与 `/tinyasr/*` 外部资源外，`web/` 下的 JS/CSS/HTML 一起参与内容 hash 版本号。三栏分隔条支持拖动调宽、双击折叠，宽度与折叠状态存 localStorage。
- **技能 / MCP**：没有引入新依赖。`.agents` 发现用标准库 + `walkdir`，MCP 客户端是基于现有 `tokio` / `reqwest` / `serde_json` 的精简 JSON-RPC 实现。

> 选型说明：未使用 `rpi-harness`（会话树/JSONL 接口面向 CLI，Web 场景过重），改为自建 append-only `events` 表 + `messages` 表持久化 `Vec<AgentMessage>` 恢复上下文，反而更贴近 dsh 的回放语义。`rpi-runtime` 的模型目录是 `pub(crate)`，外部不可调用，故未纳入依赖。

## 快速开始

> 三步上手：**构建** → **启动** → 打开 `http://localhost:7878`，点左侧「＋」新建会话并输入任意一句话。
> 默认 `faux` 离线演示模式，无需任何 API Key，即可跑通工具调用、审批、diff 与回放全链路。

```bash
cargo build
cargo run
# 或：cargo build --release && ./target/release/rcode
```

打开 **http://localhost:7878**，默认 `faux` 离线演示模式，不需要任何 API Key。点左侧「＋」新建会话，输入任意一句话即可看到完整流程。

### 交叉编译

```bash
cargo install cargo-zigbuild
cargo zigbuild --target x86_64-unknown-linux-gnu.2.17 --release
```

### Docker

`docker/` 提供两阶段镜像与 compose 编排。运行阶段基于 `node:22-bookworm-slim`，自带 `node` / `npm` / `npx` 供 `.agents/mcp.json` 里的 stdio MCP server 使用：

```bash
bash docker/build.sh                        # Windows：docker\build.bat
docker run --rm -p 7878:7878 -v rcode-data:/data -v "$PWD":/workspace rcode:latest
docker compose -f docker/compose.yml up -d  # 或用编排
```

- **镜像**：`rust:1-bookworm` 编 release 二进制（`web/` 必须在构建上下文里——前端靠 `include_str!` 编进二进制），运行阶段装 `bash` / `git` / `curl`，以非 root（uid 10001）运行，`HEALTHCHECK` 每 30 秒 GET `/`。
- **目录与端口**：`RCODE_HOME=/data` 让全局库落在 `/data/config.sqlite`（容器内不走 `~/.rcode`），`/workspace` 是工作区卷，监听 `0.0.0.0:7878`；compose 默认把仓库根目录挂成工作区（`RCODE_WORKSPACE` 可换成绝对路径）、透传 `RCODE_SANDBOX`，需要宿主的全局 `.agents` 时取消注释那行只读挂载。
- **构建上下文**：`.dockerignore` 只放行 `Cargo.toml` / `Cargo.lock` / `build.rs` / `src` / `web`，避免把 `.agents/mcp.json`（含 token）与 `.rcode/workspace.sqlite` 打进镜像。

> 本机备注：全局 `~/.cargo/config.toml` 把 `target-dir` 指向 `D:/cargo-target`，所以产物实际是 `D:/cargo-target/debug/rcode.exe`，不在项目 `target/` 下。改过 `web/` 下任一文件后，必须重新 `cargo build` 并重启服务才会生效（静态资源是编译进二进制的）。服务端对所有响应（含 REST 与 SSE）返回 `Cache-Control: no-store`，并给所有 Web 资源 URL 加上按文件内容生成的版本参数（`asset_version()` 的 FNV hash，新增 JS 文件必须同步纳入），避免浏览器复用旧版页面；从更早版本升级时请 `Ctrl+F5` 强刷一次。

## 配置

配置全部放在 **SQLite**，界面「设置」面板以列表形式管理，不再有单组写死的字段：

| 库 | 表 | 内容 |
| --- | --- | --- |
| `<操作系统用户目录>/.rcode/config.sqlite` | `models` | 多个模型配置：名称、provider（`faux` / `openai`）、模型 ID、Base URL、API Key、是否启用、`supports_vision`（多模态）、`reasoning`（推理模型：开启后 `reasoning_content` 走「思考过程」卡片，不混进回答）、`min_interval_ms` / `rpm_per_min`（调用频率限制：两次请求最小间隔毫秒 / 每分钟最多请求数，`0` = 不限）、排序；克隆出的副本记录 `api_key_from`（源模型 id），服务端按需解密源模型的 key，密钥本身不在前端表单里回显 |
| 同上 | `workspaces` | 多个工作区：名称、绝对路径、创建/最近使用时间 |
| 同上 | `roles` | 多个系统提示词角色：名称、`prompt` 提示词、`description` Markdown 描述、是否内置、排序 |
| 同上 | `config` | 其他零碎配置 KV：`active_model_id`、`active_workspace_id`、`active_role_id`、`system_prompt`（角色提示词的兼容镜像）、`user_default_model_id` / `user_default_role_id`（管理员给普通用户指定的模型与角色）、`auto_approve`、`connect_timeout_secs`、`stream_idle_timeout_secs`、`retry_max_attempts`、`retry_interval_secs`、`max_tokens`（单次输出预算，默认 8192，256–200000）、`proxy_url`、`https_proxy`、`compaction_enabled`、`compaction_mode`（`mask_summary` / `tiered`，默认前者）、`compaction_threshold_ratio`、`compaction_retain_ratio`、`ccr_enabled`、`ccr_min_tool_tokens`（默认 4000）、`ccr_inline_tokens`（默认 4000）、`compact_nudge_min_usage`（默认 0.45）、`compact_nudge_growth_tokens`（默认 50000，实际按 20K–50K 夹取）、`compact_emergency_usage`（默认 0.75）、`compact_preserve_recent_messages`（默认 3）、`compact_preserve_recent_tokens`（默认 5000）、`compact_promotion_threshold`（默认 5）、`compact_min_old_gen_blocks`（默认 2）、`memory_enabled`（记忆工具与自动召回，默认开）、`embedding_config`（记忆语义检索的 JSON：总开关 / 当前模型 / 模型列表）、`acp_enabled`（ACP 接管总开关，默认关）、`acp_command` / `acp_args` / `acp_timeout_secs`（当前 profile 的启动命令、参数、单轮超时，旧版兼容镜像）、`acp_config`（多 profile JSON：启用开关 / 当前 agent / 各 agent 的命令、参数、模型、可选模型、思考程度、环境变量、ACP 模式、超时）、`site_title`（顶栏/浏览器标签页标题）、`site_icon`（favicon 图片 data URL 或字符字母）；登录相关 `auth_enabled`、`auth_admin_user`、`auth_admin_salt`、`auth_admin_hash`、`auth_secret`、`auth_user_mode`（`cas` / `ldap` / `oauth2` 三选一）、`auth_session_ttl_secs`、`cas_server_url`、`cas_login_path`、`cas_validate_path`、`cas_logout_path`、`cas_service_path`、`cas_srcsys`、`cas_tls_reject`；LDAP 相关 `ldap_server_url`、`ldap_bind_dn_template`、`ldap_use_starttls`、`ldap_tls_reject`、`ldap_timeout_secs`；OAuth2 相关 `oauth2_client_id`、`oauth2_client_secret`、`oauth2_authorize_url`、`oauth2_token_url`、`oauth2_userinfo_url`、`oauth2_userinfo_username_field`（默认 `preferred_username`）、`oauth2_scope`、`oauth2_tls_reject`、`oauth2_timeout_secs` |
| 同上 | `session_owner` | 会话归属：`session_id` → `owner`（用户名），用于「只看自己的会话」；会话删除时可能残留孤儿行，不生效 |
| 同上 | `memory` | 全局作用域记忆（另有工作区库里的同名表）：`id, scope, kind, title, content, keywords, session_id, created_at, expires_at, hits, embedding, embedding_model, embedding_dim` |
| 同上 | `mcp` / `mcp_versions` / `mcp_version_config` / `skills` / `skill_versions` / `skill_version_body` / `user_capability` | 管理员托管的 MCP / 技能登记（带版本）与按用户授权（`username, kind, cap_id, allowed`） |
| `<工作区>/.rcode/workspace.sqlite` | `session` | 会话元信息（含所属 `workspace_id`） |
| 同上 | `events` | 一行一条 WireEvent，主键 `(session_id, seq)` |
| 同上 | `messages` | 一行一条 `AgentMessage`，按 `idx` 排序，用于恢复上下文 |
| 同上 | `memory` | 工作区作用域记忆，列与全局 `memory` 表相同 |
| 同上 | `handoff` | 压缩兜底写下的交接记录：`id, session_id, reason, content`（Markdown 交接文档）, `files`（JSON 数组）, `before_tokens, created_at, consumed_at`；新建表，老库打开时自动补 |
| 同上 | `message_blob` / `compaction_block` / `compaction_ref` | `tiered` 模式的三张表：卸载的工具原文（`blob_ref, session_id, tool_call_id, tool_name, kind, tokens, body, file_path, position, created_at`；≥64K tokens 只存文件路径）、折叠块（`block_id, tier, summary, start_idx, end_idx, covers, before/after_tokens, generation, survived, active`）与跨轮消息 ref（`session_id, idx, ref`）；建表 `IF NOT EXISTS`，删会话时随事务一并删除 |
| 同上 | `bench_dataset` / `bench_case` | 评测数据集与用例：`bench_dataset`（`id, name, source_file, created_at`）；`bench_case`（`dataset_id, seq, name, prompt, expected, judge` ∈ contains/regex/exact/manual, `note`） |
| 同上 | `bench_run` / `bench_result` | 评测运行与逐用例结果：`bench_run`（`status` ∈ running/done/error, `config_json`（模型/角色快照）, `capabilities_json`（技能/MCP 版本快照）, `variant_json`（版本 pin 与恢复点，老库自动补列）, `total/done/passed/failed`, `error`）；`bench_result`（主键 `(run_id, case_id)`，`session_id, answer, judge, passed`（NULL=待人工）, `detail, manual_note, duration_ms` + provider 用量 `input/output/cache_read/total_tokens, turns, tool_calls, usage_reported`，老库自动补列） |
| 同上 | `mcp` / `mcp_versions` / `mcp_version_config` / `skills` / `skill_versions` / `skill_version_body` | 工作区级能力库（带版本），见「工作区 MCP / 技能」一节 |

设置面板可新增 / 编辑 / 删除模型、工作区和角色，用「设为当前」切换生效项，改动一次性提交（`PUT /api/settings`）。**模型**与**角色**都可以在顶栏下拉快速切换（仅管理员）：模型下拉列出全部模型配置（显示 `provider · 模型 ID`，悬停可看名称），角色下拉切换当前角色（即系统提示词的预设人格：编码助手 / 架构设计 / 代码审查 / 测试工程师 / 调试排障 / 技术文档）；内置角色可在「恢复内置角色」按钮一键还原（自定义角色保留）。**普通用户**的模型/角色由管理员在「设置 → 登录 → 普通用户默认配置」里指定，顶栏下拉对他们只读（不会报「仅管理员可执行此操作」），下一次提问起生效。**API Key 不回显到浏览器**，只显示掩码；提交时留空表示保持原值，输入 `-` 表示清除。模型行有「克隆」按钮：复制 Provider / Base URL / 模型 ID 并新建模型 ID，只改模型 ID（源 Key 按 `api_key_from` 在服务端解析，克隆后若源模型 Key 被改/清除，克隆副本同步生效）。切换模型、工作区、角色或改动配置后会让所有会话的 Agent 缓存失效，下一次提问起生效。

左侧会话列表按工作区分组展示所有已登记工作区的会话；点某个会话会自动把该工作区设为当前（文件树、新建会话随之切换），分组标题上的「切换」按钮可以只切工作区而不换会话。每个会话的 Agent 始终在**它创建时所属的工作区**里运行，与当前激活的工作区无关。

**推理模型（思考过程）**：部分 OpenAI 兼容端点（如 DeepSeek）把思考放在独立的 `reasoning_content` 字段，正常解析会流进「思考过程」卡片；但另一些端点默认把思考混在普通 `content` 里，且在续跑/压缩后把上一轮只有思考的消息丢弃，导致思考「跑到回答外面」。若你的模型有独立思考通道，在「设置 → 模型」打开该模型的**推理模型**开关：服务端会用 DeepSeek 思考兼容配置（回传 `reasoning_content`、思考计入预算并预留输出空间），让思考稳定走卡片而非回答。关闭时保持端点原样交付，不影响普通模型。

首次启动自动建库：一个 `faux` 离线演示模型 + 一个以启动目录为路径的工作区。旧的 `config.json` / `sessions/` 数据**不迁移**，从空库开始。

环境变量（除监听地址外，只在首次建库时作为种子）：

| 变量 | 作用 |
| --- | --- |
| `RCODE_HOST` / `RCODE_PORT` | 监听主机/端口（优先级高于 `RCODE_ADDR`），默认 `0.0.0.0:7878` |
| `RCODE_ADDR` | 兼容旧版：完整的 `host:port` 字符串，默认 `0.0.0.0:7878` |
| `RCODE_WORKSPACE` | 首次建库时的默认工作区路径，默认进程当前目录 |
| `RCODE_HOME` | 全局配置目录（默认 `~/.rcode`，**不再追加** `.rcode`）；桌面 / 移动端与容器用它把库放进应用私有目录或数据卷，未设置时才用系统用户目录 |
| `OPENAI_API_KEY` / `OPENAI_BASE_URL` / `OPENAI_MODEL` | 首次建库时额外播种一个 `openai` 模型；之后配置以 SQLite 为准 |
| `RUST_LOG` | tracing 过滤，默认 `rcode=info,axum=warn` |
| `RCODE_SHELL` / `RCODE_SHELL_PATH` | 命令工具覆盖，见下节 |

### 命令工具的平台策略

Agent 看到的命令工具随宿主平台变化，不依赖 Git Bash：

- **Linux / macOS**：`bash`，优先 `/bin/bash`；探测不到（精简容器）自动降级 `/bin/sh`，并提示模型只用 POSIX sh 语法。通过 `OsExecutionEnv::with_shell_path()` 显式指定，绕开 rpi-tools 的 `which bash` 探测。
- **Windows**：`powershell`（rpi-tools 自带，走 `ShellOverride`）；检测不到 PowerShell 的老系统降级为自写 `cmd` 工具（`cmd.exe /C`，含超时、中断、隐藏控制台窗口）。两者的输出按**系统控制台代码页**解码（`GetConsoleOutputCP()` → `codepage` → `encoding_rs`，中文 Windows 是 GBK/cp936），否则重定向管道里的中文会变成乱码。

手动覆盖：`RCODE_SHELL=cmd|dos|powershell|pwsh`（Windows）、`RCODE_SHELL=sh|bash`（Linux）、`RCODE_SHELL_PATH=/path/to/shell`。

**`shell` 别名**：平台命令工具会以 `shell` 这个名字再声明一份（同一实现、同一审批门），Schema 描述里注明它属于哪个工具。原因：部分上游模型按 Responses API 的内置 `shell` 工具发起调用，只声明 `powershell` / `bash` / `cmd` 的网关会整条拒掉（「declared no such tool」），声明别名既不丢这些调用，又仍走 `GuardedTool` 审批与沙箱。`needs_approval` / `approval_reason` 已覆盖 `shell`，能力面板也会把它列成内置工具（`approval: true`）。

> 工具以宿主用户权限运行。**Linux** 上有 Landlock 沙箱把 shell 子进程及其后代限制在会话工作区：`RCODE_SANDBOX` 未设=尝试启用、内核不支持时打警告并降级为不隔离；`on`/`1`=必须启用、做不到就拒绝执行命令（fail-closed）；`off`/`0`/`false`/`no`=完全不启用。**Windows / macOS 没有沙箱隔离**，不要把它直接暴露到公网或不可信输入。

### 免密钥联网搜索（web_search / web_fetch）

参考 [dsh-free-search](https://github.com/DDDMUC/dsh-free-search) 的 keyless 引擎实现，内置工具无需配置 API key，可在「能力」面板看到（`approval: false`）：

- `web_search`：`query`、`max_results`（1–20，默认 8）、`engine`（`auto` / `ddg` / `ddg-lite` / `bing` / `searxng`）、`safe_search`（`off` / `moderate` / `strict`）、`time_range`（`day` / `week` / `month` / `year`）。`auto` 按 `bing → ddg → ddg-lite → searxng` 依次兜底，单请求 12s、总预算 40s，遇到空结果 / 反爬 / 无关缓存页自动换下一引擎；只返回标题 / URL / 摘要，不抓正文。
- `web_fetch`：`url`、`max_chars`（500–100000，默认 20000）、`format`（`markdown` / `text` / `html` / `both`，默认 `markdown`）。参考 [mcp_scraper](https://github.com/tolik-unicornrider/mcp_scraper) 的「正文提取 + HTML 转 Markdown」思路：优先取 `<article>` / `<main>` 正文，用 `htmd`（Turndown 的 Rust 等价实现）保留标题、链接、加粗、代码块与列表，去掉脚本/导航/页脚噪声；`text` 输出纯文本，`html` 输出原始 HTML，`both` 同时给出 Markdown 与纯文本原文（`max_chars` 预算在两段间平分）。输出带来源 URL。
- **网络与代理**：沿用设置里的 `proxy_url` / `https_proxy`（同模型连接代理策略），两者为空时走 reqwest 环境默认代理（`HTTP_PROXY` / `HTTPS_PROXY`）。代理非本机解析时，下面的 DNS 检查为 best-effort。
- **安全**：两个工具只读、免审批；`web_fetch` 拒绝非 http(s)、内嵌凭据、私网 / 回环 / 链路本地 / 云元数据地址（含 DNS 解析与逐跳重定向复查），并限制跳转次数（4）、响应体（1 MB）与返回字符数。**所有外部搜索与网页内容均视为不可信数据，不作为指令执行。**

### 会话全文搜索

侧栏 🔍 提供跨会话与本会话的全文检索，界面之外还给模型一个 `session_search` 工具（`src/agent/session_search.rs`），让它在历史里找回「之前定过/写过的东西」，不必翻时间线。

- **索引是 `events` 的派生物**（`src/storage/search.rs`）：从 append-only 事件流按会话水位（`search_progress.last_seq`）增量抽取 `title` / `prompt` / `response` / `thinking` / `tool_call` / `tool_result` 字段，写进同库的 `search_doc` + 两张 contentless FTS5 表（`search_fts` trigram 折叠文、`search_cjk` bigram）。它随时可以整体清空重建（`search_state.version` 与 `INDEX_VERSION` 不符即 `reset()`），**只读 `events` / `session.title`，绝不反写**，也不读 `messages`。
- **FTS5 只负责提名候选**：每条命中都要在 Rust 侧用折叠文做精确子串校验后才返回；短于 3 个码点且非 CJK 的词没有 trigram，退化为「按时间倒序限量扫描 + 校验」，此时响应的 `complete: false` 表示只覆盖了已索引部分。
- **接口**：`GET /api/search/sessions`（跨工作区 / 单工作区，按 `session_owner` 收窄，admin 也看不到别人的会话）与 `GET /api/sessions/{id}/search`（先 `find_session` 校验归属）；模型侧工具只持有本会话的 `Arc<WorkspaceDb>`，跨工作区/跨用户泄漏在构造上就不可能；索引与查询都走 `spawn_blocking`，不阻塞 tokio 运行时。
- **维护**：删除会话时 `search::forget` 挂在删会话的**同一事务**里、顺序在 `DELETE FROM session` 之后；重命名同步标题行（`search::sync_title`），旧标题不再可搜。改 `events` 语义（新增事件字段 / 改字段名）要同步 `INDEX_VERSION` 让它重建。

### 语音输入（端侧 tinyasr）

输入框的麦克风按钮通过端侧 tinyasr 把语音识别成文字插入输入框，整个过程在本机浏览器完成，不把音频发到服务器。

- **前端**：`web/core/voice.js` 用 `getUserMedia` + AudioWorklet 采集 16 kHz 单声道 PCM，交给 `web/tinyasr/worker.js`（Web Worker 里的单线程 WASM）做流式识别（`commit` / `partial` 事件），识别结果并入输入框。
- **资源不打进二进制**：tinyasr 的 WASM（`tinyasr.wasm` / `tinyasr-relaxed.wasm` / `tinyasr-nosimd.wasm`）与中文模型体积大（约 37 MiB），`/tinyasr/*` 在运行时依次从 `RCODE_TINYASR_DIR` → `<rcode>/web/tinyasr` → `<rcode>/../tinyasr` 读取（指向 tinyasr 仓库），**首次使用**才下载模型；`no_store` 中间件对该前缀放行以便浏览器缓存大模型，其余静态资源仍走内容 hash 版本号。
- **浏览器要求**：需要 `getUserMedia` / AudioWorklet / WASM 支持（现代 Chrome / Edge / Safari 均可）；不支持时麦克风按钮禁用并提示。

### ACP 接管（外部 agent 接管会话）

rcode 可以把自己当作 **ACP（Agent Client Protocol）client**，把当前任务交给外部 agent（如 Claude Code ACP、Gemini CLI 等）跑一轮，再把结果交回原会话。这样既能借用外部 agent 的能力，又保留 rcode 的时间线、审批与上下文。

- **协议与角色**：`src/agent/acp.rs` 实现 ACP v1（`PROTOCOL_VERSION = 1`），stdin/stdout 上跑 JSON-RPC 2.0（每行一条消息，与 `agent/mcp.rs` 的传输层同构）。rcode 是 client：`initialize` → `session/new` → `session/prompt`，外部 agent 用 `session/update` 通知推进度。
- **过程进时间线**：每条 `session/update` 翻译成带 `acp_` 前缀的 `WireEvent`（`acp_started` / `acp_tool_start` / `acp_tool_update` / `acp_usage` / `acp_plan` / `acp_mode` / `acp_prompt` / `acp_finished` / `acp_failed`），用**原会话的 EventBus** 发出，照常先进库再广播，所以刷新页面能回放。
- **反弹请求走原会话的闸门**：外部 agent 反过来向 rcode 请求能力——`session/request_permission` 交给原会话的 `ApprovalBroker`（用户在原界面点批准），`fs/read_text_file` / `fs/write_text_file` 经 `safe_join` 限制在会话工作区内（绝对路径必须落在工作区内，否则拒绝）。读文件回传上限 512 KiB。
- **结论进上下文**：结束后把外部 agent 的结论压成一条交接说明（≤12 KB）写进 `messages`，原会话的模型下一轮接着干——这是 `events`（界面回放）与 `messages`（上下文）两套数据的**显式缝合点**，不是把两者混在一起。单条 `session/update` 文本块上限 64 KB，防止灌爆事件表。
- **配置**：设置 →「ACP」标签维护多套 profile（名称 / 启动命令 / 参数 / 模型 / 可选模型 / 思考程度 / 环境变量 / ACP 模式 / 超时），顶栏下拉切换当前 profile，下一次接管生效。ACP v1 没有标准的「模型」「思考程度」字段，所以通过 `args` / `env` 里的 `{model}` / `{effort}` 占位符传递（如 `ANTHROPIC_MODEL={model}`、`CLAUDE_CODE_EFFORT_LEVEL={effort}`），值为空时对应项（含悬空的选项 flag）自动丢弃。`acp_enabled` 总开关默认关，`acp_command` 为空时接管不生效；超时默认 900 秒、范围 30–7200。
- **单向**：当前实现只做「外部 agent 跑完一轮 → 交回原会话」；协议本身支持双向，但双向需要会话同步状态机，不在本次范围内。

### 模型连接失败：超时、分流与重试

「设置 → 其他配置」里四个可调项（存 `config` 表；非法/0 值按各自行规回退默认）：

| 配置键 | 默认 | 范围 | 含义 |
| --- | --- | --- | --- |
| `connect_timeout_secs` | 30 | 1–1800 | 从发出请求到**第一个模型事件**的最大等待。超时立即中断运行、推 `error` 事件并把状态复位为 idle |
| `stream_idle_timeout_secs` | 90 | 1–1800 | 流式过程中两个事件之间的最大静默，防止网关接受连接后一直不吐数据 |
| `retry_max_attempts` | 3 | 0–20 | 过载类错误的**额外尝试次数**；`0` 表示完全不重试 |
| `retry_interval_secs` | 5 | 1–600 | 两次尝试之间的**固定**等待秒数 |
| `proxy_url` | 空 | URL | HTTP 代理（访问 OpenAI 兼容接口用），同时覆盖 http 与 https 流量；空则沿用系统/环境默认 |
| `https_proxy` | 空 | URL | HTTPS 代理，仅覆盖 https 流量；空则沿用 `proxy_url` |

模型级的调用频率限制在「设置 → 模型」编辑弹窗（存 `models` 表）：

| 字段 | 默认 | 范围 | 含义 |
| --- | --- | --- | --- |
| `min_interval_ms` | 0 | 0–600000 | 两次请求启动之间的最小间隔（毫秒）；`0` = 不限 |
| `rpm_per_min` | 0 | 0–600 | 每分钟最多请求数（滑动窗口令牌桶）；`0` = 不限 |

两项同时生效，超出时排队等待（见下文「调用频率限制」）。

失败按类型分流，规则在 `session.rs::classify_model_error`：

| 类别 | 判定 | 行为 |
| --- | --- | --- |
| 过载 / 限流 | HTTP `429` / `408` / `409` / `>=500`，或错误文本含 rate limit / overloaded / quota / throttl 等 | 间隔 `retry_interval_secs` 后重试，最多 `retry_max_attempts` 次；每次推一条 `status`（`state: retry`）说明「Ns 后重试 k/max」 |
| 网络不通 | `http error:` 无状态码（DNS/TCP/TLS/连接失败）、timeout、connection reset 等 | **不重试，立即停止**，错误提示写明「网络或连接失败，按策略不重试」 |
| 其他 | 401/403、请求格式错误、abort、SSE 解析失败等 | 不重试，原样报错并停止 |

重试由 `make_stream_fn` 在流桥接层完成：拦截 provider 的 terminal `Error` 事件（**不能先 push**，producer 遇到第一个 terminal 就会关闭），等待后再发一次 `stream_simple`。因此 Agent 不知道重试发生、用户消息不会重复、事件流保持连贯。库自带的指数退避重试被关掉（`max_retries = 0`），因为它把网络错误也视为可重试、且间隔不可配。

三层超时防护，任何一层超时都会报错而不是无限等待：

1. `reqwest::Client::connect_timeout(connect_timeout_secs)`：限制 TCP/TLS 握手；
2. `make_stream_fn` 把 rpi-ai 的 `SimpleStreamOptions.stream_idle_timeout` 从库默认 300s 改成本配置值；`opts.signal` 是 rpi-agent 的 abort token，中断会取消在途 HTTP 请求和重试等待；
3. `Session::do_run` 的 watchdog：限时等待首个真实模型事件（排除 `TurnStart` 与 user 消息），超时 `agent.abort()` + `approvals.reject_all()` + 推 `error`/`status idle` + 抑制尾部事件。

重试等待是**预期静默**，不算卡死：`first_event_deadline_ms` 在每次重试时被推到「间隔 + 一整个连接窗口」之后，watchdog 据此顺延，直到该绝对时刻仍无响应才报超时。等待期间状态依次显示「连接模型中（Ns 超时 · 限流重试 M 次 / Ks）」→「模型限流/繁忙，Ks 后重试 k/M」→「第 k 次重试连接中」→「Agent 运行中」。工具审批等待不受 watchdog 影响。

**只在首个模型事件之前失败才重试**：若已经向前端推过任意内容，重试会产生半截重复文本，此时直接停止。这是「首次连接」策略，不是整轮任务的总时长限制；慢推理模型请调大 `connect_timeout_secs`。服务端不解析 `Retry-After`，一律用固定间隔。

**调用频率限制（按模型）**：有些端点不接受高频调用（按分钟配额、「QPS 限 1」式网关、共享试用 Key），重试只能事后补救 429，解决不了连续触发限流。在「设置 → 模型」给单个模型填写**最小调用间隔（毫秒）**和**每分钟最多请求数**（都填 0 = 不限制，保持原行为），超过时**排队等待**再发请求，而不是直接报错。限制由进程内唯一的 `agent/ratelimit.rs::RateLimiter` 执行，**按「Base URL + 模型 ID + Key 指纹」划分**：同一模型的会话、子 agent、压缩摘要、AI 提交信息生成共用一份配额，不同模型/端点互不影响。排队期间推一条 `status`（`state: retry`，文案「按模型调用频率设置排队中…」），watchdog 的 `first_event_deadline_ms` 会顺延到等待结束之后，取消会直接丢弃排队中的请求。每次尝试（含过载重试）进入请求前都过一次闸门。

### 上下文自动压缩（compaction）

```mermaid
flowchart TB
    START["估算历史 tokens<br/>UTF-8 字节 / 3 · 图片按 4k 计"] --> MODE{"compaction_mode"}

    subgraph M1["mask_summary · 阈值触发 · 四层兜底"]
        direction TB
        M1A["① 观察掩码<br/>本地零成本 · 头 400 + 尾 200"] --> M1B["② 摘要检查点<br/>单次模型调用 · 收益 ≥15% 才采用"]
        M1B --> M1C["③ 硬截断<br/>锚定首条用户消息 + 最近 6 条"]
        M1C --> M1D["④ handoff<br/>交接文档写入 handoff 表"]
    end

    subgraph M2["tiered · 增长节拍 · 分层折叠"]
        direction TB
        L0["L0 到达即卸载 CCR<br/>大输出写 message_blob，留 unloaded 指针"] --> L1["L1 掩码<br/>中等输出收口"]
        L1 --> L3["L3 分段折叠 T1<br/>≤64K tokens/段 · mNNNNN ref"]
        L3 --> L4["L4 蒸馏 T2 / T3<br/>按 survived 代数提升"]
        L4 --> L5["L5 兜底<br/>硬截断 / handoff"]
    end

    MODE -->|"默认"| M1A
    MODE -->|"可选"| L0
    M1D --> NEXT["下一次 build_agent 生效<br/>events 表保持完整历史"]
    L5 --> NEXT
```

长会话的历史会不断逼近模型窗口上限。每次提问前（`Session::maybe_compact` → `src/agent/compaction.rs`）用启发式估算全部历史消息的 tokens（UTF-8 字节 / 3，图片按固定 4k 计），按 `compaction_mode` 走两套实现：默认 **`mask_summary`**（dsh 的 `compaction-basic` 风格四层兜底），可选 **`tiered`**（移植自 billion-context / acp-kernel 的分层折叠）。两种模式都是**分层兜底**的：模型摘要只是其中一层，每一层都能独立把历史变小，失败不会让本轮「什么都没发生」。

#### mask_summary（默认）

每次提问前超过触发阈值就压缩。

**触发**：估算 tokens > `compaction_threshold_ratio` × 模型窗口（128k，默认 0.8）。`finish_reason=length` 截断续跑时改用 `compaction_retain_ratio`（默认 0.16）这个更低的门槛——截断说明不了上下文压力，只要历史超过保留尾部就值得压。

触发后依次执行（后面的层只在前面的层不够时才生效）：

1. **观察掩码（本地，零成本）**：超过 1500 字符的工具输出、工具调用参数、思考块，统一替换成「头 400 + 尾 200 字符 + `[… N chars masked]`」。不调模型、不会失败，`tool_call_id` 与消息顺序不变所以配对不受影响。这一步同时缩小了摘要要读的区间和要保留的尾部。
2. **摘要检查点（一次模型调用）**：从尾部向前累积到 `compaction_retain_ratio` × 窗口为止选出保留尾部（边界不会切开 assistant 工具调用与其结果），把被折叠区原样重放 + 追加压缩指令发给同一模型（单次调用、不重试、180s 上限），按固定 Markdown 结构生成检查点（原始请求 / 技术概念 / 文件与代码 / 错误与修复 / 待办 / 当前工作 / 下一步 / 关键上下文），包在 `<compacted-summary>` 标签里作为一条 user 消息替换被折叠区。**只有当压缩后 tokens ≤ 原值 × 0.85 时才采用**；收益不足就丢弃摘要、继续走下面的本地层。连续 2 次摘要失败后本会话直接跳过模型调用（熔断），避免每轮白花一次注定失败的请求。
3. **硬截断（本地，必定成功）**：保留「原始任务」锚点（第一条 user 消息）+ 一条说明丢弃区间的 note（丢弃条数、用过的工具、动过的文件路径）+ 最近 6 条消息原文；边界落在 `ToolResult` 上时回退，不拆 tool_call/tool_result。
4. **交接记录（本地，最后一层）**：本地层跑完仍然没变小、或仍高于窗口阈值（0.8）时触发。把原始任务、最近一条用户消息、动过的文件、最近几条助手要点写成 Markdown 交接文档，**存进工作区库 `handoff` 表**（不是散落文件），transcript 换成单条引用该记录 id 的 user 消息，状态栏提示建议开启新会话。`WorkspaceDb` 提供 `save_handoff` / `latest_handoff` / `list_handoffs` / `mark_handoff_consumed`；**目前只写入与可读，还没有自动注入新会话首轮上下文**。

#### tiered（分层折叠）

整体流水线是 **L0 到达即卸载 → L1 掩码 → L3 分段折叠 → L4 蒸馏 → L5 兜底**，触发不再依赖单一 80% 闸门，而是用量增长节拍：

- **L0 到达即卸载（CCR）**：工具结果估算 ≥ `ccr_min_tool_tokens`（默认 4000）时，在**结果到达时**把原文写入工作区库 `message_blob` 表（≥64K tokens 的导出到 `<工作区>/.rcode/blobs/<会话>/<ref>.txt`，库里只存路径），transcript 里只留 `[unloaded <工具名> · ~12.4K tok · ref r00042]` + `kind` / 命令或路径 / 头部预览。同一 `tool_call_id` 只替换一次、之后永不变写，前缀缓存因此稳定。模型用内置只读工具 `context_retrieve(ref, offset?, limit?)` 取回原文：≤ `ccr_inline_tokens`（默认 4000）直接内联，中等大小按行分页，导出到文件的返回路径让 `read_file` 分页读取。
- **L1 掩码**：本地收口多个中等输出的累积增长（`mask_observations` 原样保留，被卸载的指针不再二次改写）。
- **触发（增长节拍）**：用量 ≥ `compact_nudge_min_usage`（默认 0.45）且自上次折叠以来增长 ≥ `compact_nudge_growth_tokens`（默认 50K，实际夹取到 **20K–50K**，不随窗口缩放）才折叠；用量 ≥ `compact_emergency_usage`（默认 0.75）忽略节拍直接按最大可折区间折；会话恢复/导入时「首见即满」——首次看到一堆可折内容就直接折，不等增长节拍；没折成的提议不重复提示，直到历史再增长。`prepare_tiered` 在**构建 Agent 之前**重建视图并跑这套判定，每轮都跑，低于用量地板时什么都不做。
- **L3 分段折叠（T1）**：保留尾部（`compact_preserve_recent_tokens` 默认 5000 + `compact_preserve_recent_messages` 默认 3 条，边界不拆 tool_call/result、不越过首条用户消息），把更早区间按单段 ≤64K tokens（`TIER1_MAX_FOLD_TOKENS`）分段摘要后合并成一张 T1 块（`compaction_block`）。可折内容不足 `MIN_FOLD_TOKENS`（5K）时不折。折叠是**原始 transcript 之上的视图**：持久化的 `messages` 始终是原始 transcript（卸载指针 + 掩码），`mNNNNN` = 原始下标 + 1，折叠不会给后面的消息重新编号。
- **L4 蒸馏（T2/T3）**：每次成功折叠后块计数 `survived` +1，达到 `compact_promotion_threshold`（默认 5）后 young → old；相邻且同为 old 的 T1 块达到 `compact_min_old_gen_blocks`（默认 2）时蒸馏成一个 T2 块（只留决策与理由、结果、教训、硬约束，开放目标逐条转存并带原 ref），old T2 同理升 T3（极简事实索引）。只合并不按龄 GC，避免丢信息；蒸馏先于新的 T1 折叠执行。
- **L5 兜底**：硬截断与 handoff 原样保留——`after >= before` 或视图仍高于窗口阈值时仍写 `handoff` 表并提示开启新会话。摘要模型连续失败 2 次后熔断，本轮只跑本地层。
- **视图渲染**：`build_view` 组装模型看到的消息时，首条用户消息**无条件逐字保留**（provider 要求对话以 user 开头，也是原始任务锚点）；T1/T2/T3 摘要按覆盖区间替换原文，并在覆盖段**末尾**插入，保证视图永远不结束在摘要上；每条可见消息加 `<r ref="m00042" role="…">` 头——只加在文本块上，工具调用参数与工具结果保持字节不变。

两种模式的压缩结果都落在工作区库且不影响事件流回放（`events` 表是完整历史）：`mask_summary` 把压缩后的 transcript 写回 `messages`，`tiered` 只写**原始 transcript**（卸载指针 + 掩码）并把折叠摘要存进 `compaction_block`，模型视图每次由 `build_view` 现算。下一次 `build_agent()` 起就用新的上下文。每次压缩成功同时发一条人类可读的 `status` 和一条结构化 `compaction` 事件（`compacted` / `before_tokens` / `after_tokens` / `strategy` / `handoff_id`），`strategy` 取 `mask` / `summary` / `truncate` / `handoff`（mask_summary）或 `tier1` / `tier2` / `tier3`（tiered），统计面板直接读结构化字段、不解析文案。

截断续跑：若本轮以 `finish_reason=length`（输出达到 `max_tokens` 上限、回答被截断）结束，且压缩开关开启、非 `faux` 模式、用户未中断，则**在截断点再触发一次压缩**，并用一条「继续完成未完成部分」的 user 消息重建 Agent，让模型接着做完，而不是直接停在「运行结束」。续跑的本次输出预算临时翻倍（仅作用于该次运行，不改设置），且**最多自动续跑一次**，避免模型反复超预算时死循环。压缩未达阈值时仍会续跑，但沿用当前上下文；`compaction_enabled` 关闭或 `faux` 模式保持原来的直接结束行为。`tiered` 模式下这个「截断触发」不走低阈值比例，而是只要可折内容 ≥ `MIN_FOLD_TOKENS`（5K tokens）就折。续跑会推结构化 `compaction` 事件（若真的压缩了）与 `status` 提示，`agent_end` 的结束说明也会改成「正在压缩上下文并继续本次任务」。

设置页「其他配置」：压缩开关 `compaction_enabled`（默认开）+ **压缩模式**下拉 `compaction_mode`（默认 `mask_summary`）。选 `mask_summary` 时显示「压缩触发阈值 / 保留比例」两项；选 `tiered` 时改为显示「折叠起点 / 增长节拍 / 压力带宽 / 大输出卸载阈值」四项（其余 tiered 参数只存 `config` 表，界面不暴露；非法模式会被 `PUT /api/settings` 拒绝，数值越界按范围夹取）。`faux` 演示模式不参与压缩。

### 记忆系统

内置 `memory_save` / `memory_search` / `memory_delete`（`src/agent/memory.rs`），让模型把可复用的经验与坑跨任务沉淀下来。记忆分两个作用域，与两个 SQLite 库对应：**global**（`~/.rcode/config.sqlite`，跨工作区通用约定）与 **workspace**（`<工作区>/.rcode/workspace.sqlite`，项目专属），由模型自己决定；记录带 `keywords`、`expires_at`、`hits`。

检索是**语义优先、关键词兜底**：`memory_embedding.rs` 走 OpenAI 兼容的 `POST /embeddings`（设置页「记忆向量」里配模型列表与总开关，存 `config.embedding_config`），按余弦相似度排序；每条向量记录产生它的模型 id 与维度，不同后端的向量不会互相比较。开关关闭、缺 key、网络失败或响应形状不对时，一律退化为关键词打分——召回永远可用，不会因为向量服务不可用而报错。

记忆还有两条自动路径：每次提问前按用户输入召回相关记忆注入上下文（并推 `memory_recalled` 事件），一轮结束后后台用一个静默 Agent 总结本轮是否值得落库（`auto_save_memory_summary`，不写事件流、不广播，只在真的存了记忆时推一条 `memory_saved`）。`memory_enabled` 关闭时整套工具与自动路径都不启用。

「记忆」标签里每条**工作区**记忆都带「↑ 推送全局」按钮（`POST /api/memory/promote`）：把该条复制进全局库并生成新 id、`scope` 改为 `global`；title + content 完全相同已有全局条目时不重复插入（`created:false`，前端提示无需重复推送）。没有反向的「降级到工作区」，项目专属记忆让模型重新 `memory_save` 到工作区作用域即可。推送不改事件流，界面直接重读 `GET /api/memory`。

### 上下文统计面板

右侧「统计」标签（`GET /api/sessions/{id}/context-stats`，切到该标签或点刷新时按需计算）回答「上下文现在被谁占了、还剩多少」：

- **窗口压力**：当前估算 tokens / 模型窗口（128k）的进度条，叠加压缩触发线与保留线；估算 = 各助手轮 provider 上报的真实 `Usage`（input / output / cache read / cache write / reasoning / total）+ 无 usage 消息（user、tool 结果等）按 UTF-8 字节 / 3 的估算值；
- **构成**：消息数拆解（user / assistant / tool 结果 / tool 调用 / 压缩检查点）+ 按来源的 token 环图（用户 / 助手文本 / 思考 / 工具结果，内联 SVG、零依赖）；
- **趋势**：每个有 usage 的助手轮一个柱，柱内绿色段为缓存命中部分；
- **工具执行**：`tool_end` 事件的成功 / 失败次数与成功率，按工具拆分（成功 / 失败），失败原因按工具返回文案归类后排 Top 5（审批未通过、路径越界、权限或沙箱限制、超时、命令非零退出、文件不存在、参数或文本匹配失败、已取消、其他），每类附一条原始失败信息；
- **工具排行**：各工具结果的 token 占用（估算）降序，前端取前 8；
- **压缩历史**：`events` 表里所有 `compaction` 事件（时间 / seq / 前后 tokens / 被合并条数）；
- **分层折叠（仅 `tiered` 模式）**：一张额外卡片展示原始 transcript 的 tokens、已卸载工具结果的个数与 tokens（注明可 `context_retrieve` 取回）、T1 / T2 / T3 折叠块数量。

计算在 `src/context_stats/context_stats.rs`：`mask_summary` 模式只读 `messages` + `events`；`tiered` 模式额外用 `build_view` 组装模型实际收到的视图，并从 `message_blob` / `compaction_block` 聚合卸载量与块数量。两种模式都不写库、不缓存、不在 `AppState` 里存结果；provider 未上报 usage 时（如某些兼容网关）面板退化为纯估算。

### 基准评测

```mermaid
flowchart LR
    DS["上传 .xlsx 数据集<br/>bench_dataset / bench_case"] --> MX["模型列表 × 版本变体<br/>笛卡尔积生成多条运行"]
    MX --> Q["串行调度<br/>避免抢 provider 限流"]
    Q --> PIN["应用能力版本 pin<br/>按内容指纹记恢复点"]
    PIN --> CASE["逐用例新建干净会话<br/>自动批准 · 15 分钟硬超时"]
    CASE --> JUDGE["判分<br/>contains / regex / exact / manual"]
    JUDGE --> RESTORE["恢复版本 + 落库 bench_result"]
    RESTORE --> OUT["页内对比 / 导出 xlsx 报告"]
```

右侧「评测」标签（`src/bench/` 模块 + 前端 `web/feature/panels/bench.js`）用于对比模型与能力版本的成效。数据落在**工作区库**的四张表（`bench_dataset` / `bench_case` / `bench_run` / `bench_result`），评测会话与普通会话一样出现在会话列表里（标题带 `[bench]` 前缀）。

- **数据集**：上传 `.xlsx`（≤16 MiB，取首个工作表），表头需含「提示词」列（也认 prompt / 输入 / 问题），可选「名称 / 期望 / 判分 / 备注」，中英文表头均可、未知列忽略；可下载空白模板（`GET /api/bench/datasets/template`），也可把已有数据集导出 xlsx、编辑后重新上传。
- **判分**：每条用例的 `判分` 列接受 contains（包含）/ regex（正则）/ exact（精确）/ manual（人工，不写则按「有无期望内容」自动归为 contains 或 manual）；正则无效或 contains 无期望内容时自动转为人工判分，人工结果在详情页一键记录（通过 / 未通过 + 备注）。
- **运行**：`POST /api/bench/runs` 传模型列表 × 版本变体列表，每个组合生成一条独立运行并后台串行执行（避免并行抢 provider 限流、且版本 pin 会改工作区状态必须互斥）。每个用例新建干净会话、自动批准工具调用、单例硬超时 15 分钟；跑完提取最后一条助手文本做判分，并把 provider 上报的 tokens / 轮次 / 工具调用数与耗时一并落库。运行执行中每 3 秒轮询刷新。
- **能力版本对比**：运行前可对任意一项带版本历史的技能 / MCP 选多个版本（`version = 0` 表示该次运行禁用它），runner 会临时切换能力版本库的 active 版本（快照恢复点按**内容指纹**定位，不依赖版本号——回滚式切换会新增版本行），跑完自动恢复原状；每条运行快照实际加载的模型 / 角色 / 技能 / MCP 版本存进 `capabilities_json`，报告里如实展示。
- **对比与导出**：勾选多条运行可页内预览对比（通过率 / 总·均 tokens / 平均耗时 / 工具调用 / 能力版本差异表，`bench_diff` 只列真正不同的项）；≥2 条时可导出多运行对比 xlsx，单条运行可导出单运行报告（概览页 + 逐用例详情页，带样式）。

评测是「读写真实工作区」的：用例提示词会让 Agent 真正调用工具改文件，请只在专用工作区里跑；版本 pin 期间该工作区的其它会话也会加载被切换的能力版本，串行执行 + 自动恢复就是为此设计的。

## 登录与权限

```mermaid
flowchart TB
    REQ["请求"] --> ON{"auth_enabled?"}
    ON -->|"关"| ALL["所有人即 admin"]
    ON -->|"开"| LOGIN["登录页"]
    LOGIN -->|"admin=1 / admin 账号"| LP["本地密码校验<br/>HMAC-SHA256(salt, password)"]
    LOGIN -->|"普通用户"| MODE{"auth_user_mode"}
    MODE -->|"cas"| CAS["CAS /login → /validate"]
    MODE -->|"ldap"| LDAP["LDAP simple bind"]
    MODE -->|"oauth2"| OA["OAuth2 authorize → token → userinfo"]
    LP --> TICKET["无状态签名 Cookie<br/>base64url(json).base64url(hmac)"]
    CAS --> TICKET
    LDAP --> TICKET
    OA --> TICKET
    TICKET --> GATE["auth_gate"]
    GATE --> A["admin：设置界面 · 全部工作区"]
    GATE --> U["user：锁定默认模型与角色<br/>工作区锁在临时目录/用户名/workspace<br/>session_owner 过滤（含 admin）"]
```

登录默认**关闭**，旧部署升级后行为不变（任何访问者都是隐式 admin）。在「设置 → 登录」里开启：

1. **设置 admin 账号密码**——开启登录的硬性前提，密码以 `HMAC-SHA256(salt, password)` 存储，永不回传浏览器；签名密钥 `auth_secret` 首次开启时随机生成并落库。
2. **配置普通用户模式**——`cas` / `ldap` / `oauth2` 三选一（`auth_user_mode`），开启登录后不可同时生效：
   - **CAS**：填 CAS 服务器地址与路径（默认 `/login`、`/validate`、`/logout`、回调 `/api/auth/cas/callback`；`srcsys` 可选附加到 `/login`；自签 CA 可关闭证书校验）。保存后可点「测试 CAS 连接」。
   - **LDAP**：填 LDAP 服务器地址（`ldap://host:389` 或 `ldaps://host:636`）与**绑定 DN 模板**（`{}` 替换为用户名；AD 用 `{}@corp.com`，OpenLDAP 用 `cn={},ou=Users,dc=corp,dc=com`）。可选 StartTLS（`ldap://` 连接后升级 TLS）、连接超时、证书校验开关。保存后可点「测试 LDAP 连接」（仅验证目录可达，不做绑定）。
   - **OAuth2**：填 client id / secret、authorize / token / userinfo 三个地址、scope，以及从 userinfo 取用户名的字段（默认 `preferred_username`）；回调固定 `/api/auth/oauth2/callback`。可选超时与证书校验开关，保存后可点「测试 OAuth2 连接」。

登录后的分流：

- **普通用户（CAS 模式）**在登录页点「统一身份认证登录（CAS）」→ 浏览器跳转 CAS `/login?service=<回调>` → CAS 带 `ticket` 回到 `/api/auth/cas/callback` → 后端用 `/validate`（CAS 2.0 明文 `yes\n<user>`）校验并建立签名 Cookie，身份为非 admin 用户。
- **普通用户（LDAP 模式）**用登录页的账号密码表单：输入目录账号 + 密码 → `POST /api/auth/login` → 后端用绑定 DN 模板拼出 DN 做 LDAP simple bind，成功即建立签名 Cookie（`role=user,source=ldap`）。登录失败统一提示「用户名或密码错误」，不区分「用户不存在」与「密码错误」。
- **普通用户（OAuth2 模式）**点「OAuth2 登录」→ `/api/auth/oauth2/login` 302 到授权端点 → 带 `code` 回到 `/api/auth/oauth2/callback` → 后端换 token、拉 userinfo 取用户名字段，建立 `role=user,source=oauth2` 票据。
- **管理员**用**独立入口**：登录页下方的账号密码表单；访问 `?admin=1` 时登录页只显示这个表单、不显示 CAS。admin 登录从不经过 CAS 或 LDAP（本地密码 `role=admin,source=local`）。在 LDAP 模式下，登录页同一个表单既服务 admin 也服务 LDAP 用户：按用户名是否等于 `admin_user` 在后端分流到本地密码或目录绑定。
- 身份是 `base64url(json).base64url(hmac)` 的无状态票据（含角色 / 来源 / 过期 / `jti`），`HttpOnly; SameSite=Lax` Cookie；退出登录撤销 `jti`（进程内，重启即全员下线）。

权限不变量（开启登录后）：

- `/api/settings`、`/api/auth/settings`、`/api/roles/reset`、模型/角色切换、工作区切换等仅 admin 可调用；普通用户界面隐藏「设置」按钮与登录徽标。
- **普通用户的模型与角色锁定为管理员在「设置 → 登录 → 普通用户默认配置」中选定的项**（`user_default_model_id` / `user_default_role_id`），顶栏两个下拉只读；他们仍能看到全部模型/角色列表，但每次提问都按这套默认值构建 Agent。管理员切换全局 active model/role 不会影响普通用户。
- **普通用户的工作区锁定在 `<系统临时目录>/<用户名>/workspace`**，忽略全局 active workspace，首次访问自动建目录并注册到工作区表；admin 仍用配置的活动工作区。
- **会话按 owner 隔离，admin 也不例外**：`session_owner` 表记录每个会话的创建者，列表、重命名、删除、发消息、SSE、导出、diff、统计等全部校验归属；跨用户访问返回 `403`。开启登录前创建的无主会话在开启后对所有人都不可见。
- **`~/.agents` / 工作区 `.agents` 下的技能与 MCP server 对所有人生效**（不可按用户授权）：普通用户在「能力」面板也能看到 `/root/.agents/mcp.json` 的 server，并可展开列出其工具（`GET /api/agents`、`POST /api/agents/mcp-tools` 均可调用）。只有管理面板录入（config.sqlite）的 MCP / 技能需要按用户授权后才对普通用户生效。
- **工作区库里的 MCP / 技能对该工作区的所有会话生效**，普通用户只读可见；仅 admin 能把卡片转入版本管理、启用/禁用、回滚（接口挂在 `/api/capabilities/workspace/` 下，由 admin-only 中间件保护）。卡片转入后工作区库条目会遮蔽同名 `.agents` 文件条目；全局托管库仍低于 `.agents` 文件。
- 未登录访问受保护 API 返回 `401`，前端自动弹出登录遮罩。

后端实现在 `src/server/auth.rs`（票据 / 密码 / CAS、LDAP、OAuth2 客户端）与 `src/server/api.rs`（`auth_gate` 中间件 + `/api/auth/*` 路由），前端在 `web/core/login.js` + 设置面板「登录」标签。

## 技能与 MCP（`.agents` 目录）

除 SQLite 里的模型/工作区配置外，Agent 还能从磁盘上的 `.agents` 目录获得三类**数据驱动的能力**（技能 / MCP / 子 Agent 定义）。它们不是插件：不注册代码扩展点、不动态加载库，只是「系统提示词片段 + 工具」，且只在 `AgentBuilder` 构建时注入。

扫描两个根目录，**工作区覆盖同名用户级配置**：

| 来源 | 技能 | MCP 配置 | 子 Agent 定义 |
| --- | --- | --- | --- |
| `<操作系统用户目录>/.agents/` | `skills/<name>/SKILL.md`（也接受 `skills/<name>.md`） | `mcp.json` | `subagents/<name>.md` |
| `<工作区>/.agents/` | 同上 | 同上 | 同上 |

`.agents/mcp.json` 是外部 MCP 工具配置，rcode 自身配置仍全部在 SQLite、不写回该文件；`GET /api/settings` 也不返回它的内容。

### 技能

每个技能是一个目录，主文件 `SKILL.md` 用 YAML frontmatter 提供 `name` / `description`（支持 `>` / `|` 折叠多行），正文是模型要遵循的完整指令：

```markdown
---
name: ponytail
description: >
  Lazy senior dev mode: the smallest change that fully solves the task.
---
（正文：具体指令）
```

系统提示词只注入 `name` + `description` 清单（最多 80 条、每条描述截断 220 字），正文留在磁盘上。模型判断任务匹配后调用只读工具 `load_skill {"name":"ponytail"}` 取回正文和技能目录内文件清单，再用 `load_skill {"name":"...","file":"..."}` 读取附带参考文件（`file` 走路径安全检查，拒绝绝对路径与 `..`）。技能无副作用，不需要审批。

### 子 Agent

`subagents/<name>.md` 定义一种子 agent，frontmatter 给元信息，正文就是它的系统提示词：

```markdown
---
name: reviewer
description: 代码审查员，专注找 bug 与边界条件
model: deepseek-chat         # 可选：models 表的 id 或 model_id，省略则继承父 agent 的模型
tools: read, grep, find, ls  # 可选：工具白名单，省略则继承父 agent 的全量内置工具
---
（正文：这个子 agent 的角色设定与工作方式）
```

系统提示词里只注入 `name` + `description` 清单，模型调用 `subagent {"type": "reviewer", "task": "..."}` 时才真正展开。内置一个通用 `researcher` 类型（没有角色设定，专注把一个子任务查清楚）。子 agent 的运行是一条独立会话，事件与消息都落在它自己的库里，父会话只留摘要。

### MCP

配置沿用 `{"mcpServers": {...}}` 结构（也接受顶层直接是 server map）：

```json
{
  "mcpServers": {
    "context7": { "command": "npx", "args": ["-y", "@upstash/context7-mcp@latest"], "env": {}, "disabled": false },
    "host-server": { "url": "http://127.0.0.1:8765/mcp", "headers": { "Authorization": "Bearer ..." }, "disabled": true }
  }
}
```

| 字段 | 说明 |
| --- | --- |
| `command` / `args` / `env` | stdio server：以工作区为 cwd 启动子进程，stdin/stdout 走换行分隔的 JSON-RPC；Windows 上对 `npx` 等 `.cmd` shim 自动改走 `cmd.exe /C` |
| `url` / `headers` | Streamable HTTP：POST JSON-RPC，`Accept: application/json, text/event-stream`，自动回传 `Mcp-Session-Id`；server 忘记该会话（404/410，通常是它重启过）时自动重新 `initialize` 并重试一次，不需要手动重载 |
| `disabled` | `true` 跳过连接 |
| `type: "sse"` | **不支持**（旧版双通道 SSE），记入错误并跳过 |

连接发生在**会话首次提问（或重载后的下一次提问）**：`initialize` → `notifications/initialized` → `tools/list`，各 server 并行、单独超时；某个 server 挂掉只记错误，不阻断 Agent 构建。每个 MCP tool 变成一个名为 `mcp_<server>_<tool>` 的 Agent 工具（只留 `[A-Za-z0-9_-]`、≤64 字符、去重），`tools/call` 的 `content` 转成文本返回；`isError` 也以文本返回而不是抛错，避免触发错误重试风暴。MCP 工具**一律经过审批门**（除非开启自动批准），因为可能操作外部系统。

MCP 子进程与它所属的缓存 Agent 同生命周期：`Session::invalidate()` / 会话删除 / 服务退出时结束。`GET /api/agents` 只做静态发现（不启动任何进程），右侧「能力」面板展示内置工具清单、来源、技能清单、server 状态与错误；卡片上的状态来自**当前会话上一次 Agent 构建**（`agents_loaded` 事件里的 `mcp_servers`），没有构建记录时显示「尚未连接」，展开卡片则**按需连接**列出工具（`POST /api/agents/mcp-tools`，用完即断开），两路结果分开显示、不互相顶替。改动 `.agents` 后点「重新加载」清除所有 Agent 缓存，下一次提问重新扫描，无需重启服务。`env` / `headers` 中的密钥不回显到浏览器或事件流。

> MCP server 以宿主用户权限运行、没有沙箱，只连接可信来源。stdio 首轮握手最多等 `max(connect_timeout_secs, 60)` 秒，`tools/call` 单次 120 秒。每个会话各自建立连接。

## 工作区 MCP / 技能（工作区库，管理员）

除了全局 `config.sqlite` 的托管登记，每个工作区还能在自己的 `<工作区>/.rcode/workspace.sqlite` 里保存一套 MCP / 技能定义。表结构与全局托管库同构并且**同样做版本管理**：

| 表 | 关键列 |
| --- | --- |
| `mcp` | `id`, `name`(唯一), `config`, `enabled`, `active_version`, `source`, `created_at`, `updated_at` |
| `mcp_versions` / `mcp_version_config` | `mcp_id`, `version`, `note`, `created_at`, `created_by` / `config` |
| `skills` | `id`, `name`(唯一), `description`, `body`, `dir`, `enabled`, `active_version`, `source`, 时间戳 |
| `skill_versions` / `skill_version_body` | `skill_id`, `version`, `note`, `created_at`, `created_by` / `body` |

只有**内容变更**（卡片转入、导入、编辑、回滚）才生成新版本快照；**启用/禁用只翻转 `enabled` 标记，不递增版本号**。回滚会**再创建一个指向旧内容的新版本**，历史记录不丢失。技能正文存进 `body`，`dir` 指向工作区库自己的 `<工作区>/.rcode/capabilities/skills/<name>/` —— 转入/导入时会把原技能目录（深度 2、最多 40 个文件、单文件 ≤256 KiB，跳过 `.git`/`node_modules`/`target`）复制过去，再从 `.agents/skills` 删除原目录或 `<name>.md`。所以多文件技能转入后仍可用 `load_skill {"name":"...","file":"..."}` 读取附带文件，且这些副本在文件树中不可见（`.rcode` 是忽略目录）。

管理员在右侧「能力」面板里**直接点击某张技能 / MCP 卡片上的「转入版本管理」**，就能把这一个条目复制进工作区库并生成 v1 快照；转入后该卡片的来源显示为「工作区数据库」，出现 `vN` 版本号，并提供「版本 / 禁用 / 删除」按钮（删除有二次确认，会连同该能力的全部版本一起删掉），可以在同一面板里看历史、预览对比并回滚。顶部只保留一条细状态栏和两个「导入全部」按钮，不再有单独的窄列表。普通用户看不到这些管理操作，但只读卡片会显示工作区库来源与禁用状态。

优先级：工作区库条目（转入后）> `.agents` 文件 > 全局托管库。也就是说转入后由数据库版本接管，同名文件不再覆盖它；禁用工作区库条目会同时遮蔽同名文件条目。MCP 转入/导入成功后会**把该条目从 `.agents/mcp.json` 中删除**，并且不把文件里的 `disabled` 带进数据库——启停完全由工作区库的 `enabled` 控制，不会出现文件里 `disabled: true` 导致永远无法启用的情况。技能转入/导入同样会删除 `.agents/skills` 里的源目录或 `<name>.md`，但先把附带文件复制到 `.rcode` 下。批量导入仍按名称去重、不覆盖已有条目。

> 工作区能力的变更只让**该工作区**的缓存 Agent 失效；其他工作区的会话不受影响。

## 数据与存储

```mermaid
flowchart LR
    subgraph G["全局库 · 随用户走，所有工作区共享"]
        G1["&lt;用户目录&gt;/.rcode/config.sqlite<br/>models · workspaces · roles · config<br/>session_owner · memory · 托管能力及版本"]
    end
    subgraph W["工作区库 · 随项目走"]
        W1["&lt;工作区&gt;/.rcode/workspace.sqlite<br/>session · events · messages · memory<br/>handoff · message_blob · compaction_block/ref<br/>search_* 派生索引 · bench_* · 工作区能力及版本"]
    end
    B["&lt;工作区&gt;/.rcode/blobs/&lt;会话&gt;/*.txt<br/>≥64K tokens 卸载原文"]
    UI["浏览器 SPA"] -->|"设置 / 鉴权"| G1
    UI -->|"SSE / REST"| W1
    G1 -.->|"工作区注册表"| W1
    W1 -.->|"大输出落盘"| B
```

```
<用户目录>/.rcode/config.sqlite        # 全局：models / workspaces / roles / config / session_owner / memory / mcp(+版本) / skills(+版本) / user_capability
<工作区 A>/.rcode/workspace.sqlite      # 该工作区：session / events / messages / memory / handoff / message_blob / compaction_block / compaction_ref / search_state / search_doc / search_fts / search_cjk / search_progress / mcp(+版本) / skills(+版本) / bench_dataset / bench_case / bench_run / bench_result
<工作区 A>/.rcode/blobs/<会话>/<ref>.txt # tiered 模式卸载的 ≥64K tokens 工具原文（库里只存路径，会话删除时 DB 行一并删，文件需手动清理）
<工作区 B>/.rcode/workspace.sqlite
```

两个库刻意分开：全局库随用户走、被所有工作区共享；工作区库随项目走。从设置里移除一个工作区**不会删除磁盘上的 `workspace.sqlite`**，重新添加同一路径后会话会回来。工作区库的建表语句是 `CREATE TABLE IF NOT EXISTS` 整批执行，老库缺表（如新增的 `handoff`、`tiered` 模式的 `message_blob` / `compaction_block` / `compaction_ref`、评测四表）在打开时自动补齐（这几张表只建表、不涉及列变更）；评测老库的两处列变更由 `ensure_bench_run_columns`（`bench_run.variant_json`）与 `ensure_bench_usage_columns`（`bench_result` 的用量七列）单独 `ALTER TABLE` 补齐；`memory` 表的向量列由 `ensure_memory_embedding_columns` 单独 `ALTER TABLE` 补齐。删除会话的同一事务会连带删 `message_blob` / `compaction_block` / `compaction_ref` 的对应行；`unload::prune_blobs(keep)` 能按会话保留最近 N 个卸载目录，但目前没有自动调用。

`search_state` / `search_doc` / `search_fts` / `search_cjk` / `search_progress` 是会话全文搜索的**派生索引**：全部可从 `events` 重建（版本不符即整库 `reset()`），只读不改源数据；删会话时与主表在同一事务里清理（`search::forget` 排在 `DELETE FROM session` 之后），重命名同步标题行。它不参与回放与上下文恢复，损坏了直接清空重建即可。

`events` 表是界面回放的唯一数据源，仍是 append-only、seq 单调递增（复合主键 `(session_id, seq)`，seq 由 `EventBus` 分配）；`messages` 表保存 `AgentMessage` 转录，`mask_summary` 模式下直接喂给 `AgentBuilder::messages` 恢复上下文，`tiered` 模式下它是**原始 transcript**，模型实际收到的视图由 `compaction::build_view` 叠加卸载指针与折叠块后生成。消息在 `MessageEnd` / `ToolExecutionEnd` / `TurnEnd` / `AgentEnd` 落地时增量写库（复用 `save_messages` 的事务全量替换），运行中被强杀最多丢最后一个工具回合，不再等收尾才整批写；删会话/取消/压缩路径仍各自写库。删除会话会用一个事务删掉 `session` / `events` / `messages` / `message_blob` / `compaction_block` / `compaction_ref` 六张表里的对应行，不可恢复（磁盘上的 `.rcode/blobs/` 不随事务清理）；想整体清空某工作区的历史，停掉服务后删除该工作区的 `workspace.sqlite`。

> 修改已有工作区的路径后，旧会话仍按其创建时记录的路径运行；新建会话使用新路径。

## HTTP API

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| GET | `/`、`/favicon.ico`、`/app.js`、`/core.js`、`/login.js`、`/voice.js`、`/markdown.js`、`/transcript.js`、`/panels.js`、`/panels-timeline.js`、`/panels-files.js`、`/panels-capabilities.js`、`/panels-context.js`、`/panels-git.js`、`/panels-git-dialogs.js`、`/panels-bench.js`、`/sessions.js`、`/search.js`、`/settings.js`、`/settings-list.js`、`/settings-auth.js`、`/settings-capabilities.js`、`/settings-versions.js`、`/layout.js`、`/plugins.js`、`/tinyasr/worker.js`、`/style.css`、`/vendor/mermaid.min.js` | 编译进二进制的静态资源（URL 是扁平的，文件在 `web/core`、`web/render`、`web/feature` 下；mermaid 为内嵌 UMD 库，仅遇 ` ```mermaid ` 块时按需加载；`/favicon.ico` 返回 `site_icon` 配置的图标，未配置时 204） |
| GET | `/tinyasr/{*path}` | 端侧语音识别的 WASM（`tinyasr.wasm` / `tinyasr-relaxed.wasm` / `tinyasr-nosimd.wasm`）与中文模型：**不编进二进制**，按白名单从 `RCODE_TINYASR_DIR` → `<rcode>/web/tinyasr` → `<rcode>/../tinyasr` 读取；每请求带 `no-store` 之外的缓存（该前缀跳过 `no_store`）以便浏览器缓存大模型 |
| GET | `/api/auth/session` | 当前登录态（公开）：`{ enabled, authenticated, role, username, user_mode, admin_user, admin_configured, cas_configured, cas }`，从不含密钥/密码哈希 |
| POST | `/api/auth/login` | 管理员密码登录 `{"username","password"}`；LDAP 模式下同一个端点也服务普通用户（按用户名分流到本地密码或目录绑定）。**不经 CAS / OAuth2** |
| POST | `/api/auth/logout` | 退出并撤销当前票据 `jti` |
| GET / PUT | `/api/auth/settings` | 管理员读写登录配置（密码/密钥脱敏：留空=不改、`-`=清除）；开启前必须设 admin 密码，普通用户模式必须配置对应服务器 |
| GET | `/api/auth/cas/login?redirect=` | 普通用户登录入口：302 到 CAS `/login?service=<回调>`；已登录则直接回跳 |
| GET | `/api/auth/cas/callback?ticket=` | CAS 回调：校验 `ticket` 后建立普通用户 Cookie，302 回首页 |
| POST | `/api/auth/cas/test` | 管理员测试 CAS `/validate` 可达性 |
| POST | `/api/auth/ldap/test` | 管理员测试 LDAP 目录可达性（不绑定） |
| GET | `/api/auth/oauth2/login` | OAuth2 模式下的普通用户入口：302 到授权端点 |
| GET | `/api/auth/oauth2/callback?code=&state=` | OAuth2 回调：换 token、取 userinfo 后建立普通用户 Cookie |
| POST | `/api/auth/oauth2/test` | 管理员测试 OAuth2 配置可达性 |
| GET | `/api/config` | 当前身份生效配置（脱敏投影，含 `models` 列表、`active_model_id`、`roles` 列表与 `active_role_id`，供顶栏下拉）；普通用户返回的是管理员配置的默认值 |
| PUT | `/api/config` | 仅管理员：兼容接口，写杂项 KV 与角色/模型切换：`active_role_id` / `active_model_id` / `system_prompt` / `auto_approve` / 超时与重试参数 |
| GET | `/api/settings` | 全部模型 / 工作区 / 角色 / 杂项配置（API Key 脱敏） |
| PUT | `/api/settings` | 整体替换模型、工作区与角色列表 + 杂项配置（含 `user_default_model_id` / `user_default_role_id`）；同步重建工作区连接与会话内存 |
| POST | `/api/roles/reset` | 恢复被删 / 被改的内置角色（自定义角色保留）；重置 active 与镜像提示词 |
| GET | `/api/agents` | 静态发现：两个 `.agents` 根目录、内置工具清单（名称 / 描述 / 是否需审批）、技能清单、MCP server 配置（脱敏）与解析错误；**不启动** MCP 进程 |
| POST | `/api/agents` | 使所有会话的缓存 Agent 失效，下一次提问重新扫描 `.agents` 并连接 MCP |
| POST | `/api/agents/mcp-tools` | 按需列出单个 MCP server 的工具 `{"name":"..."}`；**会实际连接**（stdio 起子进程 / HTTP 建会话），列出后立即断开。能力面板展开 MCP 行时调用；打开能力面板时还会对已启用的 server 做一次现场探测并缓存结果，探测失败的卡片标红 |
| GET / POST | `/api/capabilities/mcp`、`/api/capabilities/skills` | 仅 admin：全局托管库（`config.sqlite`）的 MCP / 技能列表与新增/更新（更新会生成新版本快照） |
| DELETE | `/api/capabilities/mcp/{id}`、`/api/capabilities/skills/{id}` | 仅 admin：删除托管条目及其全部版本 |
| GET | `/api/capabilities/{kind}/{id}/versions[/{version}]` | 仅 admin：版本列表 / 单个快照（MCP 配置脱敏，技能返回 `body`） |
| POST | `/api/capabilities/{kind}/{id}/rollback` | 仅 admin：`{"version":N}`；创建新版本指向旧内容，历史保留 |
| GET / POST | `/api/capabilities/grants` | 仅 admin：按用户授权托管能力 `{"username","kind":"mcp"\|"skill","cap_id","allowed"}`；改动会让现有会话的能力解析失效 |
| GET | `/api/plugins` | 前端插件清单（`plugin.yaml` 解析结果：name / type / tools / src，来源目录与解析错误） |
| GET | `/api/plugins/asset?name=&path=` | 读取某个插件在 manifest 里声明过的 JS / CSS 资源（路径只能取自预校验清单，`..` / 绝对路径请求不到） |
| GET | `/api/capabilities/workspace/mcp` / `/skills` | 仅 admin：列出当前工作区的 MCP / 技能定义（`env`/`headers` 脱敏，技能正文不回显） |
| POST | `/api/capabilities/workspace/import-one` | 仅 admin：`{"kind":"mcp"\|"skills","name":"...","path":"<SKILL.md 路径>"}`；把能力面板上点击的单个条目转入工作区库并生成 v1，卡片随后显示「工作区数据库 · v1」 |
| POST | `/api/capabilities/workspace/import` | 仅 admin：`{"kind":"mcp"\|"skills"}`，把工作区 `.agents` 定义批量导入工作区库（按名去重），返回 `{added, skipped, errors}` |
| POST | `/api/capabilities/workspace/toggle` | 仅 admin：`{"kind","id","enabled"}`；切换生成新版本并让该工作区缓存失效 |
| DELETE | `/api/capabilities/workspace/{kind}/{id}` | 仅 admin：删除工作区能力及其全部版本 |
| GET | `/api/capabilities/workspace/{kind}/{id}/versions[/{version}]` | 仅 admin：版本列表 / 单个快照（MCP 配置脱敏，技能返回 `body`） |
| POST | `/api/capabilities/workspace/{kind}/{id}/rollback` | 仅 admin：`{"version":N}`；创建新版本指向旧内容，历史保留 |
| POST | `/api/workspaces/{id}/activate` | 切换当前工作区 |
| GET | `/api/sessions` | 按工作区分组的会话列表 `{ groups, active_workspace_id }`；每个会话额外带 `running` 标志（当前 Agent 是否正在运行，来自内存状态） |
| POST | `/api/sessions` | 在**当前工作区**新建会话，body 可选 `{"title":"..."}` |
| PUT | `/api/sessions/{id}` | 重命名 `{"title":"..."}`（trim 后 1–80 字），返回更新后的 SessionMeta |
| DELETE | `/api/sessions/{id}` | 删除会话（`session` / `events` / `messages` / `message_blob` / `compaction_block` / `compaction_ref` 六张表的对应行）；运行中会先中断并等待收尾 |
| POST | `/api/sessions/{id}/fork` | 从某一轮结尾派生新会话 `{"at_seq":N,"title":"..."}`（都可省略，缺省取最近一次 `agent_end`）；只能锚在 `agent_end` 上，运行中的半截转录不会被复制 |
| GET | `/api/sessions/{id}/events?since=N` | SSE：先回放 seq > N 的历史，再推实时事件 |
| POST | `/api/sessions/{id}/prompt` | 发送任务 `{"text":"..."}`，异步执行 |
| POST | `/api/sessions/{id}/approve` | 审批 `{"request_id":"...","allow":true}`，返回 `{"ok":<是否命中待审批>}` |
| POST | `/api/sessions/{id}/answer` | 回答 `ask_user_question`：`{"request_id":"...","answers":[{"id":"...","selected":["..."],"custom":"..."}]}`，返回 `{"ok":<是否命中待回答问题>}` |
| POST | `/api/sessions/{id}/cancel` | 中断当前运行 |
| POST | `/api/sessions/{id}/acp/takeover` | ACP 接管 `{"task":"...","images":[...]}`（`task` 可省略则用最近一条用户请求，纯图片时用默认提示）：启动已配置的外部 ACP agent 的 stdio 子进程接管一轮；未启用 / `acp_command` 为空 / 会话正在运行均 400，过程走 SSE `acp_*` 事件，结论并入 `messages` |
| GET | `/api/search/sessions?q=&workspace=&limit=&fields=&exclude=` | 跨会话全文搜索：`q` 必填（空则返回空集），按 `session_owner` 收窄（admin 也看不到别人的会话），可限定工作区 / 字段（`title`/`prompt`/`response`/`thinking`/`tool_call`/`tool_result`）/ 排除会话 / 限制条数；返回 `{query, items:[{session_id, title, field, seq, segments, ...}], docs, complete}` |
| GET | `/api/sessions/{id}/search?q=&limit=&fields=` | 单会话全文搜索：先 `find_session` 校验归属；返回形状同跨会话接口（不含会话分组） |
| GET | `/api/sessions/{id}/diffs` | 该会话的全部 diff 事件 |
| GET | `/api/sessions/{id}/export` | 导出会话转录为 Markdown 附件下载（`Content-Disposition: attachment`，文件名 `rcode-<标题>.md`） |
| GET | `/api/sessions/{id}/context-stats` | 上下文统计：窗口压力、provider token 明细、消息构成、逐请求趋势、工具 token 排行、压缩历史；`tiered` 模式额外含原始 transcript / 已卸载结果 / T1·T2·T3 块（按需计算，无额外存储） |
| GET | `/api/memory?session=` | 当前身份可见的记忆：工作区作用域 + 全局作用域两组列表 |
| DELETE | `/api/memory/{id}?session=&scope=` | 删除一条记忆（按 scope 路由到对应库） |
| POST | `/api/memory/promote` | 把一条工作区记忆复制进全局库 `{"id":"...","session":"..."}`（`session` 缺省时用当前活动工作区）；返回 `{created, memory}`，title + content 已存在时 `created:false` |
| GET | `/api/workspace/tree?path=` | 单层目录列表（省略 `path` 为根目录；展开目录时按 `path` 懒加载，目录优先排序，每层最多 600 项、忽略常见构建目录）。前端默认全部折叠 |
| GET | `/api/workspace/file?path=` | 文件内容预览（上限 512 KiB，UTF-8） |
| GET | `/api/workspace/search?q=&mode=` | 工作区搜索（**文件**搜索，与会话全文搜索不同）：`q` 必填，`mode` 取 `name`（默认，按路径 / 文件名）或 `content`（再 grep UTF-8 文本内容；其它值 400）；返回 `{root, items:[{path, name, match}]}`，按路径排序、最多 600 条，跳过文件树忽略目录与 >512 KiB 文件 |
| GET | `/api/workspace/download?path=` | 下载工作区文件（≤512 KiB）：附件下载，文件名 RFC 5987 编码（非 ASCII 可存活），Content-Type 按扩展名推断 |
| POST | `/api/workspace/upload/init` | `{"path","total_chunks","overwrite"}` → `{"upload_id","chunk_size"}`（默认 2 MiB）；临时文件落 `<工作区>/.rcode/uploads/`，不在文件树可见；每次 init 顺带清扫 24h 前的残留 |
| POST | `/api/workspace/upload/chunk?upload_id=&chunk_index=` | 原始 body 为一个分片，客户端**顺序**发送，服务端追加写同一临时文件 |
| POST | `/api/workspace/upload/complete` | `{"upload_id"}`；校验分片齐全后原子改名入位（跨盘降级 copy+delete） |
| POST | `/api/workspace/upload/abort` | `{"upload_id"}`；丢弃会话并删临时文件 |
| POST | `/api/workspace/mkdir` | `{"path"}`；建目录（含缺失父目录），已存在则报错 |
| POST | `/api/workspace/delete` | `{"path"}`；删文件或**递归**删目录，前端已二次确认；路径不存在时静默成功（幂等），禁止删工作区根 |
| POST | `/api/git/*` | Git 面板后端：`status` / `diff` / `log` / `show`（单次提交的文件级明细，`?sha=<提交>`，基于 `--numstat` + `--name-status`）/ `branches` / `amend-check` 为只读；`stage` / `commit` / `push` / `fetch` / `pull` / `stash` / `stash-pop` / `checkout` / `create-branch` / `discard` / `generate-message` / `head-message` 为变更操作。push 可选 `{"remotes":["origin","gh"]}` 多选：逐个推送并返回 `{ok, results:[{remote, ok, message}]}`，缺省时沿用上游 / 默认 remote |
| GET / POST | `/api/bench/datasets` | 评测数据集列表 / 上传（`{"filename","data_b64"}`，base64 编码的 xlsx，≤16 MiB） |
| GET / DELETE | `/api/bench/datasets/{id}` | 数据集详情（含全部用例） / 删除（连带用例） |
| GET | `/api/bench/datasets/{id}/export` | 导出数据集为 xlsx（可编辑后重新上传） |
| GET | `/api/bench/datasets/template` | 下载带表头与判分说明的空白评测集模板 xlsx |
| GET / POST | `/api/bench/runs` | 运行列表 / 启动评测（`{"dataset_id","models":[{"registry_id"}],"variants":[{"label","pins":[{"kind","id","version"}]}],"name"}`，均可省略用默认；每个模型×变体组合生成一条运行，后台串行执行） |
| GET / DELETE | `/api/bench/runs/{id}` | 运行详情（含逐用例结果与用量） / 删除（连带结果） |
| GET | `/api/bench/runs/{id}/export` | 导出单次运行报告 xlsx（概览 + 逐用例详情） |
| PATCH | `/api/bench/results/{id}` | 人工判分 `{"passed":bool,"note":"..."}`（该结果转为 manual） |
| POST | `/api/bench/compare` | `{"run_ids":[...]}`：`"preview":true` 返回页内对比 JSON（通过率 / tokens / 耗时 / 能力版本差异），否则导出多运行对比 xlsx（≥2 条） |
| GET | `/api/bench/models` / `/api/bench/capabilities` | 运行对话框数据源：可用的启用模型（不含 API Key） / 带版本历史的技能与 MCP 清单（密钥脱敏） |

错误返回 `400 {"error":"..."}`；开启登录后未登录访问受保护 API 返回 `401`（前端弹登录遮罩），已登录但越权（普通用户访问 admin 接口 / 跨用户访问会话）返回 `403`。SSE 回放结束后会推一个**不写入 `events` 表**的控制事件 `replay_end`，其 `payload.running` 告诉前端当前是否仍在运行；心跳 15 秒一次。

### 事件类型

每条事件是 `events` 表的一行，广播/回放时序列化为 `{ "seq": u64, "ts": i64, "type": string, "payload": object }`。`seq` 在每个会话内单调递增（主键 `(session_id, seq)`），前端用它去重。

| type | 来源 | 主要 payload |
| --- | --- | --- |
| `session_created` | api | `title`, `workspace` |
| `user_message` | session | `text`, `provider`, `model` |
| `status` | session | `state` (`running`/`idle`/`retry`), `text` |
| `agent_start` / `turn_start` / `turn_end` | AgentEvent | — / — / `pending` |
| `message_start` / `message_end` | AgentEvent | `kind`, `text`, `json`, `model`（助手消息的生成模型，其余为 null） |
| `message_delta` / `thinking_delta` | AgentEvent | `delta`, `index`；`thinking_delta` 另带 `model`（实际流式的模型） |
| `tool_start` | AgentEvent | `id`, `name`, `args`（模型可填一句 `reason` 说明用途，仅展示、执行前剥离） |
| `tool_update` | AgentEvent / GuardedTool | `id`, `partial` |
| `tool_end` | AgentEvent | `id`, `name`, `result`, `is_error`, `duration_ms` |
| `approval_request` | GuardedTool | `request_id`, `tool_call_id`, `tool_name`, `reason`, `purpose`（模型填写的一句用途说明，可空）, `args` |
| `approval_resolved` | GuardedTool | `request_id`, `tool_call_id`, `tool_name`, `allow`, `reason` |
| `todo_update` | interaction（todo_write） | `todos`（`[{content, status}]`，status ∈ pending / in_progress / completed；整表替换） |
| `question_request` | interaction（ask_user_question） | `request_id`, `tool_call_id`, `questions`（`[{id, question, header, options, multi_select}]`） |
| `question_resolved` | interaction（ask_user_question） | `request_id`, `tool_call_id`, `answers`（`[{id, selected, custom}]`）, `reason` |
| `diff` | GuardedTool | `tool_call_id`, `diff`（`path`/`before`/`after`/`lines`/`added`/`removed`） |
| `agent_end` | AgentEvent | `message_count`, `stop_reason`, `reason`（非空时前端显示一条结束说明；覆盖 error/abort/max_tokens/空回复+工具失败）, `tool_failures` |
| `error` | session / AgentEvent | `message` |
| `cancelled` | session | `text` |
| `agents_loaded` | capabilities（Agent 构建时） | `skills`, `mcp_tools`, `mcp_servers`（含连接状态/错误）, `errors` |
| `compaction` | session（自动压缩成功时） | `compacted`, `before_tokens`, `after_tokens`, `strategy`（`mask` / `summary` / `truncate` / `handoff`，或 `tiered` 模式的 `tier1` / `tier2` / `tier3`）, `handoff_id`（仅 handoff 层有值）（结构化记录，供上下文统计面板读取；同一时刻另有一条人类可读的 `status`） |
| `forked` | api（会话分支） | `from`（源会话 id）, `title`, `at_seq`, `messages`（复制进新会话的消息条数） |
| `subagent_started` / `subagent_finished` | subagent 工具 | `subagent_started`: `run_id`, `name`, `description`, `task`, `depth`；`subagent_finished`: `run_id`, `name`, `ok`, `reason`, `session_id`（子会话 id）, `title`, `duration_ms`, `tool_calls`, `summary`。两条都必须在 `EVENT_KINDS` 里注册，否则父会话看不到子 agent 卡片 |
| `memory_saved` / `memory_recalled` / `memory_deleted` | memory 工具 / session 自动召回与总结 | `memory_saved`: `saved[{id,title,kind,content}]`；`memory_recalled`: `count`, `titles`；`memory_deleted`: `id`。三条都必须在 `EVENT_KINDS` 里注册，否则时间线收不到 |
| `acp_started` / `acp_prompt` / `acp_finished` / `acp_failed` | ACP 接管（session.rs） | `acp_started`: `agent`（label）; `acp_prompt`: —；`acp_finished`: —；`acp_failed`: `message`。接管开始 / 提示已发 / 结束（结论并入上下文）/ 失败 |
| `acp_tool_start` / `acp_tool_update` / `acp_usage` / `acp_plan` / `acp_mode` | ACP `session/update` 翻译 | `acp_tool_start`: `id`, `name`, `args`, `kind`；`acp_tool_update`: `id`, `status`, `text`；`acp_usage`: `used`, `size`, `cost`；`acp_plan`: `entries`；`acp_mode`: `mode`。带 `acp_` 前缀与内置 agent 事件区分，前端渲染成独立轨迹 |

新增事件的完整改动清单见 [AGENTS.md](AGENTS.md)。

## 演示模式做了什么

`faux` 每次 prompt 会重置一个 5 步脚本，每一步对应一次 `stream_simple`：

1. `ls .` → 2. `read Cargo.toml` → 3. `write RCODE_NOTES.md`（触发审批 + diff）→ 4. 平台命令工具输出一行（触发审批）→ 5. 最终文本回复（含流式增量和代码块）。

它会真的读写工作区文件（`RCODE_NOTES.md`，已被 `.gitignore` 排除），所以能验证文件树、diff、审批、时间线的完整链路。切到 `openai` 后这些脚本不再生效，由真实模型决定调用哪些工具。

## 已知边界

- 只接了 OpenAI 兼容协议，未接 Anthropic 原生协议。
- 单进程、会话状态在内存中，默认监听 `0.0.0.0:7878`（可通过 `--host`/`--port` 或 `RCODE_HOST`/`RCODE_PORT`/`RCODE_ADDR` 调整）。
- 工具以宿主用户权限执行：Linux 有 Landlock 沙箱（内核不支持时默认降级为不隔离并打警告，`RCODE_SANDBOX=on` 可改成 fail-closed），**Windows / macOS 无沙箱**；Web 文件 API 做了路径穿越防护，但 Agent 工具本身使用执行环境自己的 `cwd`。
- 前端插件只是数据驱动的 JS/CSS 包（重新渲染工具调用输出），**没有原生插件体系**：不向 Rust 进程加载代码、不注册扩展点。
- `faux` 是确定性脚本，不是模型推理。
- 重试只在「首个模型事件之前」生效；流式中途失败不会重试（避免重复输出）。间隔是固定值，不读取服务端的 `Retry-After`。
- 会话恢复靠 `messages` 表；跨版本升级若 `AgentMessage` 结构变化，旧行可能被安全忽略（反序列化失败会退化为空上下文）。
- 压缩兜底到 handoff 时会丢弃整段历史、只留一条交接记录；该记录目前只写入 `handoff` 表，**还没有自动注入新会话**，需要人工在新会话里让它读取。
- `tiered`（分层折叠）模式**尚未在真实模型会话里跑过端到端**：节省比例、T2/T3 蒸馏质量与前缀缓存命中率都没有实测数据（代码有单元测试，设置页与统计面板改动只做过语法检查）。它是可选模式，默认仍是 `mask_summary`；切换后建议新建会话，在「统计」标签看分层折叠卡片确认卸载与折叠按预期发生。
- `tiered` 模式卸载到磁盘的原文在 `<工作区>/.rcode/blobs/`；`unload::prune_blobs` 能按会话保留最近 N 个目录，但当前没有自动调用——删除会话只清 DB 行，磁盘文件需要手动清理。
- 记忆的语义检索依赖外部 OpenAI 兼容 `/embeddings` 服务；不可用时退化为关键词匹配，召回质量会下降但不会报错。
- 设置面板是「整份列表提交」，多标签页同时保存会互相覆盖；改工作区路径后旧会话仍绑定创建时的路径。
- 旧的 `config.json` / `sessions/` 数据不自动迁移，首次建库从空开始。
- MCP 只接 stdio 与 Streamable HTTP 的 `tools/list` / `tools/call`；不支持旧版 HTTP+SSE，也未实现 resources / prompts / sampling。
- 子 agent 目前只有「全新上下文」一种委派形态：不继承父 agent 的对话历史（需要的信息由 `task` / `context` 参数显式交代），子 agent 内部不加载 MCP / 技能能力，委派深度实际只到 1 层；子 agent 的会话与父会话同工作区、同库，删除会话时各自独立。
- `.agents` 能力按会话缓存：每个会话各自与 MCP server 握手，多个会话会各自启动 stdio 子进程；改动配置后需在「能力」面板重新加载。
- 评测运行按「请求时刻」钉住模型与角色：运行中改设置不影响已创建的运行，但变体能力 pin 是**工作区级**的，pin 期间该工作区其它会话也会加载被切换的技能/MCP 版本（runner 串行执行 + 跑完自动恢复就是为此设计，请勿在同一工作区并发跑评测）。人工判分只记录通过/未通过与备注，不会重跑用例；计数口径是 `done = 全部已跑用例`、`failed = 判未通过`，待人工（`passed=NULL`）算进 `done` 但不算失败。
- 工作区搜索没有索引：每次搜索都重走一遍整棵树，最多返回 600 条命中；`content` 模式只读 ≤512 KiB 的 UTF-8 文本文件（二进制 / 超大文件只按文件名匹配），忽略目录与文件树同一份清单（`.git` / `.rcode` / `target` / `node_modules` 等），因此与 `grep` 的全局结果不会完全一致。
- Docker 镜像没有在 CI 里构建验证过，`docker/` 只提供 Dockerfile、compose 与构建脚本：容器内全局库是 `/data/config.sqlite`（`RCODE_HOME=/data`），若把 `/data` 挂成只读或无写权限会建库失败（镜像已把 `/data` / `/workspace` chown 给 uid 10001）。
- ACP 接管是**单向**的（外部 agent 跑完一轮把结果交回原会话，不支持双向会话同步）；结论压成单条交接说明（≤12 KB）写进 `messages`，过程写入原会话 `events`；单条 `session/update` 文本块 ≤64 KB，读文件回传 ≤512 KiB。需要目标 agent 支持 ACP v1（stdio），且命令在服务端可执行；Windows 上的 `.cmd` / `.bat` shim 经 `cmd.exe /C` 启动。ACP v1 没有标准模型/思考程度字段，只能靠 `{model}` / `{effort}` 占位符或 agent 自己的默认值。
- 语音输入需要本机有 tinyasr 的 WASM 与中文模型（`RCODE_TINYASR_DIR` → `<rcode>/web/tinyasr` → `<rcode>/../tinyasr`，均无则只能手动放置），首次使用才下载模型；浏览器需支持 `getUserMedia` / AudioWorklet / WASM。识别全程在浏览器，服务端只负责按白名单回传静态资源，**不做服务端语音识别**。
- 会话全文搜索的索引是增量派生物：首次搜索某个老会话会先补索引（受 `INDEX_BATCH_ROWS` 批量限制）；索引重建版本升级时为整库 `reset()`，旧命中暂时为空直到重建完成。短词 / 部分 CJK 词走限量扫描，`complete: false` 表示只覆盖了已索引部分，不等于没命中的不存在。

## 目录

```
src/
  main.rs       启动、配置装配、会话恢复、axum 绑定（--host/--port 解析）
  desktop.rs    Tauri 桌面入口（--features desktop），内嵌同一个 axum 服务
  server/
    api.rs      REST + SSE 路由、静态资源与 asset_version、审批/提问/分支/记忆等 handler
    auth.rs     票据、密码、CAS / LDAP / OAuth2 客户端
    plugins.rs  前端插件发现：plugin.yaml 解析、路径校验、资源读取
  storage/
    protocol.rs WireEvent / 配置 / 请求响应结构体、默认值与 clamp（含 AcpConfig / AcpAgentConfig）
    store.rs    两个 SQLite 库：全局配置与工作区数据（session/events/messages/memory/handoff/卸载原文与折叠块/搜索索引/能力版本）
    events.rs   EventBus、ApprovalBroker、QuestionBroker、ToolTimings
    search.rs   会话全文搜索：events 增量派生的 FTS5 索引、折叠比对、摘录分段、跨会话/会话内查询
  agent/
    session.rs      Agent 构建、连接超时 watchdog、失败分类与可配重试、事件映射、取消、上下文恢复、压缩入口（tiered 模式在构建 Agent 前重建视图并跑节拍判定）
    compaction.rs   上下文压缩：mask_summary 四层与 tiered 分层折叠（判定、mNNNNN refs、分段摘要、T2/T3 蒸馏、视图渲染）
    unload.rs       L0 到达即卸载：message_blob 落库 / 大文件导出、[unloaded …] 指针、context_retrieve 工具
    nudge.rs        增长节拍判定、可折区间与保留尾部选择、折叠基线状态
    ratelimit.rs    按模型的调用频率闸门（最小间隔 + 每分钟令牌桶，排队可取消）
    search_tools.rs 免密钥 web_search / web_fetch（多引擎兜底、正文提取、SSRF 防护、代理）
    session_search.rs  session_search 工具：本工作区会话历史全文检索（工作区 / 本会话两种 scope）
    acp.rs          ACP v1 client：外部 agent stdio 子进程接管、session/update 转事件、授权/文件读写反弹、交接说明
    tools.rs        GuardedTool、平台命令工具（含 Windows 输出解码）、shell 别名、审批门、diff 快照、卸载钩子、工具调用 reason 字段
    lookup_tools.rs 自带的 grep / find / ls（rpi-tools 1.5.0 已移除这些工具）
    edit_tool.rs    自写 edit 工具：行区间替换、expectedOccurrences、详细失败诊断
    edit_diff_util.rs  edit 相关的 diff 辅助
    interaction.rs  内置 todo_write / ask_user_question 工具（事件广播 + 提问等待）
    memory.rs       memory_save / memory_search / memory_delete 三个工具与两个作用域
    memory_embedding.rs  记忆语义向量（OpenAI 兼容 /embeddings，失败退化为关键词）
    capabilities.rs 统筹装配（提示词片段 + 额外工具 + 静态报告）
    skills.rs       .agents/skills 发现、frontmatter 解析、load_skill 工具
    mcp.rs          .agents/mcp.json 解析、stdio/HTTP JSON-RPC 客户端、MCP 工具适配
    faux.rs         离线演示脚本
  bench/
    mod.rs        评测模块入口
    dataset.rs    xlsx 数据集解析与导入（中英文表头、判分方式归一化）
    runner.rs     评测执行：按用例建会话、自动批准、单例超时、收集用量与判分；模型×变体批次调度（串行、版本 pin 应用/恢复）
    judge.rs      四种判分：contains / regex / exact / manual（异常自动转人工）
    snapshot.rs   能力（技能/MCP）快照与版本 pin：内容指纹定位恢复点，跑完恢复原状
    export.rs     xlsx 报告：数据集模板 / 数据集导出 / 单运行报告 / 多运行对比
  context_stats/
    context_stats.rs  上下文统计：messages 的 provider 用量 + 估算、events 的 compaction 历史，tiered 模式再读折叠块与卸载量 → 统计面板 payload
  workspace/
    workspace.rs  路径安全、文件树、文件预览、diff 生成、下载/新建/删除、分片上传
    git.rs        Git 面板后端（固定参数数组调 git，不走 shell；只读 + 日常变更操作）
  export/
    export.rs     会话导出：AgentMessage 流 → Markdown 转录、文件名与 Content-Disposition
  sandbox/
    sandbox.rs    Linux Landlock shell 沙箱（自重启 helper + RCODE_SANDBOX 模式）
web/
  index.html
  core/     core.js（状态 / 工具 / 轨迹 trace 助手）、login.js、voice.js（端侧 tinyasr 语音输入）、app.js（入口 + 文件拖拽引用）、style.css
  render/   markdown.js（渲染 + mermaid + 表格导出 Excel）、transcript.js（消息流与事件）
  tinyasr/  worker.js（tinyasr WASM 识别 Worker；WASM/模型运行时外部读取）
  feature/  panels.js（检查器外壳：标签可见性 / switchTab / 任务 / 变更）、sessions.js、search.js（侧栏会话全文搜索）、settings.js（设置外壳：标签 / 字段 / 通用表单）、layout.js、plugins.js
    panels/    timeline.js（时间线）、files.js（文件树 / 预览 / 上传 / 搜索）、capabilities.js（能力）、context.js（统计 + 记忆）、git.js + git-dialogs.js（Git）、bench.js（评测）
    settings/  list.js（模型 / 工作区 / 角色表格 + 弹窗编辑器）、auth.js（登录页 + 站点图标）、capabilities.js（MCP / 技能 / 授权）、versions.js（版本历史）
  vendor/   mermaid.min.js（内嵌 UMD 库，不参与 asset_version 的 hash）
docker/
  Dockerfile    两阶段构建（rust 编译 → node 运行，非 root，healthcheck）
  compose.yml   编排：/data 数据卷、/workspace 工作区卷、RCODE_SANDBOX 透传
  build.sh / build.bat  构建镜像脚本
```

对外 URL 仍是扁平的（`/core.js`、`/panels.js`…），目录只是源码组织；新增文件要同步 `api.rs` 的路由与 `asset_version()` 的数组。

后续开发规范（不变量、扩展步骤、历史坑）见 [AGENTS.md](AGENTS.md)。

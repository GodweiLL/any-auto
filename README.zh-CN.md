# any-auto（Antigravity 2.0 桌面端增强版）

基于开源项目 [jjyr/any-auto](https://github.com/jjyr/any-auto)（MIT License）针对 **Antigravity 2.0 桌面端（Antigravity App）+ Auto 模式** 做了专项补全与修复，开箱即可让 AI 自动帮你审查并放行权限申请，告别 Auto 模式下反复弹窗点 Allow，同时**无需开启危险的 Turbo 裸奔模式**。

---

## 工作原理

```text
Antigravity 2.0 发起工具调用
          │
     PreToolUse Hook (any-auto hook)
          │
  1. 命中硬黑名单（rm -rf /、rm -rf ~、删 .git 等）? ── yes ──▶ deny（0ms 直接硬拦）
          │ no
  2. Auto 模式本身不弹窗的操作（沙箱内命令 / 工作区内非敏感文件写入 / 只读与内部调度）?
          │ yes（review_scope = "prompts_only"）──▶ allow（0ms 直通，不调模型、不耗 Token）
          │ no（仅真正会弹窗的操作：出沙箱 BypassSandbox=true、工作区外/敏感路径读写、MCP 等）
  3. 交由独立 AI 审批会话（复用你自己的 Antigravity 账号，无需第三方 API Key）
          │
     输出结构化风险分类（risk / authorization / policy）→ 确定性策略引擎裁决：
       • 安全 / 已授权          ──▶ auto_approve（自动放行，无弹窗）
       • 明确禁止 / 高危破坏    ──▶ deny（直接拦截并告知 Agent）
       • 灰区 / 需人工拍板      ──▶ force_ask（仅此类才弹窗问你本人）
```

### 相比上游 `jjyr/any-auto` v0.5.5 的核心补齐

1. **适配最新 `decision: "auto_approve"` 协议**：不再依赖老版本把 Antigravity 强制改成 Turbo（`always-proceed`）并关掉终端沙箱；直接在 **Auto** 或 **Request Review** 模式下静默自动放行，同时保留终端沙箱与你的显式 Deny 规则。
2. **修复桌面端安装漏写 `hooks.json`**：运行 `any-auto install --agents agy-desktop` 时同时注册 Sidecar 和 `~/.gemini/config/hooks.json`，且卸载时安全处理共享 `hooks.json`。
3. **修复 Antigravity 2.0 日志路径与首步鉴权证据**：同时兼容 `transcript.jsonl` 和 `transcript_full.jsonl`（优先读 `transcript_full.jsonl` 防截断），并在首步日志尚未落盘时回退使用宿主传入的 `lastUserInput`，彻底消除误拦 `IncompleteEvidence`。
4. **补全 Antigravity 2.0 新工具名与顶层 `cwd`**：
   - 将 `read_file`、`update_focus`、`update_steps`、`ask_question`、`list_resources`、`read_resource` 等高频无害工具纳入 0ms 快速通道；
   - 对 `read_file` 增加**敏感凭证路径护栏**（读取 `.env`、`~/.ssh`、`~/.aws`、`~/.kube`、`~/.config/gh`、`~/.gemini/config`、`*.pem`/`*.key` 等文件时不走快速放行，强制送 AI 评审）；
   - 正确读取 `write_file`/`edit_file` 的 `Path` 参数、补全 `mcp(server/tool)` 与 `read_file/write_file` 权限覆写格式、并自动读取顶层 `cwd`。
5. **修复 macOS 桌面端 GUI 环境下找不到 `agy` CLI**：自动回退搜索 `~/.local/bin`、`~/.gemini/antigravity-cli/bin`、`/opt/homebrew/bin`、`/usr/local/bin`。
6. **支持灰区与证据不完整优雅降级弹窗（`uncertain_decision = "force_ask"`）**：明确危险（`prohibited`/`critical`）仍硬拦 `deny`，拿不准的高危操作或超大脚本截断（`incomplete_evidence`）弹窗由人拍板，不把正常开发任务直接卡死。
7. **常驻 `agy` `stream-json` 管道（审批提速 6 倍、消除冷启动超时）**：上游每次审批都会重新启动一个 `agy -p` 进程（内嵌语言服务器冷启动 ~10s，导致首审两轮 ~27s 必超 24s 阈值、后续每轮 ~15s）。本版本改用 `agy --input-format stream-json --output-format stream-json` 常驻会话，首审仅需一次启动（~11-12s），后续每次热审批仅 **~2-3 秒**，同时实时监听 `step_update` 禁止审批模型越权调用工具，并在 daemon 退出时自动清理子进程。
8. **Shell 语义级脚本检查（修复 `python3 -c` / `grep` / `wc` 误拦与 4KB 截断）**：按 Shell 引号与解释器语义精准识别真正被执行的脚本（不再把 `python3 -c` 内联字符串或 `grep`/`wc`/`git` 参数里的 `.py`/`.sh` 误判为缺失脚本），将单脚本读取上限从 4KB 提升至 16KB 并对同命令链去重。
9. **支持 Antigravity 2.0 子 Agent（Subagent）鉴权继承与防误熔断**：子 Agent 自身日志不含 `USER_EXPLICIT` 消息时自动通过 `rootConversationId` 安全继承同 `brain/` 目录下主会话的用户指令作为授权证据；同时交互式 `force_ask` 弹窗不再计入 3 次连续硬拒熔断计数，避免正常弹窗把后续写文件/只读命令锁死。
10. **按需审批（`review_scope = "prompts_only"`）与仅 Auto 模式开关（`only_in_auto_mode = true`）**：
    - 沙箱内命令（`BypassSandbox != true`，经黑名单检查后）、工作区/artifact/`/tmp` 内非敏感文件写入、以及子 Agent 协作与 UI 工具全部 **0ms 直通**（返回 `allow` 交给 Antigravity 原生 Auto 策略，不调 AI、不耗 Token）；
    - 只有 Auto 模式下**真正会触发权限申请的操作**（`BypassSandbox: true` 出沙箱命令、工作区外或 `.env`/`~/.ssh` 等敏感路径读写、`call_mcp_tool` 等）才会调用 AI 审批；
    - 配置 `only_in_auto_mode = true` 后，只要宿主上报非 Auto 模式（或在 `agy` CLI 的 `settings.json` 中切为非 Auto 模式）自动 0ms 直通跳过 AI 审批。注：当前 Antigravity 桌面端（`v2.38.0`）的 `PreToolUse` 协议尚未向 Hook 透传当前选中的权限预设字段，一旦官方协议支持将自动生效；桌面端若临时切到 Request Review 且希望完全人工点按，可直接将 `~/.gemini/config/hooks.json` 中 `any-auto.enabled` 改为 `false`。

---

## 三步极速安装（macOS / Linux）

### 第 1 步：一键安装

在终端运行：

```bash
curl -fsSL https://raw.githubusercontent.com/GodweiLL/any-auto/main/scripts/install-antigravity.sh | bash
```

> 如果你的网络访问 `raw.githubusercontent.com` 偶发重置，直接用 `git clone` 方式（同样会优先下载预编译二进制，无需安装 Rust）：
>
> ```bash
> git clone --depth 1 https://github.com/GodweiLL/any-auto.git /tmp/any-auto && bash /tmp/any-auto/scripts/install-antigravity.sh && rm -rf /tmp/any-auto
> ```

> 脚本会自动完成：
> 1. 下载对应平台（macOS ARM64/Intel、Linux）的预编译 `any-auto` 到 `~/.local/bin/any-auto`（若尚未发版则自动调用 `cargo` 本地编译）；
> 2. 检查并按需安装官方 `agy` CLI（用于复用你的 Antigravity 账号做审批，**不需要第三方 API Key**）；
> 3. 自动探测当前账号可用的高速模型（如 `gemini-4-hydrogen-low`）并生成推荐配置 `~/.config/any-auto/config.toml`（已有配置不会被覆盖）；
> 4. 注册 Antigravity 桌面端 Hook 与 Sidecar，并执行 `any-auto doctor` 自检。

如果你本地已 clone 仓库、想从源码构建：

```bash
git clone https://github.com/GodweiLL/any-auto.git
cd any-auto
./scripts/install-antigravity.sh --from-source
```

### 第 2 步：确认 `agy` CLI 登录状态（桌面端通常已自动复用）

在 macOS 上，`agy` CLI 通常会自动复用 Antigravity 桌面端的 Google 登录态。先运行以下命令验证：

```bash
agy models
```

如果能正常列出模型，说明已经就绪，无需额外登录！如果提示需要认证，运行一次 `agy` 在浏览器完成 Google 登录，登录成功后按两次 `Ctrl+D` 退出即可。

> **提速小贴士**：`any-auto config --edit` 中将 `model` 设为轻量高速模型（例如 `gemini-4-hydrogen-low`，可从 `agy models` 输出中查看）配合常驻 `stream-json` 会话，热审批仅需约 2~3 秒。

### 第 3 步：完全重启 Antigravity 桌面端

按 `Cmd + Q` 完全退出 Antigravity 桌面端再重新打开，使新注册的 `hooks.json` 与 Sidecar 生效。

> **重要**：Antigravity 的权限预设保持在 **Auto** 或 **Request Review** 即可，**不要开启 Turbo 模式**（Turbo 模式会跳过所有 `force_ask` 确认框）。

---

## 日常使用与排错

```bash
any-auto doctor          # 检查桌面端 Sidecar、hooks.json、agy CLI 是否全部就绪
any-auto logs -f         # 实时滚动查看每次审批决策（auto_approve / force_ask / deny）和 AI 理由
any-auto logs --limit 20 # 查看最近 20 条审批记录
any-auto stats           # 查看审批次数、平均耗时与 Token 消耗
any-auto daemon status   # 查看后台常驻审批守护进程状态
any-auto daemon restart  # 修改配置或排查异常时重启守护进程
```

### 可选：改用第三方 OpenAI 兼容接口或本地 Ollama

如果你不想用 `agy` CLI，可以运行 `any-auto config --edit` 修改 `~/.config/any-auto/config.toml`：

```toml
[agents.agy-desktop.approver]
provider = "openai"
request_timeout = 20
agy_allow_decision = "auto_approve"
uncertain_decision = "force_ask"

[agents.agy-desktop.approver.openai]
model = "你的模型名"
base_url = "https://你的接口地址/v1"
api_key = "你的API_KEY"
```

> 注：如果希望完全无人值守 / 严格失败即拒（例如配合 Turbo 模式），将 `uncertain_decision` 改为 `"deny"` 即可。

### 卸载

```bash
any-auto uninstall --all
```

卸载会安全移除 `~/.gemini/config/hooks.json` 中的 `any-auto` 条目与 Sidecar 配置，并停止后台守护进程，同时保留你的日志与个人配置。

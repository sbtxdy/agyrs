# agyrs configuration / 配置参考

Change the environment of the process **starting agyrs**, then restart it. Use `1` for on and `0` for off. Remove an override to restore the host default.
在**启动 agyrs 的进程**里配置，重启后生效。开关用 `1` 开启、`0` 关闭，移除覆盖值即可恢复宿主默认设置。

- **Antigravity** · Use the [installer options](../plugin/README.md) or the `mcpServers.agyrs.env` block in `mcp_config.json`. [New install defaults](../plugin/mcp_config.template.json) can differ from preserved settings.
  优先用安装参数，或编辑已安装的服务环境。升级时保留的配置可能与新装默认值不同。
- **CLI / custom MCP** · Set variables for that process. Hooks run separately from MCP. To share session history and discovery, set the same `AGYRS_PLUGIN_DATA` and `AGYRS_IPC_DIR` overrides in each process, including hooks.
  独立命令和自管服务按进程设值。钩子有自己的运行环境。自定义数据目录或 IPC 目录时，钩子、MCP 和需要复用会话的 CLI 应使用相同路径。

## MCP tool loading / MCP 工具加载

| Host / 宿主 | Enabled / 默认启用 | Eager / 常驻 | On demand / 按需加载 |
| --- | --- | --- | --- |
| Antigravity | 15 | 4 (`batch_search`, `apply_edits`, `read_slices`, `exec`) | 11 (incl. / 含 `quick_outline`) |

Run `agyrs schema --manifest` to inspect the version 2 tool manifest. `profiles.all` lists the default tools, `default_eager_tools` lists the preloaded tools and `tools` lists all 19 tools, including four optional job tools.
运行 `agyrs schema --manifest` 查看第 2 版工具清单。`profiles.all` 列出默认启用的工具，`default_eager_tools` 列出常驻工具，`tools` 列出全部 19 个工具，含 4 个可选的作业工具。

## Common overrides / 常用设置

To try static analysis only, run `$env:AGYRS_LSP_DISABLE = "1"` in a new PowerShell window and add `--no-ipc` to the CLI call, for example `agyrs diagnostics --no-ipc src/main.rs`. A resident server uses its own environment. To disable LSP there, set the variable before restarting that server.
要试用纯静态分析，在新的 PowerShell 窗口设置上述变量，再给 CLI 查询加 `--no-ipc`，避免复用已启动的语言服务。常驻服务读取自己的环境，需在服务启动前设置变量并重启。

| Variable / 变量 | Effect and default | 用途与默认值 |
| --- | --- | --- |
| `AGYRS_LSP_DISABLE` | `1` disables on-demand language servers and the Broker. Static reads remain available. Semantic edits need LSP. | 默认按需启动。设为 `1` 后仍可静态查询，无法做依赖语言服务的编辑，也会关闭 Broker。 |
| `AGYRS_INDEX_DISK_CACHE` | Full indexes and single-root call graphs use private disk snapshots by default. Explicit `1` also lets scoped searches reuse a full V2 snapshot. `0` disables both caches. | 默认在私有目录缓存完整索引和单根工作区的调用图快照。显式设为 `1` 后，限定范围的搜索也可复用已有的完整 V2 快照。设为 `0` 同时关闭两种缓存。 |
| `AGYRS_MAX_INLINE_BYTES` | UTF-8 limit, 1,024–65,536 bytes. Antigravity defaults to 10,200, generic clients to 9,800. Stay within your client’s limit. | 内联字节上限，取值 1,024–65,536。Antigravity 默认 10,200，通用客户端默认 9,800。请勿超过客户端限制。 |
| `AGYRS_READ_EXPAND` | With an explicit Antigravity limit above 24 KiB, `1` lets `read_slices` target 24 KiB and use the remaining space for a complete result. Defaults to on only with `AGYRS_OUTPUT_PROFILE=adaptive`. | 仅当 Antigravity 显式上限超过 24 KiB 时生效。设为 `1` 后，读取目标为 24 KiB，完整结果可用至显式上限。自适应模式默认开启，设为 `0` 可关闭。 |

Shell replies count the JSON-escaped request ID and protocol fields toward the inline limit. Use short IDs, especially at the 1 KiB minimum. If an ID leaves too little space for a receipt, the server rejects the request before starting or stopping a process. If even the rejection cannot fit with the original ID, it returns `id:null`. For a page retry, send the same `result_cursor` on the original connection with a shorter ID.

Shell 响应的内联预算包含 JSON 转义后的请求 ID 和协议字段。上限设为 1 KiB 时尤其建议用短 ID。若剩余空间不足以返回回执，服务会在启动或停止进程前拒绝请求。若拒绝消息带上原 ID 仍会超限，响应会使用 `id:null`。续页时若提示缩短 ID，请在原连接上用较短的 ID 重试同一个 `result_cursor`。

## Preverification

For a trusted, self-contained `node:test` check, add the following fields to an atomic MCP `apply_edits` request with `edits`. Use a resident server with write and execution access and a private data directory outside the workspace. Node.js must support `--permission` and `--test-isolation=none`. CI runs the full E2E suite on Node.js 26.

对可信、可独立运行的 `node:test` 检查，在含有 `edits` 的原子 MCP `apply_edits` 请求里加入以下字段。常驻服务需要写入和执行权限，私有数据目录应位于工作区外。Node.js 必须支持 `--permission` 和 `--test-isolation=none`。CI 使用 Node.js 26 运行完整 E2E。

```json
{
  "dry_run": true,
  "show_diff": true,
  "preverify": { "test": "check.mjs", "inputs": ["check.mjs", "settings.json"], "timeout_ms": 10000 }
}
```

Set `cwd` to the declared workspace root. In a Git checkout, use the repository root. Linked worktrees and submodules with a `.git` pointer file are unsupported.
请将 `cwd` 设为已声明的工作区根目录，Git 项目请使用仓库根目录。含 `.git` 指针文件的关联工作树和子模块暂不支持。

**Before starting MCP**, put an accessible, trusted standalone Node.js installation first on `PATH`. Preverification passed with Node.js 24.22.3 and 26.15.1 in standalone directories. For a bundled `node.exe` under `WindowsApps`, Windows may deny access to a parent directory. agyrs must hold handles to the executable and every directory along its path. If it cannot pin the first match, it stops without trying later entries.
**启动 MCP 前**，请将可正常访问的可信独立 Node.js 安装目录放在 `PATH` 首位。独立目录中的 Node.js 24.22.3 和 26.15.1 均已通过预验证测试。使用 `WindowsApps` 下的内置 `node.exe` 时，Windows 可能拒绝打开上级目录的句柄。agyrs 必须持有可执行文件和沿途各级目录的句柄。若无法固定首个匹配项，服务会停止预验证，不再尝试后续条目。

agyrs searches only absolute local drive directories for trusted external tools. Executables must be outside the project and have a single hard link. Tool paths cannot contain reparse points. The one supported alias is a singly linked `rustfmt.exe` symbolic link to `rustup.exe` in the same directory, using that literal relative target.
agyrs 只在带本地盘符的绝对目录中查找可信外部工具。工具必须在项目外，可执行文件只能有一个硬链接，路径中不得含重解析点。唯一支持的别名是 `rustfmt.exe` 以相对路径 `rustup.exe` 指向同目录的符号链接，链接入口和目标都只能有一个硬链接。

Include `preverify.test` in `inputs`. The test path must end in `.mjs`, fit within 240 bytes and use only ASCII letters, digits and `.-_/`. It cannot start with `-`. These extra restrictions apply only to the test path.
请在 `inputs` 中列出 `preverify.test` 指定的文件。测试文件路径必须以 `.mjs` 结尾，最多 240 字节，只允许 ASCII 字母、数字和 `.-_/`，且不能以 `-` 开头。其他输入文件不受这些额外限制。

List the unchanged test and its local dependencies using exact workspace-relative paths with forward slashes. Edit targets and rename destinations are included automatically. Use up to 24 ordinary, visible, non-ignored files, each at most 8 MiB. The two versions, resident request and evidence must fit 16 MiB. Avoid links, alternate streams and credential files. The timeout is per run (1–150 seconds, default 60), subject to the overall MCP deadline. Omit `verify`, `best_effort` and `plan_id`. Formatting requires both `format:true` and `preview_format:true`. Use Go or include the adjacent `rustfmt.toml` with an explicit edition for Rust.
用正斜线和磁盘上的准确拼写列出测试文件和本地依赖，路径相对工作区。测试文件必须保持不变。编辑目标和重命名目的地会自动计入。合计最多 24 个普通文件，单文件最多 8 MiB，前后两份内容、缓存请求和证据合计最多 16 MiB。请避开隐藏或忽略路径、链接、备用数据流和凭据文件。每次测试超时为 1–150 秒，默认 60 秒，整个请求还受 MCP 总时限约束。省略 `verify`、`best_effort` 和 `plan_id`。需要格式化时同时传 `format:true` 和 `preview_format:true`，仅支持 Go 和 Rust。Rust 需在输入中列出源文件同目录下明确指定 edition 的 `rustfmt.toml`。

The evidence JSON must fit within 10,000 bytes and leave at least 1,024 bytes free in the inline response budget. Setting `AGYRS_MAX_INLINE_BYTES=1024` prevents authorization. If the client supports a larger budget, adjust it and restart the server.
证据 JSON 最多 10,000 字节，内联响应预算还要额外留出 1,024 字节。把预算设为 1,024 字节将无法签发 `candidate_id`。如客户端支持更大的响应，可提高预算并重启服务。

Review the diff and both test summaries. The server runs the original and proposed bytes in separate private directories. Only a passing candidate with matching test coverage receives a single-use `candidate_id`. An existing failure can be fixed. Empty, skipped-only or incomplete runs cannot authorize a write. The evidence covers only the listed inputs and the trusted test.
服务在两份独立私有目录中分别测试原始内容和候选内容。核对差异和两组测试摘要。允许修复已有失败，只有测试集合一致且候选通过才返回一次性 `candidate_id`。零执行、全部跳过或报告不完整都不能授权写入。结论只覆盖声明的文件和本次可信测试。

Windows removes staged input files when their last handle closes. An abrupt server exit can leave empty private directories. A cleanup error during a run prevents authorization.
Windows 在最后一个句柄关闭时移除暂存输入文件。服务异常退出可能留下空的私有目录。正常运行时若清理失败，不会签发提交凭据。

To commit, send only `candidate_id` with the same `cwd` and `session_id` to the same server within five minutes. The server checks the inputs and commits the tested bytes without formatting or testing again. Repeat the preview if anything changed or the cache entry expired. Use `checkpoint` for undo.
在五分钟内向同一服务提交，只传 `candidate_id` 和相同的 `cwd`、`session_id`。服务复核输入后直接写入已测试的字节，不会重复格式化或运行测试。输入变化或缓存失效时重新预览。如需撤销，使用 `checkpoint`。

Inspect `preverify.baseline` and `preverify.candidate` for test evidence. Top-level `verify_status` describes post-write verification only. A refused commit reports `expired` for an unavailable ticket, `blocked` for a lock timeout, or `stale` for changed inputs, workspace or Node. If you see `recovery_required`, inspect disk state before retrying.
两次测试证据位于 `preverify.baseline` 和 `preverify.candidate`，顶层 `verify_status` 只反映写入后验证。提交未通过时，`expired` 表示没有可用候选，`blocked` 包括等待锁超时，`stale` 表示输入、工作区或 Node 发生变化。若返回 `recovery_required`，请先核对磁盘状态再操作。

## Host-managed values / 宿主管理项

These defaults apply to a new unified Antigravity installation.
下表列出 Antigravity 统一版新装时的默认值。

| Variable / 变量 | Defaults / 默认值 | Scope / 作用 |
| --- | --- | --- |
| `AGYRS_HOST_PROFILE` | `antigravity` | Selects host defaults. Custom clients may also use `generic`. 宿主偏好不授予权限，自管服务也可选通用模式。 |
| `AGYRS_OUTPUT_PROFILE` | unset | Set `adaptive` to enable expanded reads under the conditions above. 可选 `adaptive`，按上表条件启用扩展读取。 |
| `AGYRS_SHELL_COMPACT_DEFAULT` | `1` | Compact Shell JSON. 紧凑输出。 |
| `AGYRS_SHELL_STRUCTURED_CONTENT` | `0` | `1` adds `structuredContent` to successful Shell results when both copies fit the inline limit. Fall back to `content` on errors or overflow. 开启后，成功响应在预算允许时另附结构化结果。工具报错或超出预算时请读取 `content`。 |
| `AGYRS_SHELL_REQUIRE_CWD` | `0` | Require absolute `cwd` when no root or fallback is usable. 无可用根目录或后备目录时要求绝对路径。 |
| `AGYRS_SHELL_SCRUB_ENV` | `0` | Filter inherited credential-like names. Antigravity can opt in with `-ScrubEnv`. 过滤子进程继承的疑似凭据变量，Antigravity 可用安装参数开启。 |

**Shell output and logs can contain secrets.** Review or redact them before sharing. The environment filter does not mask command output.
**命令输出和日志可能含有敏感信息。** 环境清洗不会替换输出中的凭据，外发前请检查并脱敏。

Shell output spills and temporary command scripts use `agyrs-shell` under the system temporary directory. The audit log uses `%LOCALAPPDATA%\agyrs-shell\audit.jsonl`, falling back to `agyrs-shell\audit.jsonl` under the temporary directory. These paths are independent of `AGYRS_PLUGIN_DATA`.
Shell 将需要转存的输出和临时命令脚本写入系统临时目录下的 `agyrs-shell`。审计日志写入 `%LOCALAPPDATA%\agyrs-shell\audit.jsonl`，未设置或留空 `LOCALAPPDATA` 时改用临时目录下的 `agyrs-shell\audit.jsonl`。这些位置不受 `AGYRS_PLUGIN_DATA` 影响。

Leave session and storage settings to the host unless you need to isolate a session.
通常由宿主管理会话和存储位置。需要隔离会话时再单独配置。

| Variable / 变量 | Resolution / 解析顺序 |
| --- | --- |
| `LOCALAPPDATA`, `USERPROFILE` | Local storage and user home. 本机存储及用户主目录。 |
| `AGYRS_SESSION_ID` | Explicit session identifier for checkpoint selection. 指定检查点所属会话。 |
| `AGYRS_IPC_DIR` | Defaults to `%LOCALAPPDATA%\agyrs\ipc`, then `agyrs-ipc` under the system temporary directory. Custom directories isolate discovery and invalidation. 默认使用本地应用数据目录，缺失时回退到系统临时目录下的 `agyrs-ipc`。自定义目录可隔离服务发现和失效通知。 |
| `AGYRS_PLUGIN_DATA` | Keep code caches, checkpoints and large query results in a private directory outside the workspace. Falls back to `PLUGIN_DATA`, then `%LOCALAPPDATA%\agyrs\data`. 用工作区外的私有绝对路径保存代码缓存、检查点和超出内联预算的查询结果。依次回退到 `PLUGIN_DATA` 和 `%LOCALAPPDATA%\agyrs\data`。 |

## Advanced settings / 高级设置

Configure these on the process that uses them.
请在使用这些设置的进程中配置。

| Owner / 归属 | Variable / 变量 | Purpose / 用途 |
| --- | --- | --- |
| MCP | `AGYRS_WORKSPACE` | Default root like `--workspace`. 默认工作区根目录。 |
| MCP / CLI | `AGYRS_SESSION_IPC`, `AGYRS_NO_IPC` | Enable server IPC like `--ipc` or bypass reuse like `--no-ipc`. 插件默认开启本地通信，独立调用可跳过复用。 |
| Edits | `AGYRS_READ_ONLY_DIRS`, `AGYRS_WRITABLE_DIRS` | Protect directories or grant specific existing roots. Separate absolute paths with `;` on Windows. 用分号分隔只读目录或额外可写目录，优先小范围授权。 |
| Edits | `AGYRS_ALLOW_OUTSIDE_CWD` | Off. Broadens edit and verification scope. Prefer `--writable-dir`. 默认关闭，会扩大编辑和验证目录范围，优先指定可写目录。 |
| Edits | `AGYRS_CHECKPOINT_MAX_BYTES` | Session checkpoint budget in bytes, 128 MiB by default (16 MiB–1 GiB). 会话检查点预算，按字节填写。 |
| Verification | `AGYRS_VERIFY_COMMANDS` | For single `exec` calls (including CLI), match the resolved workspace root and exact non-login Bash command without stdin, e.g. `{"D:/app":["cargo test"]}`. Explicit `verify_record` wins. 只自动记录匹配的单条命令，不主动执行命令，也不适用于 `exec_batch` 和 `job_start`。 |
| Index | `AGYRS_MAX_ENGINE_BYTES`, `AGYRS_WATCHER_IDLE_SECS` | Cache budget 512 MiB (16 MiB–4 GiB), idle watch release after 180 s. 缓存预算按字节填写，空闲监听回收时间填正整数秒。 |
| LSP | `AGYRS_LSP_RUST_BIN`, `AGYRS_LSP_TS_BIN`, `AGYRS_LSP_PYTHON_BIN`, `AGYRS_LSP_GO_BIN`, `AGYRS_LSP_CPP_BIN` | Override discovery with trusted executables. C/C++ requires an absolute path and stops on an invalid override. 默认自动查找，请只指定可信程序。C/C++ 必须用有效绝对路径。 |
| LSP | `AGYRS_LSP_START_TIMEOUT_SECS`, `AGYRS_LSP_QUERY_TIMEOUT_SECS` | Start 35 s (Rust 60 s, up to 90 s with progress), query 15 s. Overrides 1–120 s, subject to caller deadlines. 启动和查询可分别设为 1–120 秒，仍受调用方时限约束。 |
| LSP | `AGYRS_LSP_MAX_SERVERS`, `AGYRS_LSP_IDLE_TIMEOUT_SECS` | Resident pool 4 servers (1–16), idle timeout 600 s (5–86,400). 常驻服务数量与空闲超时。 |
| Shell | `AGYRS_BASH`, `AGYRS_SHELL_DEFAULT_CWD` | Git Bash path and fallback directory. 指定 Git Bash 路径和后备目录，调用时仍建议传绝对 `cwd`。 |
| Shell | `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES` | Per stream 16,384 bytes (1,024–65,536), Antigravity 10,200. Compact text also respects the inline cap. 每个输出流的预览上限，紧凑文本同时受内联预算限制。 |
| Shell | `AGYRS_SHELL_OUTPUT_ENCODING`, `AGYRS_SHELL_STRIP_ANSI` | Legacy decoding fallback defaults to system detection. ANSI escapes stripped by default. 旧编码默认自动判定，设后者为 `0` 可保留 ANSI 转义。 |
| Shell | `AGYRS_SHELL_PRESERVE_ENV` | Comma-separated exceptions during scrubbing. `ANTIGRAVITY_*` always stays out. 用逗号分隔清洗例外，不能放行 Antigravity 宿主变量。 |
| Shell | `AGYRS_SHELL_PATHCONV`, `AGYRS_SHELL_KEEP_WINDOWSAPPS_ORDER` | Enable MSYS path conversion or retain WindowsApps order. Both default off. `MSYS_NO_PATHCONV` can affect conversion when the first flag is unset. 默认关闭，可启用路径转换或保留 WindowsApps 顺序。 |
| Hooks | `AGYRS_STABLE_PREFIX_ONLY` | Omit the Git summary from startup snapshots. LSP detection status may still appear. Unset or invalid values default to on for subagents and off otherwise. 跳过启动快照中的 Git 分支、状态和日志，仍可能显示 LSP 检测结果。未设置或值无效时，子代理默认开启，主代理默认关闭。 |

## Experiments and migration / 实验与迁移

The workspace Broker defaults to off. Set the variable below to `1` to opt in. See [support boundaries](../specs/NON_GOALS.md).
工作区 Broker 默认关闭。按需开启，移除设置后重启即可回退。

| Variable / 变量 | When to use / 场景与回退 |
| --- | --- |
| `AGYRS_WORKSPACE_BROKER` | Enable on each resident instance to share the index and matching language servers on demand. Use the same real `cwd` and default IPC directory. 各常驻实例同时启用后可按需共享索引和配置匹配的语言服务器。请使用相同的真实工作区路径和默认 IPC 目录。目录链接可能让语言服务各自启动。 |

Set `AGYRS_WORKSPACE_BROKER=0` to disable sharing. Turning off the session listener alone (`AGYRS_SESSION_IPC=0` without `--ipc`) still allows Broker use over MCP stdio. `AGYRS_NO_IPC=1`, `AGYRS_LSP_DISABLE=1`, a custom IPC directory, or an explicit endpoint or token disables the Broker.
关闭共享请设 `AGYRS_WORKSPACE_BROKER=0`。仅关闭会话监听（设 `AGYRS_SESSION_IPC=0` 且不传 `--ipc`）时，MCP 标准输入输出调用仍可使用 Broker。设置 `AGYRS_NO_IPC=1`、`AGYRS_LSP_DISABLE=1`、自定义 IPC 目录或指定端点、令牌都会禁用 Broker。

- The Codex plugin is retired. Disable old plugin copies separately. Sync leaves the marketplace, cached plugin and private data untouched. For a manual MCP connection, remove `AGYRS_HOST_PROFILE=codex` and the `hook-codex` hooks. Unrecognized MCP clients use `generic`.
  Codex 插件已退役。请单独停用旧插件，同步不会清理旧市场、缓存副本或私有数据。手动连接 MCP 时移除上述专属配置和钩子，未识别的客户端将使用通用配置。
- Use bare tool names in CLI commands such as `agyrs schema inspect`. Remove the old `mcp__agyrs__` prefix and the obsolete `AGYRS_OUTPUT_DEDUP` and `AGYRS_CODEX_PATCH_RECEIPT` settings. To select a checkpoint session explicitly, use `AGYRS_SESSION_ID`. agyrs no longer reads `CODEX_THREAD_ID`.
  CLI 使用不带前缀的工具名，如 `agyrs schema inspect`。移除旧的 `mcp__agyrs__` 前缀和上述两项废弃设置。需要指定检查点会话时请设置 `AGYRS_SESSION_ID`，agyrs 已不再读取 `CODEX_THREAD_ID`。
- The retired `AGYRS_NATIVE_SCAN`, `AGYRS_INDEX_USN`, `AGYRS_INDEX_SHARED` and `AGYRS_NATIVE_WATCH` switches are ignored and should be removed from host configurations. Standard scanning, `notify` directory watching and snapshot validation apply automatically. Existing `index-usn` cursors are left intact.
  `AGYRS_NATIVE_SCAN`、`AGYRS_INDEX_USN`、`AGYRS_INDEX_SHARED` 和 `AGYRS_NATIVE_WATCH` 已退役，不应继续出现在宿主配置中。统一使用常规扫描、`notify` 目录监听、重扫恢复和文件校验，已有 USN 游标原样保留。
- Use `AGYRS_BASH` in place of its deprecated alias `AGYRS_SHELL_BASH`. Remove `AGYRS_SHELL_DIRECT_SPAWN` and use `program` with `args` for native execution. Retired `AGYRS_SHELL_RISKY` and `AGYRS_SHELL_REDACT_OUTPUT` have no effect.
  旧 Bash 别名请迁移到首选变量。移除已退役的 `AGYRS_SHELL_DIRECT_SPAWN`，需要直启时显式传入 `program` 和 `args`。另外两个已停用的开关不能放宽权限或隐藏输出。
- `AGYRS_HOT_RELOAD` and the `--hot-reload` / `--hot-reload-worker` arguments are retired. Plugin synchronization removes them from preserved host configurations. A running MCP process keeps serving until it exits, and a newly started session loads the replacement binary.
  `AGYRS_HOT_RELOAD` 以及 `--hot-reload` / `--hot-reload-worker` 参数已退役。插件同步会从保留的宿主配置中主动剥离它们。正在运行的 MCP 进程继续服务到自然退出，新会话加载替换后的二进制。
- Replace `repo_map` with `analyze(action:"task_context")`, then use `dep_graph` or `quick_outline` for details. The CLI equivalents are `agyrs analyze task_context`, `agyrs dep-graph` and `agyrs outline`.
  原 `repo_map` 调用先用 `task_context` 定位，再按需查依赖或源码大纲。
- Replace `job_write` and `interactive:true` with one-shot `stdin`. Use `ready.port` for service startup. With `wait_for_output`, each selected stream starts at its current end unless you supply a byte offset to read earlier output. Remove `ready.text`, `abort_on_text` and `abort_on_error`.
  任务启动时一次传入标准输入。等待端口用 `ready.port`。使用 `wait_for_output` 时，每条选中流默认从当前末尾开始等待。显式传入字节偏移可读取之前的输出。移除上述已退役的文本等待参数。
- Antigravity sync removes `job_write` and `repo_map` from mixed tool lists. If `--tools` contains only obsolete entries, default sync stops. Select supported tools in `mcp_config.json` before upgrading.
  Antigravity 同步会从混合工具名单中移除 `job_write` 和 `repo_map`。若 `--tools` 中只剩退役项，默认同步会中止。升级前请在 `mcp_config.json` 中选好可用工具。
- `job_list` includes finished jobs by default. Use `status:"running"` for active jobs. If it returns a cursor, pass its `result_cursor` alone on the same connection. For multi-job `job_wait` or `job_kill`, `by_input_order:true` means each item and any top-level status/flag array follow `job_ids` in order.
  作业列表默认包含已结束的作业。只看运行中的作业请传 `status:"running"`。有后续页时，在同一连接上仅传返回的 `result_cursor`。等待或终止多个作业时，若返回 `by_input_order:true`，按请求中 `job_ids` 的顺序对应结果项及可选的顶层状态/标志数组。
- `exec_batch` rejects `id`, `after`, `after_any`, `inputs`, `raw_file`, `finally`, `mutex`, `reserve_output_bytes` and `resume_id`. Use separate calls for dependent work and `log_read` for omitted output. Shells still expand `$OUT_*` and `$FILE_*` as ordinary variables. agyrs no longer supplies their values.
  批处理仅运行独立命令，上述旧字段会被拒收。依赖步骤请放在同一命令内或分次调用并显式传值。命令中的 `$OUT_*` 和 `$FILE_*` 按普通环境变量解析，可能为空。预览不全时凭 `log_id` 续读。
- Leave `AGYRS_IPC_ENDPOINT`, `AGYRS_IPC_TOKEN`, `AGYRS_SHELL_COMMAND_SCRIPT` and `AGYRS_SHELL_COMMAND_SOURCE` to the runtime.
  端点、令牌和命令传递变量由运行时管理，请勿写入共享配置或日志。

# agyrs configuration / 配置参考

Change the environment of the process **starting agyrs**, then restart it. Use `1` for on and `0` for off. Remove an override to restore the host default.
在**启动 agyrs 的进程**里配置，重启后生效。开关用 `1` 开启、`0` 关闭，移除覆盖值即可恢复宿主默认设置。

- **Codex** · [codex/mcp.json](../codex/mcp.json) forwards only the listed `env_vars` as overrides. Set these before starting Codex. Its `env` entries are fixed by the template.
  启动 Codex 前设置透传项。固定值由源模板管理，不要直接改生成的市场包。
- **Antigravity** · Use the [installer options](../plugin/README.md) or the `mcpServers.agyrs.env` block in `mcp_config.json`. [New install defaults](../plugin/mcp_config.template.json) can differ from preserved settings.
  优先用安装参数，或编辑已安装的服务环境。升级时保留的配置可能与新装默认值不同。
- **CLI / custom MCP** · Set variables for that process. Hooks run separately from MCP.
  独立命令和自管服务按进程设值。钩子有自己的运行环境。

## Common overrides / 常用透传项

To try static analysis only, run `$env:AGYRS_LSP_DISABLE = "1"` in a new PowerShell window and start the Codex CLI there. Close that window to discard the override.
想试用纯静态分析，在新开的 PowerShell 窗口运行上面的命令，再从同一窗口启动 Codex CLI。关掉该窗口后设置即失效。

| Variable / 变量 | Effect and default | 用途与默认值 |
| --- | --- | --- |
| `AGYRS_LSP_DISABLE` | `1` disables on-demand language servers and the Broker. Static reads remain available. Semantic edits need LSP. | 默认按需启动。设为 `1` 后仍可静态查询，无法做依赖语言服务的编辑，也会关闭 Broker。 |
| `AGYRS_INDEX_DISK_CACHE` | Private full indexes and single-root call graph snapshots use disk by default. `0` disables both. | 默认在私有目录缓存完整索引和单工作区调用图快照。设为 `0` 同时关闭两者。 |
| `AGYRS_MAX_INLINE_BYTES` | UTF-8 limit, 1,024–65,536 bytes. Codex 16,384, Antigravity 10,200, generic 9,800. An explicit value overrides read expansion. | 内联字节上限，取值 1,024–65,536。三种宿主的默认值见左列。显式指定后不再自动扩大读取上限。 |
| `AGYRS_OUTPUT_DEDUP` | In Codex adaptive mode, successful code results with metadata put the text in `structuredContent.text`. `0` also sends text in `content` when both fit. | Codex 自适应模式默认将带元数据的成功正文放在 `structuredContent.text`。`0` 允许预算充足时另附普通正文。 |
| `AGYRS_READ_EXPAND` | Codex adaptive `read_slices` targets 24 KiB and can fit a complete result up to 32 KiB. `0` disables expansion. | Codex 自适应读取软上限为 24 KiB，完整结果可扩到 32 KiB。`0` 关闭扩展。 |

## Host-managed values / 宿主管理项

These values are fixed in the Codex template. Values are **Codex / Antigravity** for new unified installs.
下表六项在 Codex 模板中固定。默认值按 **Codex / Antigravity** 排列，以新装统一版为准。

| Variable / 变量 | Defaults / 默认值 | Scope / 作用 |
| --- | --- | --- |
| `AGYRS_HOST_PROFILE` | `codex` / `antigravity` | Selects host defaults. Custom clients may also use `generic`. 宿主偏好不授予权限，自管服务也可选通用模式。 |
| `AGYRS_OUTPUT_PROFILE` | `adaptive` / unset | Use `adaptive` or omit it. 自管服务只接受自适应模式或不设。 |
| `AGYRS_SHELL_COMPACT_DEFAULT` | `1` / `1` | Compact Shell JSON. 紧凑输出。 |
| `AGYRS_SHELL_STRUCTURED_CONTENT` | `0` / `0` | `1` adds `structuredContent` to successful Shell results when both copies fit the inline limit. Fall back to `content` on errors or overflow. 开启后，成功响应在预算允许时另附结构化结果。工具报错或超出预算时请读取 `content`。 |
| `AGYRS_SHELL_REQUIRE_CWD` | `1` / `0` | Require absolute `cwd` when no root or fallback is usable. 无可用根目录或后备目录时要求绝对路径。 |
| `AGYRS_SHELL_SCRUB_ENV` | `1` / `0` | Filter inherited credential-like names. Antigravity can opt in with `-ScrubEnv`. 过滤子进程继承的疑似凭据变量，Antigravity 可用安装参数开启。 |

**Shell output and logs can contain secrets.** Review or redact them before sharing. The environment filter does not mask command output.
**命令输出和日志可能含有敏感信息。** 环境清洗不会替换输出中的凭据，外发前请检查并脱敏。

Codex also forwards the following identifiers and locations. Leave these to the host unless isolating a session.
以下身份和目录信息也由 Codex 透传，通常让宿主自动管理。

| Variable / 变量 | Resolution / 解析顺序 |
| --- | --- |
| `LOCALAPPDATA`, `CODEX_HOME`, `USERPROFILE` | Local storage, Codex cache and user home. 本机存储、Codex 缓存及用户主目录。 |
| `CODEX_THREAD_ID`, `AGYRS_SESSION_ID` | A valid thread ID wins over the session fallback. 有效线程 ID 优先，用于关联钩子和会话记录。 |
| `AGYRS_IPC_DIR` | Under `%LOCALAPPDATA%`, Codex uses `agyrs-codex\ipc`, Antigravity uses `agyrs\ipc`. Custom locations isolate discovery and peer invalidation. 两端使用各自默认目录，改用自定义目录会隔离服务发现和跨宿主失效通知。 |
| `AGYRS_PLUGIN_DATA` | Keep caches, checkpoints and spilled results outside the workspace. Codex defaults to `%LOCALAPPDATA%\agyrs-codex\data`. Other clients fall back to `PLUGIN_DATA`, then `%LOCALAPPDATA%\agyrs\data`. 用工作区外的独立私有绝对路径保存缓存、检查点和转存结果。 |

## Advanced settings / 高级设置

Configure these on the process that uses them. The managed Codex MCP template does not forward them.
受管 Codex MCP 模板不透传以下设置，请按作用对象配置。

| Owner / 归属 | Variable / 变量 | Purpose / 用途 |
| --- | --- | --- |
| MCP | `AGYRS_WORKSPACE` | Default root like `--workspace`. 默认工作区根目录。 |
| MCP / CLI | `AGYRS_SESSION_IPC`, `AGYRS_NO_IPC` | Enable server IPC like `--ipc` or bypass reuse like `--no-ipc`. 插件默认开启本地通信，独立调用可跳过复用。 |
| Edits | `AGYRS_READ_ONLY_DIRS`, `AGYRS_WRITABLE_DIRS` | Protect directories or grant specific existing roots. Separate absolute paths with `;` on Windows. 用分号分隔只读目录或额外可写目录，优先小范围授权。 |
| Edits | `AGYRS_ALLOW_OUTSIDE_CWD` | Off. Broadens edit and verification scope. Prefer `--writable-dir`. 默认关闭，会扩大编辑和验证目录范围，优先指定可写目录。 |
| Edits | `AGYRS_CHECKPOINT_MAX_BYTES` | Session checkpoint budget in bytes, 128 MiB by default (16 MiB–1 GiB). 会话检查点预算，按字节填写。 |
| Verification | `AGYRS_VERIFY_COMMANDS` | Auto-record exact non-login Bash checks without stdin, e.g. `{"D:/app":["cargo test"]}`. Explicit `verify_record` wins. 仅自动记录匹配的验证，不会主动执行命令。 |
| Index | `AGYRS_MAX_ENGINE_BYTES`, `AGYRS_WATCHER_IDLE_SECS` | Cache budget 512 MiB (16 MiB–4 GiB), idle watch release after 180 s. 缓存预算按字节填写，空闲监听回收时间填正整数秒。 |
| LSP | `AGYRS_LSP_RUST_BIN`, `AGYRS_LSP_TS_BIN`, `AGYRS_LSP_PYTHON_BIN`, `AGYRS_LSP_GO_BIN`, `AGYRS_LSP_CPP_BIN` | Override discovery with trusted executables. C/C++ requires an absolute path and stops on an invalid override. 默认自动查找，请只指定可信程序。C/C++ 必须用有效绝对路径。 |
| LSP | `AGYRS_LSP_START_TIMEOUT_SECS`, `AGYRS_LSP_QUERY_TIMEOUT_SECS` | Start 35 s (Rust 60 s, up to 90 s with progress), query 15 s. Overrides 1–120 s, subject to caller deadlines. 启动和查询可分别设为 1–120 秒，仍受调用方时限约束。 |
| LSP | `AGYRS_LSP_MAX_SERVERS`, `AGYRS_LSP_IDLE_TIMEOUT_SECS` | Resident pool 4 servers (1–16), idle timeout 600 s (5–86,400). 常驻服务数量与空闲超时。 |
| Shell | `AGYRS_BASH`, `AGYRS_SHELL_DEFAULT_CWD` | Git Bash path and fallback directory. 指定 Git Bash 路径和后备目录，调用时仍建议传绝对 `cwd`。 |
| Shell | `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES` | Per stream 16,384 bytes (1,024–65,536), Antigravity 10,200. Compact text also respects the inline cap. 每个输出流的预览上限，紧凑文本同时受内联预算限制。 |
| Shell | `AGYRS_SHELL_OUTPUT_ENCODING`, `AGYRS_SHELL_STRIP_ANSI` | Legacy decoding fallback defaults to system detection. ANSI escapes stripped by default. 旧编码默认自动判定，设后者为 `0` 可保留 ANSI 转义。 |
| Shell | `AGYRS_SHELL_PRESERVE_ENV` | Comma-separated exceptions during scrubbing. `ANTIGRAVITY_*` always stays out. 用逗号分隔清洗例外，不能放行 Antigravity 宿主变量。 |
| Shell | `AGYRS_SHELL_PATHCONV`, `AGYRS_SHELL_KEEP_WINDOWSAPPS_ORDER` | Enable MSYS path conversion or retain WindowsApps order. Both default off. `MSYS_NO_PATHCONV` can affect conversion when the first flag is unset. 默认关闭，可启用路径转换或保留 WindowsApps 顺序。 |
| Hooks | `AGYRS_CODEX_PATCH_RECEIPT`, `AGYRS_STABLE_PREFIX_ONLY` | Set the first to `0` to hide single-root patch success receipts. The second flag limits startup snapshots to stable fields, by default for subagents. 前者默认显示单根补丁成功提示，后者控制是否省略启动快照中的动态信息。 |

## Experiments and migration / 实验与迁移

Codex forwards the workspace broker switch. It defaults to off. Use `1` to opt in. See [support boundaries](../specs/NON_GOALS.md).
Codex 透传工作区 Broker 开关，默认关闭。按场景开启，移除设置后重启即可回退。

| Variable / 变量 | When to use / 场景与回退 |
| --- | --- |
| `AGYRS_WORKSPACE_BROKER` | Enable on both resident hosts to share the index and matching language servers on demand. Use the same real `cwd` and each host's default IPC directory. 两端同时启用后可按需共享索引和配置匹配的语言服务器。请使用相同的真实工作区路径和各自的默认 IPC 目录。目录链接可能让语言服务各自启动。 |

Set `AGYRS_WORKSPACE_BROKER=0` to disable sharing. Turning off the session listener alone (`AGYRS_SESSION_IPC=0` without `--ipc`) still allows Broker use over MCP stdio. `AGYRS_NO_IPC=1`, `AGYRS_LSP_DISABLE=1`, a custom IPC directory, or an explicit endpoint or token disables the Broker.
关闭共享请设 `AGYRS_WORKSPACE_BROKER=0`。仅关闭会话监听（设 `AGYRS_SESSION_IPC=0` 且不传 `--ipc`）时，MCP 标准输入输出调用仍可使用 Broker。设置 `AGYRS_NO_IPC=1`、`AGYRS_LSP_DISABLE=1`、自定义 IPC 目录或指定端点、令牌都会禁用 Broker。

- The retired `AGYRS_NATIVE_SCAN`, `AGYRS_INDEX_USN`, `AGYRS_INDEX_SHARED` and `AGYRS_NATIVE_WATCH` switches are ignored and should be removed from host configurations. Standard scanning, `notify` directory watching and snapshot validation apply automatically. Existing `index-usn` cursors are left intact.
  `AGYRS_NATIVE_SCAN`、`AGYRS_INDEX_USN`、`AGYRS_INDEX_SHARED` 和 `AGYRS_NATIVE_WATCH` 已退役，不应继续出现在宿主配置中。统一使用常规扫描、`notify` 目录监听、重扫恢复和文件校验，已有 USN 游标原样保留。
- Use `AGYRS_BASH` in place of its deprecated alias `AGYRS_SHELL_BASH`. Remove `AGYRS_SHELL_DIRECT_SPAWN` and use `program` with `args` for native execution. Retired `AGYRS_SHELL_RISKY` and `AGYRS_SHELL_REDACT_OUTPUT` have no effect.
  旧 Bash 别名请迁移到首选变量。移除已退役的 `AGYRS_SHELL_DIRECT_SPAWN`，需要直启时显式传入 `program` 和 `args`。另外两个已停用的开关不能放宽权限或隐藏输出。
- `AGYRS_HOT_RELOAD` and the `--hot-reload` / `--hot-reload-worker` arguments are retired. Plugin synchronization removes them from preserved host configurations. A running MCP process keeps serving until it exits, and a newly started session loads the replacement binary.
  `AGYRS_HOT_RELOAD` 以及 `--hot-reload` / `--hot-reload-worker` 参数已退役。插件同步会从保留的宿主配置中主动剥离它们。正在运行的 MCP 进程继续服务到自然退出，新会话加载替换后的二进制。
- Replace `repo_map` with `analyze(action:"task_context")`, then use `dep_graph` or `quick_outline` for details. The CLI equivalents are `agyrs analyze task_context`, `agyrs dep-graph` and `agyrs outline`.
  原 `repo_map` 调用先用 `task_context` 定位，再按需查依赖或源码大纲。
- Replace `job_write` and `interactive:true` with one-shot `stdin`. Use `ready.port` for service startup and `wait_for_output` for new output. Remove `ready.text`, `abort_on_text` and `abort_on_error`.
  任务启动时一次传入标准输入。等待端口用 `ready.port`，等待新输出用 `wait_for_output`。移除上述已退役的文本等待参数。
- Antigravity sync removes `job_write` and `repo_map` from mixed tool lists. If `--tools` contains only obsolete entries, default sync stops. Select supported tools in `mcp_config.json` before upgrading.
  Antigravity 同步会从混合工具名单中移除 `job_write` 和 `repo_map`。若 `--tools` 中只剩退役项，默认同步会中止。升级前请在 `mcp_config.json` 中选好可用工具。
- If `job_list` returns a cursor, pass its `result_cursor` alone on the same connection. For multi-job `job_wait` or `job_kill`, `by_input_order:true` means each item and any top-level status/flag array follow `job_ids` in order.
  作业列表有后续页时，在同一连接上仅传返回的 `result_cursor`。等待或终止多个作业时，若返回 `by_input_order:true`，按请求中 `job_ids` 的顺序对应结果项及可选的顶层状态/标志数组。
- `exec_batch` rejects `id`, `after`, `after_any`, `inputs`, `raw_file`, `finally`, `mutex`, `reserve_output_bytes` and `resume_id`. Use separate calls for dependent work and `log_read` for omitted output. Shells still expand `$OUT_*` and `$FILE_*` as ordinary variables. agyrs no longer supplies their values.
  批处理仅运行独立命令，上述旧字段会被拒收。依赖步骤请放在同一命令内或分次调用并显式传值。命令中的 `$OUT_*` 和 `$FILE_*` 按普通环境变量解析，可能为空。预览不全时凭 `log_id` 续读。
- Leave `AGYRS_IPC_ENDPOINT`, `AGYRS_IPC_TOKEN`, `AGYRS_SHELL_COMMAND_SCRIPT` and `AGYRS_SHELL_COMMAND_SOURCE` to the runtime.
  端点、令牌和命令传递变量由运行时管理，请勿写入共享配置或日志。

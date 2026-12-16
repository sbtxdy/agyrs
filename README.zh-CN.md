<div align="center">

<img src="plugin/assets/logo.svg" alt="agyrs logo" width="84" />

# agyrs

**面向 AI 编程代理的原生 Rust 双引擎工作台（MCP 服务 + CLI）**

[![CI](https://img.shields.io/github/actions/workflow/status/sbtxdy/agyrs/ci.yml?branch=main&label=CI&style=flat-square&labelColor=0F172A)](https://github.com/sbtxdy/agyrs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/sbtxdy/agyrs?style=flat-square&color=38BDF8&labelColor=0F172A)](https://github.com/sbtxdy/agyrs/releases)
[![GitHub Stars](https://img.shields.io/github/stars/sbtxdy/agyrs?style=flat-square&color=FACC15&labelColor=0F172A)](https://github.com/sbtxdy/agyrs/stargazers)
[![Rust](https://img.shields.io/badge/Rust-1.96%2B%20(Edition%202024)-F97316?style=flat-square&logo=rust&logoColor=white&labelColor=0F172A)](Cargo.toml)
[![静态分析可独立运行](https://img.shields.io/badge/static%20analysis-self--contained-38BDF8?style=flat-square&labelColor=0F172A)](#双引擎混合架构)
[![支持平台](https://img.shields.io/badge/platform-Windows-64748B?style=flat-square&labelColor=0F172A)](#快速开始)
[![MIT 协议](https://img.shields.io/badge/license-MIT-22C55E?style=flat-square&labelColor=0F172A)](LICENSE)

[English](README.md) · **简体中文** · [快速开始](#快速开始) · [实测对比](#实测对比) · [双引擎架构](#双引擎混合架构) · [工具一览](#工具能力一览) · [常见问题](#常见问题) · [更新日志](CHANGELOG.md)

</div>

<br />

**`agyrs`** 仅支持 Windows，是一款面向 AI 编程代理（Google Antigravity 及任意标准 [MCP](https://modelcontextprotocol.io/) 客户端）的**原生 Rust 单一二进制双引擎工作台**。静态分析可独立运行，语义工具使用本机语言服务器，终端命令使用所选运行时。它在 [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast)（Node.js，MIT 协议）开创的批量加速与上下文预算理念上用 Rust 彻底重构，并融合原生 Windows 终端调度与宿主诊断引擎，以同一套工作区提供 **MCP + CLI 双壳**能力。

**以下数据实测于 agyrs v2.0.0**

| 热态全文搜索（p50） | 36 文件变更影响面瘦身 | 跨文件故障注入容错 | 常驻 MCP 冷启与开销 |
| :---: | :---: | :---: | :---: |
| **`1.6 ms`**<br><sub>比原生 `pwsh+rg` 快 **172×** · 比 `agy-fast` 快 **31.6×**</sub> | **`-96.6%`**<br><sub>`160 KB → 5.4 KB`（缩小 **30×**）· 含跨文件调用方</sub> | **`100%`**<br><sub>测试时显式启用了严格语法检查和校验失败回滚</sub> | **`9.7 ms`**<br><sub>v2.0.0 实测 · 当前默认：15 个 MCP 工具，常驻集合与内联预算按宿主选择</sub> |

<p align="center">
  <img src="docs/assets/demo-benchmark-zh.gif" alt="原生工具 vs agy-fast v0.3.4 vs agyrs v2.0.0 实测对比：响应速度、上下文压缩、故障注入容错与双引擎能力" width="100%" />
</p>

## 快速开始

本文对应当前源码。`v5.0.0` 压缩包尚不支持 `analyze` 的 `lsp_status` 和 `patch_impact`、新增的 AST 语言及 Codex 跨版本热切换。使用旧版时请参阅压缩包内的 README，版本差异见[更新日志](CHANGELOG.md)。

> [!WARNING]
> 升级 Antigravity 插件前，请把自定义规则、技能和资源备份到插件目录外。同步脚本会清理受管目录中的额外文件，具体范围见[升级说明](#常见问题)。

### 方式一：下载 Windows 预编译包（推荐，免 Rust 环境）

从 [GitHub Releases](https://github.com/sbtxdy/agyrs/releases) 下载最新 Windows `x86_64` 插件 ZIP，内含 `agyrs.exe`、`plugin/`、`codex/`、`skills/`、`docs/`、`specs/` 与同步脚本。解压后在该目录打开 PowerShell 7，按目标宿主选择一条命令。

```powershell
# 默认安装并校验两端（需 Node.js 20+ 和 Codex CLI）
pwsh -File scripts/sync-plugin.ps1

# 仅安装 Antigravity（纯代码版加 -SkipShell）
pwsh -File scripts/sync-plugin.ps1 -HostTarget Antigravity

# 仅安装 Codex（需 Codex CLI）
pwsh -File scripts/sync-plugin.ps1 -HostTarget Codex
```

- **Antigravity** 默认安装到 `~/.gemini/config/plugins/agyrs/`。脚本可替换正在使用的 `agyrs.exe`，并同步 MCP 配置、4 项生命周期钩子、规则和两份技能（`agyrs-code-intel`、`agyrs-edit-shell`）。仅安装 Antigravity 时会检查版本和快照，完整性校验需在原命令后加 `-Verify` 再运行一次（需 Node.js）。
- **Codex** 使用同级 `agyrs-codex` 市场包。`-HostTarget Codex` 只安装并校验 Codex。只有默认的 `-HostTarget All` 会校验两端并比对两个引擎文件。

安装 Codex 插件后，请新开会话并在 `/hooks` 检查钩子信任状态。受管钩子直接调用 `agyrs hook-codex EVENT`，旧版无参调用仍可从 JSON 识别事件。自定义配置如引用 `codex_hook.py`，请按 [Codex 模板](codex/hooks.json) 更新命令。

### 方式二：从源码编译并同步（Windows）

源码编译需要 **Rust 1.96+**（Edition 2024）和用于编译 Tree-sitter 语法的 C 编译器。源码安装默认执行的检查需要 **Node.js 20+**，单端安装也一样。校验 Antigravity 安装同样需要 Node.js。安装到 Codex 还需 **Codex CLI**。

```bash
git clone https://github.com/sbtxdy/agyrs.git
cd agyrs
```

```powershell
# 构建一次，安装并校验 Antigravity 和 Codex 两端
pwsh -File scripts/sync-plugin.ps1
```

单端安装加 `-HostTarget Antigravity` 或 `-HostTarget Codex`。`-SkipShell` 只安装 Antigravity 纯代码版。`-HostTarget Codex -InstallCodex:$false` 只生成市场包。`-PluginDir` 指定 Antigravity 安装目录，`-CodexDir` 指定市场包目录。用 `-BinaryPath target/release/agyrs.exe` 复用已构建引擎，`-DryRun` 预览变更，`-Verify` 只读校验现有安装。

宿主模板分别维护在 `plugin/` 与 `codex/`，两端共用引擎、`skills/`、图标与许可证。Codex 市场包版本嵌入内容摘要用于刷新缓存。

> [!TIP]
> **Antigravity 启用提示**：安装完成后打开侧边栏 **Customizations → Installed** 确认 `agyrs` 已开启，开启一个**新会话**即可自动激活 `SessionStart` 快照钩子与 MCP 工具。

<details>
<summary>更多配置与校验方式（标准 MCP 客户端配置、SessionStart 钩子、安装核验）</summary>

#### 标准 MCP 客户端最简配置（Windows 统一双引擎）

如果 Antigravity ACP 提示 eager 工具未启用，运行 `pwsh -File scripts/sync-plugin.ps1 -HostTarget Antigravity -ToolLoading lazy` 并新开宿主会话。脚本会移除 `tools` 配置块，并传入 `--eager-tools none`。将 `lazy` 改为 `eager` 可恢复预加载。[ACP 1.5.25 和 1.5.26 的上游记录](https://github.com/INK-Q/agy-fast/issues/185)

完整模板（含默认 `"--hot-reload"` 与预算环境变量）见 [`plugin/mcp_config.template.json`](plugin/mcp_config.template.json)：

```json
{
  "mcpServers": {
    "agyrs": {
      "command": "C:/path/to/agyrs.exe",
      "args": ["mcp", "--ipc"],
      "tools": {
        "batch_search": { "eager": true },
        "apply_edits": { "eager": true },
        "quick_outline": { "eager": true },
        "read_slices": { "eager": true },
        "exec": { "eager": true }
      }
    }
  }
}
```

- 4 项生命周期钩子模板（`SessionStart`、`PreToolUse`、`PostToolUse`、`PreInvocation`）：[`plugin/hooks.template.json`](plugin/hooks.template.json)
- 同步参数、工具选择和环境变量设置见[插件指南](plugin/README.md)。
- 在源码仓库根目录运行下列命令，比对 Antigravity 安装与源码。使用预编译 ZIP 时去掉 `--check-source`。

```bash
node scripts/verify-install.mjs --check-source
```

- `--check-source` 会在 `CARGO_TARGET_DIR`（默认 `target`，相对路径以仓库根为准）中查找 `release/agyrs.exe`，存在时与已安装引擎比对。`--strict-source` 将 Git 版本或本地构建差异视为错误。需要严格匹配指定文件时，用 `node scripts/verify-install.mjs --binary-path <文件>` 校验 Antigravity，或用 `pwsh -File scripts/sync-plugin.ps1 -Verify -BinaryPath <文件>` 校验所选宿主。
- 在已登录 `agy` 的机器上运行 `node scripts/verify-antigravity.mjs` 可验收真实宿主调用。脚本把 Rust 搜索、两个符号的正文和文件版本号与本地 CLI 逐项比对。第一个参数可指定固定的 agyrs 源码副本，已有冻结基线时加 `--oracle output-oracle.json`。
- 运行 `node scripts/verify-antigravity.mjs --boundary` 可在隔离环境里用合成文件和本机模拟模型实测截断边界。可选 `--bin PATH` 或 `--plugin-dir DIR`，以及 `--agy PATH`。普通宿主验证另支持 `--definitions-dir DIR` 指定非默认工具定义目录。
- 加 `--workflows` 可验收定义搜索返回正文和版本、多片预算下的符号读取、按符号预演编辑，以及 `exec_batch` 逐项 `options` 覆盖（`verify_compact`）；其中代码工作流由宿主返回文本与同一构建 CLI 逐项比对。

</details>

## 实测对比

在本真实仓库（11 个 Rust Crate / 386 源码文件）及独立 3 文件 Rust 故障沙盒上，对 **Antigravity 原生工具**、**`agy-fast v0.3.4`**（常驻 Node.js MCP）与 **`agyrs v2.0.0`**（常驻 Rust MCP）进行 3–5 轮串行同题实测（取 p50 中位数）（`v2.0.0` 实测基线；`v3.0–v5.0` 在此基础上进一步优化了热路径索引、AST、`direct_spawn` 直启、`digest` 摘要与校验压噪）：

| 实测场景 | 原生工具 | `agy-fast v0.3.4`（Node） | `agyrs v2.0.0`（Rust） |
| :--- | :--- | :--- | :--- |
| **MCP 冷启 + 握手** | 无常驻（每次 `pwsh` ~276 ms） | `42.0 ms` | **`9.7 ms`**（快 **4.3×**） |
| **常驻 Prompt 开销** | `0 KB` | `11.8 KB`（5 eager Schema `5.2 KB` + 规则 `6.6 KB`） | **`13.2 KB`**（`v2.0.0` 实测口径：3 eager + 9 lazy，仅多 `1.4 KB`；当前 Generic 默认为 5 常驻 + 10 懒加载 = 15 个 MCP 工具，另可通过 `-ShellTools` 选装 `job_*`） |
| **单路全文搜索**（`crates/`） | `pwsh+rg` `275.8 ms` / `34.5 KB` | 冷 `82.9 ms` / 热 `50.5 ms` / `3.2 KB` | 冷 `29.1 ms` / 热 **`1.6 ms`**（AST 去噪 **`2.7 ms`**） |
| **4 路复合搜索**（文本+正则+glob+git） | 4×`pwsh` `1,291.8 ms` / `35.8 KB` | `71.7 ms` / `4.4 KB`（无 AST） | **`42.8 ms`** / `~4.6–6.6 KB`（含 AST 去噪） |
| **1,643 行大文件大纲**（`protocol.rs`） | `read_file` 需 3 轮 / `57.3 KB` | 热 `4.9 ms`（正则，仅名称无签名） | 热 **`0.7–0.8 ms`**（Tree-sitter 完整签名骨架） |
| **36 文件 Commit 影响面**（`4cdd2ce`） | `git diff` `301 ms` / `160 KB` | 无对应工具 | **`115.7 ms` / `~5.4 KB`**（缩小 **30×** + 调用方） |
| **模块依赖图与环检测**（386 文件） | 无对应工具 | 无对应工具 | 冷 `152.9 ms` / 热 **`2.7 ms`**（检出 12 环） |
| **故障注入：语法破坏 & 编译失败** | 无拦截 / 无回滚（脏盘） | 未拦截 / 未回滚（`isError: false`） | **严格语法检查在落盘前拦截了错误。启用回滚后，编译校验失败会恢复原文件。** |
| **51 个单测输出降噪**（`cargo test`） | 全量 `5.0 KB`（66 行） | `258 B`（误抓末尾 Doc-tests 报 `0 passed`） | **`425 B`**（准确聚合 `51 passed` + `log_read` 反查） |
| **轻量命令 & 4 项并发检查** | `pwsh` `276 ms` / 4 次 `1,581 ms` | `run_checks` **`48.5 ms`** / **`474.5 ms`** | `exec(bash)` `49.1 ms` / `exec_batch(bash)` `504.7 ms` |
| **后台作业、三壳与本机诊断** | 仅 `pwsh`，无文件锁排查 | 仅短同步 `run_checks` | **Bash/Pwsh/Py + 选装 `job_*` + 3 项诊断** |

> 这组实测中，`agy-fast` 的常驻 Schema 为 `5.2 KB`，单条短命令快 0.6 ms，四条命令并行快 30.2 ms。预热后，`agyrs` 的文本搜索速度约为前者的 31 倍，大纲生成速度约为 6–7 倍。以上数据仅对应表中版本。

## 双引擎混合架构

`agyrs` 遵循**混合路由原则**：不取代原生原本就极快的单文件读取（`read_file`）与极简单处修改（`edit_file`），而是将多路检索、大文件/目录理解、跨文件原子事务与终端构建收敛到单一常驻 Rust 二进制中执行：

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/architecture-zh-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/architecture-zh-light.svg" />
    <img alt="agyrs 原生 Rust 双引擎混合执行架构图" src="docs/assets/architecture-zh-light.svg" width="100%" />
  </picture>
</p>

- **常驻内存与工作区外 `PLUGIN_DATA` 持久化引擎**：OS 文件监听（`notify`）+ 分片 Trigram 倒排索引 + LRU 内容与 AST 缓存，编辑提交/回滚时同步写穿失效。磁盘索引目录缓存（`AGYRS_INDEX_DISK_CACHE`，`PLUGIN_DATA/index-cache`）、`workspace + session` 回滚检查点（`PLUGIN_DATA`）与只读大结果转存文件（`PLUGIN_DATA/results`）均存于仓库外部，绝不向仓库写入 `.agyrs`。支持 `cwd` 的工具始终传绝对路径：即便只看见一个窗口，服务端也可能与其他工作区共享。
  - 完整索引默认使用磁盘缓存。设置 `AGYRS_INDEX_DISK_CACHE=1` 后，局部搜索也可复用同一工作区、同一私有数据目录下其他窗口发布的完整快照。这能减少文件读取次数，但校验整份快照可能增加冷查询耗时。设置为 `0` 可关闭磁盘缓存。
  - 发布快照时会清理超过 24 小时的旧版 V1 索引文件。Antigravity 和 Codex 使用默认 IPC 目录时，已验证的同一工作区可互发路径失效通知。工具调用和会话各自隔离，写文件时共用 `%LOCALAPPDATA%\agyrs-shared\locks` 下的用户锁。
- **代码智能**使用 19 种 Tree-sitter 语法和 16 种轻量格式提取大纲，静态工具还支持模糊路径排序、骨架提取和 AST 去噪。`analyze` 提供静态任务导航和按需启动的 `diagnostics`、`semantic_refs`，后两项在本机无可用语言服务器时标明静态降级。`rename_symbol` 将 LSP 重命名结果转为 CAS `apply_edits` 原子提交。
- **多文件原子事务编辑**：两阶段 CAS 提交（`expected_rev`）、`replace_symbol` 与 `insert_symbol` 符号级编辑、跨进程写锁、受执行权限门控的落盘前 `format: true` 格式化（保留原编码/BOM/行尾）、Tree-sitter 检查（`syntax_check` 默认 `warn`，`strict` 拦截新增语法错误）、逆序回滚、默认 `cwd` 写入与 `verify_cwd` 隔离（`--writable-dir`、`AGYRS_WRITABLE_DIRS`、多根工作区兄弟根或 `AGYRS_ALLOW_OUTSIDE_CWD=1`）、跨 `--hot-reload` 保留的 `PLUGIN_DATA` 会话检查点（默认 `128 MiB`，可通过 `AGYRS_CHECKPOINT_MAX_BYTES` 调节），以及内联 `verify`（`rollback_on_verify_fail: true` 校验失败时撤回编辑，默认 `false`）。
- **原生 Windows 进程、钩子与审计**：三运行时干净冷启（`bash`、`pwsh`、`python`）、`PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 句柄白名单、单命令与服务端双层 Job Object、`HOST_APPROVAL_REQUIRED` 安全门禁（高危不可逆命令与 `ANTIGRAVITY_*` 宿主令牌命令交回宿主确认）、审计日志脱敏、子进程环境清洗（`AGYRS_SHELL_SCRUB_ENV=1` / `-ScrubEnv`）、布尔环境变量失败即闭（fail-closed）校验、4 项生命周期钩子（`SessionStart`、`PreToolUse`、`PostToolUse`、`PreInvocation` 联动内置 `edit_file|write_file`）、按宿主与权限裁剪的 2 份技能指南（`agyrs-code-intel`、`agyrs-edit-shell`；`skill://agyrs-*/SKILL.md`），以及有等待上限的 Win32 端口和文件锁 CLI 诊断。

### Windows 可选功能

- 在两个宿主中设置 `AGYRS_INDEX_SHARED=1`，可复用 `%LOCALAPPDATA%\agyrs-shared\index-cache` 下的 V3 只读快照。快照包含源码、三元组和符号，目录限当前用户访问。局部搜索按需校验记录。设置 `AGYRS_INDEX_DISK_CACHE=0` 可关闭磁盘缓存。共享缓存开启时，设置 `AGYRS_INDEX_USN=1` 可利用 NTFS 变更日志排除过期记录，游标保存在各宿主的 `PLUGIN_DATA`，复用前仍会核对文件变更标记。
- 两个常驻宿主使用各自默认的 IPC 目录并都设置 `AGYRS_WORKSPACE_BROKER=1` 后，可按需共享工作区索引和配置匹配的语言服务。自定义 IPC 目录、端点或令牌，以及 `AGYRS_NO_IPC=1`、`AGYRS_LSP_DISABLE=1` 都会禁用 Broker。最后一个客户端断开或空闲超时后，Broker 自动退出。
- 设置 `AGYRS_NATIVE_SCAN=1` 启用批量目录枚举，设置 `AGYRS_NATIVE_WATCH=1` 启用 IOCP 目录监听。文件系统不支持时回退到常规扫描或监听。
- 默认构建包含所有语法。使用 `cargo build --release -p agyrs-app --no-default-features --features slim` 可省略 C#、PHP、Ruby。用 `agyrs schema --manifest` 查看实际编入的语法。纯文本搜索仍可用。对缺少语法的文件，`apply_edits` 在严格模式下拒绝写入，警告模式下提示缺口，关闭语法检查时跳过检查。
- 启动 Codex 前设置 `AGYRS_HOT_RELOAD=1` 可开启热重载。同步脚本校验安装包后，会通知已开启的代理在空闲时切换。加 `-NoReload` 可跳过本次双端通知。未开启代理的旧会话需要重启才能加载新程序。
- 在 Codex 受管版本目录中，用 PowerShell 执行 `.\bin\agyrs.exe reload --status --json` 查看当前工作进程。直接输入 `agyrs` 可能命中 `PATH` 上的其他安装。手动切换用 `.\bin\agyrs.exe reload --codex-version <目标版本目录名> --expected-sha256 <64位十六进制摘要>`，可加 `--plugin-dir <原始或当前版本目录>` 限定代理。代理会核对程序哈希、工具契约与语法集合，不兼容时保留原进程。

## 工具能力一览

默认统一暴露 **15 个 MCP 工具**（Generic **5 常驻**：`batch_search`、`apply_edits`、`quick_outline`、`read_slices`、`exec`；**10 懒加载**：`analyze`、`checkpoint`、`changes`、`rename_symbol`、`inspect`、`code_actions`、`trace`、`verify_delta`、`exec_batch`、`log_read`），可通过 `-ShellTools` 选装 `job_*`，配 **2 份整合技能**与 **4 项生命周期钩子**。`agyrs schema --manifest` 列出内置工具、各配置默认集合、常驻集合、内联上限和分析动作。当前所选配置的参数见 `agyrs schema [TOOL] --pretty`。不可退让契约见 [`specs/NON_GOALS.md`](specs/NON_GOALS.md)。

### 代码引擎与生命周期钩子（`mcpServers.agyrs`）

| 工具 / 钩子（MCP / CLI） | 暴露形式 | 核心功能与关键特性 |
| :--- | :--- | :--- |
| `batch_search` / `agyrs search` | MCP 常驻 | 并行检索 `text`、`regex`、`glob`、`fuzzy` 路径、`symbol` 定义、`ast` 结构模式和只读 Git。`text` 和 `regex` 支持 `enclosing`、定义与引用筛选、排除注释和字符串。`definition_body` 仅用于包含定义的 `content` 结果。支持内存 Trigram 筛选、UTF-8/GB18030 自动识别和 `PLUGIN_DATA/results` 转存。 |
| `changes` / `agyrs changes --target LABEL` | MCP 懒加载 | 只读任务归因与验证证据，CLI 需要驻留 IPC；不执行命令或验证。 |
| `quick_outline` / `agyrs outline` | MCP 常驻 | 大纲覆盖 PowerShell 类、枚举和 `.psd1` 键、XML/`.csproj`、批处理标签及 SQL 字段。PowerShell 参数用 `kinds:"parameter"` 查看。`kinds:"callable"` 聚合函数与方法，`fn` 和 `method` 可分别筛选。支持目录 `names`、`filter`、`symbols[]`、`exported_only`、`signatures`。 |
| `read_slices` / `agyrs read` | MCP 常驻 | 按路径分页、行范围、命中行或 AST `symbol`/`symbols[]` 读取并附 `rev` 版本头（供 `expected_rev` / `patch`）；`skeleton_fallback` 超预算时返回紧凑 AST 骨架；支持大片段转存提示 |
| `apply_edits` / `agyrs apply` | MCP 常驻 | 多文件原子批改、重命名、新建与删除；`replace_symbol` / `insert_symbol` / `delete_symbol`、`hunks[]`、`patch`、整行 `end_target` 与 `insert`、正则 `$1`/`\1`、`format`、`syntax_check`、`strict_rev`、内联 `verify`（`verify_timeout_ms`）+ `rollback_on_verify_fail`、`[api-impact]` 轻预警 |
| `inspect` / `agyrs inspect` | MCP 懒加载 | 定义正文与版本、悬停类型、实现、按函数聚合的直接调用方及 Tier-1 测试。静态降级时标明缺失的语义信息。 |
| `code_actions` / `agyrs code-actions` | MCP 懒加载 | 预览 LSP Quick Fix / Auto-Import 文本改动，按原选择回传完整 `action_id` 或至少 8 位的唯一十六进制前缀。严格 CAS 遵守只读目录限制，拒绝命令和资源操作。 |
| `trace` / `agyrs trace` | MCP 懒加载 | `agyrs trace parse --to emit` 查两点路径，`agyrs trace emit --direction reverse` 查调用方，默认正向。重名用 `path`/`line` 限定。深度 1–8，结果 1–200。默认仅 AST；`semantic:true` / `--semantic` 才请求 LSP Call Hierarchy。宏、动态分发和预算截断会影响完整性。 |
| `verify_delta` / `agyrs verify-delta` | MCP 懒加载 | 仅 `all` 和 `code+verify` 可见，只比较已记录结果。该工具和 `code+verify` 都不授予执行权限。 |
| `checkpoint` / `agyrs checkpoint` | MCP 懒加载 | 存于 `PLUGIN_DATA` 的 `workspace + session` 持久化撤回流水（`mark`/`list`/`diff`/`rollback`），经钩子纳管内置 `edit_file\|write_file` 改写、跨 `--hot-reload` 保留、手改冲突检测 |
| `analyze` / `agyrs analyze` | MCP 懒加载 | 静态 `task_context`、`diff_impact`、`patch_impact`（在 `patch` 中传入 Codex 补丁，只读预演）、`dep_graph`、`affected_tests`、`symbol_refs`、`repo_map`、`pack_context`，只读 `lsp_status` 和懒启 LSP 的 `diagnostics`、`semantic_refs`。可用参数见 `agyrs analyze <action> --help` 或参数报错中的 `allowed` 列表。 |
| `rename_symbol` / `agyrs rename-symbol` | MCP 懒加载 | 跨文件重命名需要本机 LSP（`rust-analyzer`、`typescript-language-server` / `tsgo` / TS 7、`pyright` / `basedpyright`、`gopls`、`clangd`）。预览后用原重命名请求附 `plan_id` 提交，CAS 默认 `strict_rev:true`，支持 `auto_mark`、检查点及同步 `verify` 失败时的 `rollback_on_verify_fail`。 |
| `agyrs verify` | 仅 CLI | 压缩噪声的构建/测试校验器（受控 `CI=1 NO_COLOR=1` 捕获、Cargo 多目标汇总、按根因折叠并附多处源码上下文） |
| `session-start` / `hook-pre-tool` / `hook-post-tool` / `hook-pre-invocation` | 4 项钩子 | `SessionStart` 快照、`PreToolUse` 只读目录拦截与 `edit_file\|write_file` 改前快照、`PostToolUse` `--ipc` 缓存失效、外部编辑记入 `checkpoint` 与 AST 提醒入队、`PreInvocation` 挂起提醒与 Git 漂移提示 |

### Windows 终端与诊断引擎（`mcpServers.agyrs`）

| 工具（MCP / CLI） | 暴露形式 | 核心功能与关键特性 |
| :--- | :--- | :--- |
| `exec` / `agyrs exec` | MCP 常驻 | 三壳干净冷启（`bash`/`pwsh`/`python`）、`direct_spawn` 直启、按流识别 UTF-8、GB18030 和带 BOM 的 UTF-16LE/BE 流式防乱码、`HOST_APPROVAL_REQUIRED` 安全拦截、`options.verify_compact` 与 `options.digest`；`foreground_wait_ms` 到期移交后台（启用 `job_wait` 时）或 `timeout_ms` 整树终止 |
| `exec_batch` | MCP 懒加载 | 并发执行或串行门禁（`concurrency`、`fail_fast`、`omit_passing_output`）、同批次 `mutex` 相同的命令串行执行（忽略大小写）、轻量 DAG 编排（`id`/`after`/`after_any`、`$OUT_<id>`/`$FILE_<id>`）、逐项 `options`（`verify_compact`、`digest`） |
| `log_read` | MCP 懒加载 | 转存日志分页、动态紧凑首屏拟合、RE2 `filter_regex`、`verify_compact` / `digest`、`read_hint` 行首直跳、跨页 ANSI/GB18030 有界恢复 |
| `job_start` / `job_wait` / `job_list` / `job_kill` / `job_write` | MCP 选装（`-ShellTools`） | 托管后台作业生命周期（`ready.text` / `ready.port` 内核校验、`abort_on_text` / `abort_on_error`、`CTRL_BREAK_EVENT` 优雅停机与整树清理） |
| `agyrs doctor` / `port-listeners` / `file-locks` | 仅 CLI | 只读脱敏 Windows 诊断（`--json`）。检查宿主环境、指定端口或 `--all` 的 TCP 监听者（可按 `--pid`、`--process`、`--address` 过滤），用文件或目录绝对路径查询 Restart Manager 文件锁（`--max-depth` 0–8，默认 1）。 |
| `agyrs audit` | 仅 CLI | 用 `--limit`、`--errors` 等筛选本机执行日志，或用 `--id` 查询该 ID 的所有保留记录。两种查询都支持 `--json` 输出 JSONL。`agyrs audit clean` 清理过期临时转存文件。 |

### 命令输出和交互作业

- **构建摘要**：启用 `log_read` 时，MCP 的 `exec` 和 `exec_batch` 默认使用 `options.verify_compact:"auto"`。Cargo、pytest、Go 测试结束后，至少 2 KiB 的日志在命令和内容均符合特征、能明显缩短时返回 `verify_summary`。注意失败根因、零测试、跳过和退出码。指定过滤或尾部、JSON 和 CSV 等数据、差异和普通搜索保留原有预览。设为 `"off"` 可关闭识别。独立 CLI 默认保留原有输出，可用 `agyrs exec --command "cargo test" --verify-compact-auto --log-dir logs` 启用并另存原始文件。
- **跳读省略内容**：按 `log_id` 和 `read_hint` 续读原文。`omitted` 可列出省略区内的声明、Git 文件变更和构建诊断。`L401 @6800` 表示流内第 401 行、绝对偏移 6800 字节。用 `log_read` 读取时，标准输出传 `offset_bytes`，标准错误传 `stderr_offset_bytes`。每个流最多扫描开头 256 KiB 或 16,384 行。差异增删数仅统计已扫描到的省略行。
- **预留重点输出**：在 `commands[]` 的重点项直接写 `"reserve_output_bytes":2048`。紧凑模式按 JSON 转义后的内容字节数为已有预览分配优先级，范围 1–65,536。单项预览上限和 `omit_passing_output` 仍然生效。保留失败信息和续读标识后若总预算不足，查看 `reserve_shortfall_bytes`。
- **批量结果翻页**：如果连执行状态都放不下一页，在同一连接内调用 `cursor.tool`，只传 `cursor.arguments` 中的 `result_cursor`。翻页不会执行命令。`remaining` 是剩余命令数，`results[].index` 对应原始顺序，计数和 MCP 的错误标志始终针对整批。每个连接保留最近 8 个分页批次，游标过期会明确报错。恢复尚未执行的命令另用 `resume_id`。
- **下游传值**：在消费方写 `inputs:["build"]`。`OUT_build` 是去除末尾换行和 NUL 的解码文本，单项最多 16 KiB，合计最多 24 KiB。文本超过 4 KiB、环境变量超限或生产方指定 `raw_file:true` 时可读 `FILE_build`。精确传递字节请同时设置该选项并读取文件。检查各项 `warnings`，确认依赖绑定、容量及解码损失。
- **诊断**：能确认是正向搜索且双流均为空时，退出码 1 可附带无匹配提示，退出码保持不变。审计 `reason` 用 `mcp_cancelled`、`foreground_wait_elapsed` 和 `stop_failed` 区分交接原因，进程终止另有记录。

Codex 随附配置已启用作业工具。Antigravity 默认不启用作业，给同步命令加上 `-HostTarget Antigravity -ShellTools 'exec,exec_batch,log_read,job_start,job_wait,job_list,job_kill,job_write'` 可启用全部 8 个终端工具。加 `-DryRun` 可先查看变更。

对能从管道读取输入的程序，在同一连接内按顺序调用。把示例目录替换为工作区绝对路径，并使用启动时返回的 `job_id`。

```text
job_start  {"cwd":"D:/work","command":"cat","interactive":true,"timeout_ms":60000}
job_write  {"job_id":"job-…","stdin":"hello\n"}
job_wait   {"job_id":"job-…","ready":{"text":"hello"},"wait_ms":5000}
job_write  {"job_id":"job-…","close_stdin":true}
job_wait   {"job_id":"job-…","wait_ms":5000}
```

每次写入最多 1 MiB UTF-8 文本，需要换行时自行附加。启动时的 `stdin` 最先写入，同一作业的后续输入和 EOF 按收件顺序执行。每个连接最多同时接受 64 笔、合计 8 MiB 的在途写入。写入时限包含排队时间，默认 30 秒，最长 120 秒。取消或超时后检查 `bytes_written`，部分送达会关闭输入，请勿重发。子程序可能回显输入，避免传入秘密。此功能只提供管道，不提供伪终端。普通命令和前台交接作业不接受后续输入。

### 比较改动

1. 编辑前通过获准的 `agyrs verify --record --session-id dev -- cargo test` 记录结果，再通过驻留服务 `agyrs checkpoint mark before --session-id dev` 固定基线。编辑后重复原命令，或用 `apply_edits` 同步内联 `verify:"cargo test"`、`verify_record:true`、`session_id:"dev"`。全程使用同一工作区和私有 `PLUGIN_DATA`。
2. `agyrs verify-delta --checkpoint before --session-id dev --json` 比较去重后的错误指纹，忽略行列号漂移。不指定检查点则选择同命令上一次完整记录，也可用 `--baseline ID` 指定。最近 16 条记录有效期七天。缺基线、启动失败、超时、输出不完整、源码变动、过期或 `0-test` 均无可用摘要。`tests:"zero"` 只表示没有执行测试，命令是否成功另看 `verify`。工作树扫描与 `changes` 共用 4,096 个文件、32 MiB、750 ms 的上限，快照不完整时无法比较。
3. `agyrs read src/lib.rs --since-rev REV --session-id dev` 或 `read_slices` 携带 `since_rev` 和纯路径，返回 `Unchanged` 或变更函数及函数外变化提示。须复用驻留进程，缺基线不报未改。具名会话提示已读文件的外部变动、导出签名变化、至多三处候选调用方和已热诊断。SessionStart 提供测试命令与可用 LSP 提示，不执行测试或冷启 LSP。
4. `exec` 可传 `command` 或 `{"program":"node","args":["--version"]}`（`agyrs exec --program node --arg --version`）。`program` 接受本地 `.exe`、`.cmd` 或 `.bat` 的绝对路径或 `PATH` 中的程序名。通过 WinGet 的 `.exe` 链接启动时，`argv[0]` 保留链接路径。请省略 `shell` 和 `login`。门禁检查请求的程序和解析后的目标，拦截 Shell 解释器和包装器。审计只记程序、不存 argv。找不到程序时返回 `PROGRAM_NOT_FOUND`。`cmd.exe` 无法安全表示批处理参数时返回 `SPAWN_FAILED`，不回退到 Shell。 批量执行时，每个 `exec_batch.commands[]` 也可以传 `program` 和字面量 `args`。请在批次级和原生项中都省略 `shell` 和 `login`，把运行时写在单独的脚本项上。
   `exec_batch` 用 `after` 等待上游成功，`after_any` 等待上游结束。用 `inputs:["build"]` 等待 `build` 的完整标准输出，允许上游非零退出。省略 `inputs` 时，只从 `after` 或 `after_any` 中列出的任务推断直接引用的 `OUT_` 或 `FILE_`。直接引用未绑定的 `$OUT_build` 会得到警告。脚本间接读取须显式声明，`inputs:[]` 不传值。`finally:true` 等普通任务结束，忽略 `fail_fast`，但取消、截止时间、未终结交接和缺失输入仍可阻止收尾。

### 验证记录与续接

- 通过 `exec` 传 `verify_record:true` 或运行 `agyrs exec --verify-record --command "cargo test"`。同步执行和交接作业均在退出时记录一次，`options.verify_compact` 独立控制输出。可用 `AGYRS_VERIFY_COMMANDS` 配置工作区的精确 Bash 命令，例如 `{"D:/agyrs":["cargo test"]}`。仅匹配无 stdin 的非登录 Bash，显式 `verify_record:false` 优先。
- 测试、编译和 lint 穿插时，给 `verify_delta` 传 `current_id`（CLI 用 `--current-id`）选取本轮记录。按工作区、会话、运行时、目录、命令和输入匹配先前记录。两次都有可比的测试总数且本轮减少时，`test_count_drop` 给出减少量。相同命令和源码下，结果或错误集合发生变化会标记 `flaky:true`。`error_labels` 最多列出本轮五条脱敏错误标签。`log_read` 携带一个 `log_id` 或 `job_id` 和 `failure_context:true`，从保留输出提取独立错误，展示当前文件摘要、变更、可用的复跑提示和验证状态。`stale` 表示源码漂移，执行期间观察到的变化归因待确认。可同时传 `options.encoding` 指定日志解码方式。
- `changes` 的 `resume:true`（`agyrs changes --resume`）返回检查点证据摘要和样本，包含最近的 `read_coverage`。若有省略，游标从第 0 行开始读取完整明细。`job_wait` 传 `job_ids` 和 `mode:"any"` 或 `"all"`（默认），共用一个 `wait_ms`。看 `condition_met` 判断等待条件，`complete` 要求全部作业都有退出状态。
- `exec_batch` 用 `reason` 区分依赖失败、等待上游、超时和待收尾。拿到 `resume_id` 后，在同一连接等已交接作业退出，重放原批次并附上该 ID，可调整 `foreground_wait_ms`。已启动项返回 `reused:true`，只调度此前未启动的节点。失败项会保留可用的 `log_id` 和首条诊断 `verify_summary`。每个 ID 只能消费一次，会话最多保留 8 个待续批次。

## 找 → 懂 → 改

`agyrs analyze task_context` 有三种用法：

- 不带参数查看模块地图：源码文件数、入口、职责、同仓包依赖和测试线索。支持 `Cargo.toml`、`package.json`、`pyproject.toml`、`go.mod`、`*.csproj` 和 `CMakeLists.txt`。缺少描述时尝试入口注释，按常见声明关联仓内依赖，并抽查内联测试。
- 加 `--query "修复多文件缓存失效"` 或向 `analyze` 传 `{"action":"task_context","query":"修改工具参数 verify_record"}`。完整标识符、路径与声明优先。排序结合标识符拆词后的 BM25 得分、中文别名，以及仓内 `AGENTS.md`、README 和注释中的共现词。匹配较弱时可查看 `Local clues`。查询限单行 512 B、64 个不同关键词。弱匹配以 `[weak match; missing: …]` 列出缺词，证据不足时略去推断的调用方和测试。最多查看 `cwd` 下 10,000 个代码和 Markdown 文件，每个最多 1 MiB。
- 已知要改的函数时，用 `--symbol WorkspaceEngine::invalidate_paths --def-file crates/agyrs-core/src/workspace/mod.rs`（MCP：`symbol` 和可选的 `def_file`）。无需已有 Git 差异。重名时先限定文件或类型。查询首项和精确目标都会区分可能的直接调用方、共享内部实现的入口与测试调用方。静态结果可能遗漏动态调用或混入同名引用；建议命令不会自动执行。

同一查询复查时把 `view_rev` 传给 `since_rev`（CLI 用 `--since-rev`），只返回变化的分组。`Unchanged` 仅指展示内容未变。源码版本请从 `read_slices` 获取。结果不完整时不提供增量标记。

预览单个文件开头时，向 `read_slices` 传 `{"slices":[{"path":"src/lib.rs"}],"preview_lines":150}`，或运行 `agyrs read --preview-lines 150 src/lib.rs`。以回执中的实际范围、行内截断、未展示行数和续读位置为准。声明提示是抽样结果。Antigravity 另有[可选读取钩子](plugin/hooks.read-preview.template.json)，仅从宿主已交付的带行号文本中取样，显式范围保持原样。

钩子默认关闭。可运行 `pwsh -File scripts/sync-plugin.ps1 -HostTarget Antigravity -ReadPreviewLines 150 -DryRun` 查看改动。去掉 `-DryRun` 才会启用，改为 `-ReadPreviewLines 0` 可关闭。已有自定义钩子时，按[插件说明](plugin/README.md#antigravity-settings)手动合并。

重复读代码时可传 `{"slices":[{"path":"src/lib.rs","symbol":"run"}],"dedup":true}`（CLI：`agyrs read src/lib.rs::run --dedup`）。同一驻留进程、工作区和会话内，只有当前文件版本下已完整返回过的范围才会省略正文，保留版本和 `Unchanged`。历史仅保留不超过 512 KiB 的文本；历史缺失、过期、内容变化或请求带 `expected_rev` 时按普通读取处理。省略 `dedup` 可强制重读，不与单文件 `since_rev` 混用。

1. `agyrs search -t symbol "parse config"` 从内存 AST 缓存检索定义，综合 CamelCase、snake_case 分词、路径和文档首行排序。只找文件名用 `--fuzzy`。`symbol` 和 `fuzzy` 用 `max_results` 控制数量，省略 `output_mode` 和 `enclosing`。`Type::method` 优先匹配所属类型和生产代码。MCP `fuzzy`、CLI `-t fuzzy` 和 `--fuzzy` 的默认上限分别为 10、40 和 5 条。一般查询保留质量分达到首条一半的结果，路径查询放宽到四分之一。
2. `inspect` 接受 `{"symbol":"parse_config"}` 或 `{"path":"src/main.rs","line":20,"character":4}`，行号从 1 开始，UTF-16 列号从 0 开始。只取正文用 `read_slices` 的 `symbol`。`inspect` 的 `mode:"static"` 跳过 LSP，仍返回调用方和测试建议。`warm` 只借用就绪客户端，默认 `auto` 按需启动并允许静态降级，`required` 缺语义证据时返回错误。`timeout_ms` 控制语义总等待，`type_hints:true` 单列类型提示。同名时指定 `path`，区分直接调用、注册、函数值和待确认引用。
3. 同一文件的多个符号操作放入 `edits[].symbol_edits[]`。JSON、JSONC 和 TOML 用 `config_path` 的 JSON Pointer 定位已有值，`replacement` 传值字面量。多个互不重叠的键可放入 `hunks[]`，共用原快照。`tsconfig*.json`、`jsconfig*.json`、`.vscode/*.json` 和 `biome.json` 允许注释和尾逗号。
4. 用 `dry_run:true` 预览原子编辑。预览格式化结果还需 `format:true`、`preview_format:true` 和执行权限。提交时附上 `plan_id`，去掉 `dry_run` 和 `preview_format`，保留其余选项。若回执含 `edits_cached:true`，同一驻留服务、工作区和会话内最多五分钟可省略 `edits`。缓存未命中时重发原编辑。范围、源码或最终字节变化后重新预览。
   - 提交时可补加 `auto_mark:true` 请求 `first-write` 检查点，注意核对回执中的清单状态。预览时未指定 `verify` 且有执行权限时，提交可以补加白名单内的只读检查，如 `git diff --check`。其他命令需在预览时指定，已指定的验证须原样重传。
5. 改前用 `affected_tests` 的 `paths` 选测，`history_impact:true`（`--history-impact`）单列最近 12 次非合并改动中最多 5 个共改测试。改后用 `diff_impact` 的 `with_tests:true`。历史关联需要实际验证。

`analyze` 传 `{"action":"lsp_status"}` 可查看服务器状态，查询本身不启动 LSP。可用 `path` 和可选的 `language` 指定要纳入快照的项目。用 `inspect` 的 `{"path":"src/main.rs","warmup":true}` 预热，或通过 `agyrs lsp status|warmup|restart|stop` 管理服务。`AGYRS_LSP_DISABLE=1` 优先于预热。C/C++ 从 `PATH` 中项目外的本地绝对目录查找 `clangd.exe`，默认 `--enable-config=false`。`AGYRS_LSP_CPP_BIN` 可指定可信绝对路径，配置无效时停止查找。

`diagnostics` 最多接受 20 个文件。请先将目录展开为文件路径。省略路径时默认检查 `cwd` 下最多 20 个支持的 Git 脏文件，超出时标注覆盖不完整。

`semantic_refs` 用 `path` 定位符号，用 `paths` 限定结果范围。若只传一个文件，且文件包含定义或指定了行号，搜索可能扩展到整个工作区。例如 `agyrs analyze semantic_refs --path crates/agyrs-core/src/lang.rs --symbol test_base` 就可能扩大范围。只查一个文件时用 `agyrs semantic-refs --symbol test_base --scope crates/agyrs-core/src/lang.rs`。

`trace` 可正向查调用、反向查调用者或指定 `to` 找路径。`exclude_tests:true` 跳过测试路径和 Rust 内联测试项。`via_closure` 表示调用发生在匿名闭包内，可能延后执行。`structuredContent.timings` 给出目录遍历、语法解析、导入解析、连边和渲染的耗时。

完整构建的结构搜索支持 `rs/js/ts/tsx/py/go/c/cpp/cs/ps1/java/bash`，`slim` 构建省略 `cs`。`ast` 查询请省略 `enclosing`。`$_` 匹配单节点，`$$$ARGS` 匹配参数列表。`output_mode` 可选 `content`、`files_with_matches`、`count` 或 `summary`。损坏文件会触发 `[partial]`。

**结构改写**：运行 `agyrs search -t ast --language ts 'pair($X,$X)'` 或将第一条请求传给 `batch_search`。取**源文件** `rev`，不要用游标版本，替换第二条示例版号后交给 `apply_edits`（`agyrs apply --json-stdin`）。

```json
{"queries":[{"type":"ast","language":"ts","pattern":"pair($X,$X)","path":"src/a.ts"}]}
```
```json
{"dry_run":true,"edits":[{"path":"src/a.ts","expected_rev":"0123456789ab","ast":{"pattern":"pair($X,$X)","replacement":"single($X)"}}]}
```

上述语言均支持单条表达式或语句（模式 4 KiB、源码 2 MiB）。`$X` 在标识符位置绑定一个命名节点，同名捕获结构必须一致。匹配时检查标点，忽略注释。PowerShell 的 `$_.Name` 保留原生语义。`content` 模式下每条命中为一行 JSON，含文件、从 1 起的行号、`rev`、`match_id`、范围与捕获。范围是解码去 BOM、CRLF 转 LF 后的 UTF-8 字节左闭右开区间。捕获预览可能截短，模板始终取原文，`$$` 输出 `$`。默认改写指定文件内**全部**命中。用 `ast.expected_matches` 校验筛选前总数，`ast.match_id` 选取单次命中。每个 AST 项必须带 `expected_rev`，省略 `ast.language` 时按文件路径推断。具有执行权限时可对 AST 改写启用 `format:true`。整批默认强制严格 CAS 和语法检查，拒绝 `best_effort`、过期、无命中、重叠及单文件超过 1,000 处的改写。可与不相交的 hunk、符号编辑共享同一原快照和事务。真实 LSP 文档同步无法保证隔离和零落盘，未开放 `lsp_check`。

**任务证据**：编辑前用 `checkpoint mark` 命名标记。回执分别显示撤回锚点、文件清单和验证基线。每个工作区和会话在外部 `PLUGIN_DATA` 最多保留 1,024 个标签、4 份各 512 KiB 的清单。第 5 次有效采集会提示淘汰了哪份清单，撤回锚点按事务日志保留。工作树采集上限为 4,096 个文件、32 MiB、750 ms，Git HEAD 遍历和备用采集器各有预算。视图用普通文件与 HEAD 原始字节比较，含已跟踪的隐藏文件，排除仅暂存区的改动、清理过滤器、忽略路径、未跟踪的隐藏文件和链接。

在同一工作区和会话给 `changes` 传 `target`。`totals` 统计各区行数，先列归属未知、外部漂移和净变化，再列原有改动和事务路径。按 `cursor.arguments` 或 `--result-offset N --expected-rev REV` 续读，证据变动后从头获取。缺少清单、扫描不全或归因混合时显示部分证据。`omitted` 是本页之后的剩余行数。

MCP 传 `read_coverage:true` 可查看同一会话中 `read_slices`、`inspect` 和 `pack_context` 最近交付的源码范围。`read_ranges`、`partial_ranges` 和 `unread_ranges` 对应读取时的 `rev`。`status` 为 `changed` 且两个版本可用时，`changed_envelope` 标明变动的起止范围。写入归属依据事务流水与外部漂移判断。

受管 Codex 钩子按调用和最深已声明工作区分组，每个根内的完整 `apply_patch` 记一笔事务，同一文件的路径别名共用快照。`PreToolUse` 输入截断时拒绝请求。`PostToolUse` 输入截断时，补丁元数据完整且能确认成功的仍可记账。跨根补丁请分根查看，留意检查点不完整的提示。旧记录沿用原有逐文件边界。

回滚目标为 `last` 时撤回最近一笔事务。指定事务编号或标签时保留该基线，只撤回之后的改动。先用 `agyrs checkpoint rollback last --dry-run` 预览，执行时传回 `--plan-rev REV`（MCP 为 `plan_rev`），沿用相同目标、路径和强制选项。`force:true` 预览会对比当前磁盘内容和恢复目标。事务变化或手改后需重新预览。宿主负责自身写入的原子性。`apply_edits` 在格式化改变内容后、获取文件锁前，按已启用的模式复检最终语法。

要在 `changes` 查看 `verify_delta`，请在**标记前**记录获准的验证基线，修改后用相同命令记录结果。调用方与驻留服务均须启用 `verify_delta`。省略会话 ID 时，CLI 优先使用 `AGYRS_SESSION_ID`，再尝试当前工作区的驻留会话，未命中则使用本地默认会话。`--no-ipc` 跳过驻留查询。多会话并行时建议显式指定 `--session-id`。

工作区、会话、检查点及源码清单匹配时，摘要包含 `{new,resolved,existing,verify,tests,complete}`。`complete` 表示比对证据完整，`verify` 表示命令结果，`tests` 表示测试执行情况。缺失、过期或不匹配的证据返回 `unavailable`。`changes` 不执行命令。

**续读**：代码工具的 MCP `structuredContent` 与日志 JSON 返回 `{cursor, remaining, complete}`。沿用原会话、`cwd`，将 `cursor.arguments` 传给 `cursor.tool`。`remaining` 分别是待续行数（含半行）、匹配数、从游标起可读的日志字节数，未知为 `null`。切片保留编码和 `expected_rev`，超长行用从 0 起的 Unicode 字符偏移 `start_char`。单条 `ast`、`symbol` 或单行 `text`/`regex` 内容查询可用 `result_offset` 和有序结果前缀的版本续查，最多 200 项。版本不符须重新查询。`inspect` 和 `trace` 的超长报告可返回指向只读转存快照的 `read_slices` 游标。搜索若另有 `next_results`，读完当前转存页再用它继续搜索。日志尾部预览可回到字节 0 正向读取。未完成却没有游标时应收窄查询或提高预算；旧范围提示和偏移仍可用。

`analyze` 和 `batch_search` 根据实际采集与渲染结果报告 `scan_complete`、`results_omitted` 和 `reasons`。多查询分别使用 `queries[]` 中从 1 编号的 `query_index` 和独立游标。扫描完整时仍可能有后续页。保留 Git 历史并通过 `AGYRS_UNIFIED_BIN` 选择待测引擎后，可用 `node tests/phase1-workflows.mjs --slices` 回放 `8401679` 的 240 行切片和 10,576 字节的合成样例，用 `node tests/phase1-history.mjs` 对照历史任务的冷暖定位结果。外部案例需要 Cargo 离线缓存中的 `bytes 1.12.2` 源码。

**复现七项编程任务**：先运行 `cargo build --locked --profile drill -p agyrs-app`，再运行 `node tests/phase1-workflows.mjs`（可用 `AGYRS_UNIFIED_BIN` 指定其他构建）。各任务使用独立 Git 临时目录和真实 MCP 调用，固定 9,800 字节、禁用 LSP。相同 Node 行为断言须修改前失败、首轮修改后通过且无参数重试。此处测脚本工作流，不是模型成功率。指标为首轮解决任务数/全部任务数、全部 `tools/call` 次数、任务内响应文本去行号前缀及首尾空白后重复非空整行的 UTF-8 字节占比（不含换行）、纠正参数后重试次数/全部调用次数、序列化 `{name,arguments}` 与结果或错误的 UTF-8 总字节数（不计协议帧、握手和外部验证）。

在 **Codex** 中，代码工具成功返回结构化元数据时，从 `structuredContent.text` 读取本页正文，同级字段保留游标或操作回执。若重复正文会超出传输预算，`content` 只放指引或为空。错误信息与纯文本结果从 `content` 读取。[Codex 模板](codex/mcp.json) 固定 `AGYRS_SHELL_STRUCTURED_CONTENT=0`，Shell 工具只在 `content` 返回一份紧凑 JSON。自行配置 MCP 服务时，可在服务环境中设置 `AGYRS_SHELL_STRUCTURED_CONTENT=1` 同时获取 `structuredContent`。其他宿主沿用原格式。

**读取范围与等待时间**

- `trace` 最多扫描 10,000 个文件，仍受 32 MiB 总量和截止时间约束。`pack_context` 单文件上限为 512 KiB，在输出预算内用 `[full]`、`[skeleton]`、`[omitted]` 标明文件树各项的交付情况。可在工作区根目录 `.ignore` 或 `.antigravityignore` 中写 `!vendor/` 或 `!/build/`，分别放行各层 `vendor` 或仅根 `build`，不改变其他默认排除目录。
- `AGYRS_LSP_START_TIMEOUT_SECS` 设置固定的冷启动等待时间。Rust 默认等待 60 秒，近期有进度时可延长至 90 秒，其他语言默认等待 35 秒。`AGYRS_LSP_QUERY_TIMEOUT_SECS` 设置查询等待时间，默认 15 秒。两者接受 1–120 的整数，超上限取 120，零或无效值沿用默认设置。调用方指定的查询上限和总截止时间仍然生效。
- **Shell 输出不做凭据替换**，包括作业日志和验证结果。外发前请在宿主配置脱敏。审计记录、命令预览和诊断仍脱敏。`AGYRS_SHELL_SCRUB_ENV` 只过滤子进程继承的环境变量（Codex 默认 `1`，Antigravity 和 CLI 默认 `0`）。
- Windows Shell 的独立和内联验证与 `exec` 共用命令检查。子进程不继承 `ANTIGRAVITY_*`，即使显式保留也不例外。内联验证在写入后运行，遇到 `HOST_APPROVAL_REQUIRED` 请先看 `write` 和 `rollback`，不要重复应用已成功的修改。

## 双壳 CLI 速查

```bash
# 代码引擎 CLI
agyrs snapshot .
agyrs outline crates/agyrs-mcp/src/cli/mod.rs --exported --signatures
agyrs read crates/agyrs-core/src/lib.rs:1-40
agyrs search --fuzzy budget pack -p crates
agyrs search -w --role def --code-only "resolve_tool_cwd" -p crates
agyrs apply --json-file patch.json --dry-run --show-diff --syntax-check strict
agyrs apply --path notes.txt --target old --replacement new
agyrs checkpoint mark before-refactor
agyrs analyze --action diff_impact --base main...WORKTREE --with-tests
agyrs diff-impact --base main...WORKTREE --with-tests
agyrs affected-tests crates/agyrs-core/src/lib.rs
agyrs dep-graph crates/agyrs-core/src/lib.rs --direction both
agyrs refs Registry::select --def-file crates/agyrs-app/src/registry.rs --exclude-tests
agyrs repo-map --focus crates/agyrs-core/src --mode auto --max-files 30
agyrs pack crates/agyrs-core/src --from-deps 1 --compress deps --out context.md
agyrs verify --timeout 120 cargo test --workspace
agyrs schema --manifest
agyrs schema batch_search --pretty
agyrs schema --host codex mcp__agyrs__inspect
agyrs schema --profile code --skills --pretty

# Windows 终端与诊断 CLI
agyrs doctor --json
agyrs doctor --host codex --performance --json
agyrs doctor --host antigravity --performance
agyrs port-listeners 8080 --check-excluded --json
agyrs port-listeners --all --process node --json
agyrs file-locks "D:\work\build" --max-depth 2 --json
agyrs audit --limit 10
printf '%s' '{"command":"echo ok"}' | agyrs exec --stdin-json
```

Git Bash 的 `cat file.txt | head -5`、`test -f file.txt && tail file.txt` 等短命令可直接调用经核对的本机工具。只处理简单参数和不超过 64 KiB 的本地普通文件。环境、引号、启动行为或管道语义不明确时回退到 Bash。Windows 可运行 `node scripts/bench-shell-startup.mjs --rounds 24`，比较首次与第二次调用、作业配置以及原生直启与 Bash 启动。数据含 MCP 开销，实验保留控制台隔离。加 `--micro` 可在两边都启用私有控制台的条件下，交替测量关闭和启用直启的耗时，逐次核对输出和退出状态。最后一条三段管道始终由 Bash 处理。

## 常见问题

<details>
<summary><b>为什么 Windows 下跑短命令或 <code>exec_batch</code> 推荐选 <code>shell: "bash"</code>？</b></summary>

Windows 上每次冷启 `pwsh.exe` 都要承担约 `260–350 ms` 的 .NET 运行时初始化开销；实测 `exec(bash)` 执行 `git status` 仅 **`49.1 ms`**（比 `pwsh` 快 5.6×），4 项并发 `exec_batch(bash)` 仅 **`504.7 ms`**（而 `exec_batch(pwsh)` 并发起 4 个 `.NET` 进程会涨到 `934 ms+`）。因此除明确依赖 PowerShell 语法的命令外，优先选 `bash`。

</details>

<details>
<summary><b>默认 15 个 MCP 工具会不会占用大量 Prompt 上下文？</b></summary>

`scripts/prefix-budget.mjs` 限制规则模板 `3,000 B`、技能 frontmatter 合计 `1,000 B`、稳定快照 `4,000 B`、常驻工具 Schema 合计 `14,000 B`、Turn-0 静态前缀总计 `22,000 B`。工具总数和懒加载体积只统计，不设硬上限。 脚本实调各宿主的 SessionStart，分列报告全量 Schema、插件标记和宿主实测字节。`--host-measurements <file>` 接受以配置名为键的 JSON，每项包含 `toolsListSha256`、`schemaBytes` 和 `source`。缺少实测时显示 `unmeasured`。

MCP 按连接识别客户端。可通过 `AGYRS_HOST_PROFILE=codex|antigravity|generic` 或 `agyrs schema --host codex` 指定宿主。Codex 插件启用 20 个工具，标记 `batch_search`、`read_slices` 和 `exec` 常驻。Generic（9,800 B）和 Antigravity（10,200 B）另标记 `apply_edits`、`quick_outline`。Antigravity CLI 1.5.32 实测 10,240 字节完整，10,241 字节样本开始截断，模板保留 40 字节余量。它从插件配置的 `tools.*.eager` 读取标记，并使用已安装的技能文件。通用宿主和 Codex 可通过 MCP prompts 和 resources 读取指南。宿主决定实际加载的工具，`--eager-tools` 可覆盖服务端默认标记。执行权限取决于工具集、配置档和只读设置。

受管 Codex 模板固定 `AGYRS_OUTPUT_PROFILE=adaptive`。探索类查询为 16 KiB，`read_slices` 软上限为 24 KiB，完整结果可扩到 32 KiB。带元数据的成功回执正文在 `structuredContent.text`，错误和验证失败时保留普通文本。在启动 Codex 前设置 `AGYRS_OUTPUT_DEDUP=0` 后，回复预算能容纳两份正文时会同时返回普通文本，较长的正文仍放在 `structuredContent.text`。`AGYRS_READ_EXPAND=0` 关闭读取扩展。自行配置 MCP 服务时，省略该模式和两个开关可恢复旧预算与正文输出规则。`mcp` 和 `schema` 会拒绝未知的输出模式。`AGYRS_MAX_INLINE_BYTES` 可显式指定上限（1,024–65,536 B），较小的 `max_chars` 优先。单根目录的 `apply_patch` 成功后，钩子返回事务号、文件数和检查点状态。设置 `AGYRS_CODEX_PATCH_RECEIPT=0` 可关闭成功提示。

禁用 `job_wait` 时，MCP 同步执行 `exec` 和 `exec_batch`，在运行命令或写盘前拒绝 `foreground_wait_ms`、`verify_foreground_wait_ms` 和超过 120,000 ms 的命令超时。批量执行的默认值和单项超时均受此限制。启用 `job_wait` 可交接作业，启用 `job_list` 可找回作业。`JOB_NOT_FOUND` 携带 `status_known:false`，只有观察到退出才能判断完成。文件锁查询最多等待 4 秒，Windows 探测线程最多 4 个。编辑锁诊断多路径共用 3 秒，超时标记 `file_locks_timed_out`。

没有执行权限时（如 `code`、`code+verify` 或不含执行能力的工具子集），编辑工具的 Schema 不再展示 `format`、`verify*` 等执行专用字段，服务端仍检查权限。`agyrs schema --skills` 可查看安装所用的技能正文与源码哈希。遇到 `HOST_APPROVAL_REQUIRED`，在 Codex 通过 `exec_command`、Antigravity 通过 `run_command` 请求批准，其他宿主走其原生审批流程。

Shell 紧凑纯文本首屏取内联预算和 `AGYRS_SHELL_DEFAULT_PREVIEW_BYTES` 的较小值（后者默认 `16,384 B`，Antigravity 模板设为 `10,200 B`）。使用自动预算前先移除固定值。超限转存到 `PLUGIN_DATA/results` 的只读文件可用 `read_slices` 传绝对路径和行范围续读。

</details>

<details>
<summary><b>装了 <code>agyrs</code> 后，还会用到内置 <code>read_file</code> / <code>edit_file</code> 吗？</b></summary>

需要全文且确认内容能放入宿主预算时，用 `read_file` 整读；已知行段用 `read_slices` 或 `read_file` 按范围读；长度未知时先搜索符号或取大纲。始终传绝对 `cwd`，接口仍兼容单根推断。普通单文件改写（支持 `Edits[]`）走 `edit_file`，单条只读 `git`、依赖 `ANTIGRAVITY_*` 宿主令牌的命令及高危远端/不可逆命令（经 `HOST_APPROVAL_REQUIRED` 移交）走原生 `run_command`；同时 `PreToolUse`/`PostToolUse` 钩子会将内置 `edit_file|write_file` 联动纳管到 `checkpoint` 与 `--ipc` 缓存失效中。

</details>

<details>
<summary><b>正在运行 MCP 服务时如何安全升级 <code>agyrs.exe</code>？</b></summary>

升级前，请把个人文件备份到 Antigravity 插件目录外。默认同步保留用户修改过的 `rules/AGENTS.md` 和 `hooks.json`，缺少 IPC 或默认钩子时会给出 `NOTICE`。脚本会删除 `rules/` 中其余可见条目和当前配置之外的技能目录，还会清理受管技能及 `assets/` 内的额外文件。`-DryRun` 可预览顶层规则与技能的清理范围，但不会逐项列出内部文件。

运行 `pwsh -File scripts/sync-plugin.ps1` 升级并校验两端。加 `-HostTarget Antigravity` 或 `-HostTarget Codex` 可指定单端，加 `-Verify` 可做只读校验。

Antigravity 默认启用热重载。Codex 需要在启动前设置 `AGYRS_HOT_RELOAD=1`。代理会在空闲时切换工作进程，保留 `PLUGIN_DATA` 中的检查点。用 `-NoReload` 跳过本次通知，用 `AGYRS_HOT_RELOAD=0` 在启动时关闭代理。在相应的插件根目录运行 `.\bin\agyrs.exe reload --status --json` 查看切换进度。重载报告分列已切换、已一致、延后和失败的会话数。

</details>

<details>
<summary><b>Workspace 结构、开发者全检命令与安全规范</b></summary>

`scripts/hygiene/rust.mjs` 检查工作区依赖、`unsafe` 和控制台切换边界。`crates/agyrs-shell/tests/architecture.rs` 检查 Shell 七层 DAG 与生产代码行数限制。协作边界与不可退让契约见 [`AGENTS.md`](AGENTS.md) 和 [`specs/NON_GOALS.md`](specs/NON_GOALS.md)。

```bash
# L3 全量门禁校验（日常按 crate 迭代可用 `l1 <crate>` / `l2 <crate>`）
pwsh -File scripts/check.ps1 l3 -WithE2e
# 本地验收可选 drill 构建，关闭 E2E 二进制的 LTO
pwsh -File scripts/check.ps1 l3 -WithE2e -E2eProfile drill
```

安全边界与凭据脱敏说明见 [`SECURITY.md`](SECURITY.md)，贡献门禁见 [`CONTRIBUTING.md`](CONTRIBUTING.md)。

</details>

## 致谢与开源协议

本项目代码引擎最初基于 [**INK-Q/agy-fast**](https://github.com/INK-Q/agy-fast)（MIT 协议）使用 Rust 重构演进，衷心感谢 [INK-Q](https://github.com/INK-Q) 开创的 Antigravity MCP 加速思路、批量工具设计、严格上下文预算理念与视觉设计。

本项目基于 [MIT License](LICENSE) 开源。

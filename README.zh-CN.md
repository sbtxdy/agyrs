<div align="center">

<img src="plugin/assets/logo.svg" alt="agyrs logo" width="84" />

# agyrs

**面向 AI 编程代理的原生 Rust 双引擎工作台（MCP 服务 + CLI）**

[![CI](https://img.shields.io/github/actions/workflow/status/sbtxdy/agyrs/ci.yml?branch=main&label=CI&style=flat-square&labelColor=0F172A)](https://github.com/sbtxdy/agyrs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/sbtxdy/agyrs?style=flat-square&color=38BDF8&labelColor=0F172A)](https://github.com/sbtxdy/agyrs/releases)
[![GitHub Stars](https://img.shields.io/github/stars/sbtxdy/agyrs?style=flat-square&color=FACC15&labelColor=0F172A)](https://github.com/sbtxdy/agyrs/stargazers)
[![Rust](https://img.shields.io/badge/Rust-1.96%2B%20(Edition%202024)-F97316?style=flat-square&logo=rust&logoColor=white&labelColor=0F172A)](Cargo.toml)
[![零运行期依赖](https://img.shields.io/badge/runtime%20deps-0-38BDF8?style=flat-square&labelColor=0F172A)](#双引擎混合架构)
[![支持平台](https://img.shields.io/badge/platform-Windows-64748B?style=flat-square&labelColor=0F172A)](#快速开始)
[![MIT 协议](https://img.shields.io/badge/license-MIT-22C55E?style=flat-square&labelColor=0F172A)](LICENSE)

[English](README.md) · **简体中文** · [快速开始](#快速开始) · [实测对比](#实测对比) · [双引擎架构](#双引擎混合架构) · [工具一览](#工具能力一览) · [常见问题](#常见问题) · [更新日志](CHANGELOG.md)

</div>

<br />

**`agyrs`** 是一款面向 AI 编程代理（Google Antigravity 及任意标准 [MCP](https://modelcontextprotocol.io/) 客户端）的**原生 Rust 单一二进制双引擎工作台**，零外部 `rg` / LSP / Node.js / 脚本运行时依赖。它在 [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast)（Node.js，MIT 协议）开创的批量加速与上下文预算理念上用 Rust 彻底重构，并融合原生 Windows 终端调度与宿主诊断引擎，以同一套工作区提供 **MCP + CLI 双壳**能力。

**以下数据实测于 agyrs v2.0.0**

| 热态全文搜索（p50） | 36 文件变更影响面瘦身 | 跨文件故障注入容错 | 常驻 MCP 冷启与开销 |
| :---: | :---: | :---: | :---: |
| **`1.6 ms`**<br><sub>比原生 `pwsh+rg` 快 **172×** · 比 `agy-fast` 快 **31.6×**</sub> | **`-96.6%`**<br><sub>`160 KB → 5.4 KB`（缩小 **30×**）· 含跨文件调用方</sub> | **`100%`**<br><sub>测试时显式启用了严格语法检查和校验失败回滚</sub> | **`9.7 ms`**<br><sub>3 个常驻工具 · 默认内联预算 `9.8 KB`</sub> |

<p align="center">
  <img src="docs/assets/demo-benchmark-zh.gif" alt="原生工具 vs agy-fast v0.3.4 vs agyrs v2.0.0 实测对比：响应速度、上下文压缩、故障注入容错与双引擎能力" width="100%" />
</p>

## 快速开始

### 方式一：下载预编译包（Windows 推荐，免 Rust 环境）

前往 [GitHub Releases](https://github.com/sbtxdy/agyrs/releases) 下载最新 Windows `x86_64` 插件 ZIP（内含 `agyrs.exe`、`plugin/`、`skills/` 与同步脚本），解压后在目录内执行：

```powershell
pwsh -File scripts/sync-plugin.ps1
```

脚本会自动校验版本、锁安全热替换 `agyrs.exe`、渲染 `mcp_config.json` / `hooks.json` 并同步规则与技能至 `~/.gemini/config/plugins/agyrs/`。

### 方式二：源码一键编译安装（Windows）

需 **Rust 1.96+**（Edition 2024）及 C 编译器（编译内置 Tree-sitter 语法）：

```bash
git clone https://github.com/sbtxdy/agyrs.git
cd agyrs
```

```powershell
# Windows（统一双引擎 agyrs.exe，仅装代码引擎可加 -SkipShell）
pwsh -File scripts/sync-plugin.ps1
```

> [!TIP]
> **Antigravity 启用提示**：安装完成后打开侧边栏 **Customizations → Installed** 确认 `agyrs` 已开启，开启一个**新会话**即可自动激活 `SessionStart` 快照钩子与 MCP 工具。

<details>
<summary>更多配置与校验方式（标准 MCP 客户端配置、SessionStart 钩子、安装核验）</summary>

#### 标准 MCP 客户端最简配置（Windows 统一双引擎）

如果 Antigravity ACP 提示 eager 工具未启用，运行 `pwsh -File scripts/sync-plugin.ps1 -ToolLoading lazy` 并新开宿主会话。脚本会移除 `tools` 配置块，并传入 `--eager-tools none`。用 `-ToolLoading eager` 可恢复预加载。上游在 ACP 1.5.25 和 1.5.26 遇到过这个问题。[上游记录](https://github.com/INK-Q/agy-fast/issues/185)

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
        "exec": { "eager": true }
      }
    }
  }
}
```

- 可选 `SessionStart` 钩子模板：[`plugin/hooks.template.json`](plugin/hooks.template.json)
- 同步脚本全部参数（`-SkipShell`、`-ToolLoading`、`-DryRun`、`-ShellBashPath`、`-Verify`）：[`plugin/README.md`](plugin/README.md)
- 本地独立对账已装插件与源码指纹（仅适用于源码仓库；预编译 Release ZIP 不含 `Cargo.toml`，请去掉 `--check-source` 运行 `node scripts/verify-install.mjs` 或 `pwsh -File scripts/sync-plugin.ps1 -Verify`）：

```bash
node scripts/verify-install.mjs --check-source
```

- 在已登录 `agy` 的机器上运行 `node scripts/verify-antigravity.mjs` 可验收真实宿主调用。脚本把 Rust 搜索、两个符号的正文和文件版本号与本地 CLI 逐项比对。第一个参数可指定固定的 agyrs 源码副本，已有冻结基线时加 `--oracle output-oracle.json`。
- 加 `--workflows` 可验收定义搜索返回正文和版本、多片预算下的符号读取、按符号预演编辑，以及 `exec_batch` 逐项 `options` 覆盖（`verify_compact`）；其中代码工作流由宿主返回文本与同一构建 CLI 逐项比对。

</details>

## 实测对比

在真实仓库（`d:\agyrs`，11 个 Rust Crate / 386 源码文件）及独立 3 文件 Rust 故障沙盒上，对 **Antigravity 原生工具**、**`agy-fast v0.3.4`**（常驻 Node.js MCP）与 **`agyrs v2.0.0`**（常驻 Rust MCP）进行 3–5 轮串行同题实测（取 p50 中位数）（`v2.0.0` 实测基线；`v3.0–v4.1` 在此基础上进一步优化了热路径索引、AST、`direct_spawn` 直启、`digest` 摘要与校验压噪）：

| 实测场景 | 原生工具 | `agy-fast v0.3.4`（Node） | `agyrs v2.0.0`（Rust） |
| :--- | :--- | :--- | :--- |
| **MCP 冷启 + 握手** | 无常驻（每次 `pwsh` ~276 ms） | `42.0 ms` | **`9.7 ms`**（快 **4.3×**） |
| **常驻 Prompt 开销** | `0 KB` | `11.8 KB`（5 eager Schema `5.2 KB` + 规则 `6.6 KB`） | **`13.2 KB`**（`v2.0.0` 实测口径：3 eager + 9 lazy，仅多 `1.4 KB`；当前为 3 常驻 + 9 懒加载 = 12 工具，`diff-impact`、`dep-graph`、`affected-tests`、`refs`、`repo-map` 与 `pack` 走 CLI + 热 IPC 复用） |
| **单路全文搜索**（`crates/`） | `pwsh+rg` `275.8 ms` / `34.5 KB` | 冷 `82.9 ms` / 热 `50.5 ms` / `3.2 KB` | 冷 `29.1 ms` / 热 **`1.6 ms`**（AST 去噪 **`2.7 ms`**） |
| **4 路复合搜索**（文本+正则+glob+git） | 4×`pwsh` `1,291.8 ms` / `35.8 KB` | `71.7 ms` / `4.4 KB`（无 AST） | **`42.8 ms`** / `~4.6–6.6 KB`（含 AST 去噪） |
| **1,643 行大文件大纲**（`protocol.rs`） | `read_file` 需 3 轮 / `57.3 KB` | 热 `4.9 ms`（正则，仅名称无签名） | 热 **`0.7–0.8 ms`**（Tree-sitter 完整签名骨架） |
| **36 文件 Commit 影响面**（`4cdd2ce`） | `git diff` `301 ms` / `160 KB` | 无对应工具 | **`115.7 ms` / `~5.4 KB`**（缩小 **30×** + 调用方） |
| **模块依赖图与环检测**（386 文件） | 无对应工具 | 无对应工具 | 冷 `152.9 ms` / 热 **`2.7 ms`**（检出 12 环） |
| **故障注入：语法破坏 & 编译失败** | 无拦截 / 无回滚（脏盘） | 未拦截 / 未回滚（`isError: false`） | **严格语法检查在落盘前拦截了错误。启用回滚后，编译校验失败会恢复原文件。** |
| **51 个单测输出降噪**（`cargo test`） | 全量 `5.0 KB`（66 行） | `258 B`（误抓末尾 Doc-tests 报 `0 passed`） | **`425 B`**（准确聚合 `51 passed` + `log_read` 反查） |
| **轻量命令 & 4 项并发检查** | `pwsh` `276 ms` / 4 次 `1,581 ms` | `run_checks` **`48.5 ms`** / **`474.5 ms`** | `exec(bash)` `49.1 ms` / `exec_batch(bash)` `504.7 ms` |
| **后台作业、三壳与本机诊断** | 仅 `pwsh`，无文件锁排查 | 仅短同步 `run_checks` | **Bash/Pwsh/Py + `job_*` + 3 项诊断 + 脱敏审计** |

> **客观说明**：`agy-fast` 在**零编译纯 Node 部署**、**极薄 Schema（5.2 KB）**、`fuzzy` MCP 工具以及**纯同步短命令直跑（快约 30 ms）**上非常轻巧；`agyrs` 用多出约 `1.4 KB` 的常驻上下文，换来了内存级搜索/大纲速度（6×–31×）、真正的 AST 精度、原子容错安全网、架构级分析与完整 Windows 终端治理。

## 双引擎混合架构

`agyrs` 遵循**混合路由原则**：不取代原生原本就极快的单文件读取（`read_file`）与极简单处修改（`edit_file`），而是将多路检索、大文件/目录理解、跨文件原子事务与终端构建收敛到单一常驻 Rust 二进制中执行：

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/architecture-zh-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/architecture-zh-light.svg" />
    <img alt="agyrs v4.1.0 原生 Rust 双引擎混合执行架构图" src="docs/assets/architecture-zh-light.svg" width="100%" />
  </picture>
</p>

- **常驻内存工作区引擎**：OS 文件监听（`notify`）+ 分片 Trigram 倒排索引 + LRU 内容与 AST 缓存，编辑提交/回滚时同步写穿失效。
- **零 LSP 代码理解**：内置 Tree-sitter 语法与轻量扫描器，直接提供 32 语言符号大纲、API 签名骨架、注释/字符串 AST 去噪、`agyrs diff-impact` 调用方影响面、`agyrs dep-graph` Tarjan 环检测、`agyrs refs` 导入优先级符号引用、`agyrs repo-map` PageRank 骨架图与 `agyrs pack` 依赖闭包打包。
- **多文件原子事务编辑**：两阶段 CAS 提交、跨进程写锁、落盘前 Tree-sitter 检查（`syntax_check` 默认 `warn`，设为 `strict` 时拦截新增语法错误）、逆序回滚、UTF-16 BOM / CRLF 保真、默认 `cwd` 写入与 `verify_cwd` 隔离（支持 `--writable-dir`、`AGYRS_WRITABLE_DIRS`、多根工作区兄弟根或 `AGYRS_ALLOW_OUTSIDE_CWD=1` 放行）、可配会话检查点（默认 `128 MiB`，可通过 `AGYRS_CHECKPOINT_MAX_BYTES` 调节），以及内联 `verify`（`rollback_on_verify_fail` 默认 `false`，设为 `true` 时校验失败会撤回本次编辑）。
- **原生 Windows 进程与句柄隔离**：三运行时干净冷启（零空闲预热进程）、`PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 句柄白名单、单命令与服务端双层 Job Object 清理孤儿树、布尔环境变量失败即闭（fail-closed）校验、按 profile 与只读权限作用域裁剪的 4 份 MCP Skill Prompt/Resource（`skill://agyrs-*/SKILL.md`）、自动凭据脱敏审计，以及亚毫秒级进程内端口/文件锁诊断。

## 工具能力一览

完整参数、边界与内联 Schema 可运行 `agyrs schema [TOOL] --pretty` 查看，不可退让契约见 [`specs/NON_GOALS.md`](specs/NON_GOALS.md)。

### 代码引擎（`mcpServers.agyrs`）

| 工具（MCP / CLI） | 核心功能 | 关键特性 |
| :--- | :--- | :--- |
| `batch_search` / `agyrs search` | 文本、正则、Glob 与只读 Git 并行检索 | 进程内 ripgrep、MCP 内存 Trigram 剪枝 / CLI 单遍融合扫盘、AST `enclosing`（`def`/`ref` 与注释/字符串去噪）、目录 Glob、自动 UTF-8/GB18030 回退、CLI `--fuzzy` 路径模糊排序 |
| `read_slices` / `agyrs read` | 按路径分页读文件，也可指定行范围、命中行或符号名；同名候选附行范围 | 返回行号与内容版本；编辑时可传 `expected_rev` 或单文件统一补丁 `patch` |
| `checkpoint` / `agyrs checkpoint` | 标记、查看或撤回当前会话的编辑 | `mark/list/diff/rollback`，支持按路径预演，手改文件默认报冲突 |
| `agyrs affected-tests` | 根据路径或 Git 变更建议测试 | 仅走 CLI（自动复用常驻 `--ipc` 热缓存）；`diff-impact --with-tests` 也可查看建议；候选测试单独标记 |
| `quick_outline` / `agyrs outline` | 符号大纲与 API 签名骨架 | Tree-sitter + 轻量格式、目录 `names` 视图、`filter` 与精确多符号 `symbols[]`、`--signatures` |
| `apply_edits` / `agyrs apply` | 多文件原子批改、重命名、新建与删除 | 扁平单 hunk 简写或 `hunks[]`、整行 `end_target` 与 `insert`、正则 `$1`/`\1`、`syntax_check`、`strict_rev`、`verify`（`verify_timeout_ms`）+ `rollback_on_verify_fail`、改后 `[api-impact]` 轻预警 |
| `agyrs diff-impact` | AST 级 Git Diff 摘要与调用方影响面 | 仅走 CLI（自动复用常驻 `--ipc` 热缓存）、纯 Rust `gix-odb` 直读（回退 `git cat-file --batch`）、支持 `ref`/`a..b`/`a...b`/`main...WORKTREE`、纳入未跟踪源码与构造函数调用方 |
| `agyrs dep-graph` | 静态模块依赖图与循环依赖检测 | 仅走 CLI（自动复用常驻 `--ipc` 热缓存）、增量图缓存、JS/TS monorepo 与 `tsconfig.json` `references`/`extends`、Rust/Py/Go/C/C++/Vue/Svelte、焦点作用域 Tarjan SCC |
| `agyrs refs` | 零 LSP AST 定义发现与跨文件引用 | 仅走 CLI（自动复用常驻 `--ipc` 热缓存）、自动发现定义与 `--def-file` 锚定、构造函数调用匹配、按导入关系分层排序（`--no-imports` / `--exclude-tests`） |
| `agyrs repo-map` | Personalized PageRank 全仓 AST 骨架图 | 仅走 CLI（自动复用常驻 `--ipc` 热缓存）、全局 / `--focus` / `--diff` 图排序、`DualBudget` 下的 `auto`/`signatures`/`names` 自适应降级骨架 |
| `agyrs pack` | 带目录树与 Token 统计的依赖打包器 | 仅走 CLI（自动复用常驻 `--ipc` 热缓存）、路径/Glob/`--diff` + `--from-deps` 闭包、`--compress none\|deps\|skeleton`、跳过二进制与 lockfile、支持 `--out` 原子落盘 |
| `agyrs verify` | 压缩噪声的构建/测试校验器 | 受控 `CI=1 NO_COLOR=1` 捕获、短通过原样保留、Cargo 多目标汇总、按根因折叠重复诊断，附多处源码上下文 |
| `session-start` / `agyrs snapshot` | 毫秒级工作区速览（`SessionStart` 钩子） | 并发运行 `git log` 和 `git status`（拆分 `Modified`/`Untracked`）+ 项目清单与顶层目录树 + 规则超限预警 |

### Windows 终端与诊断引擎（`mcpServers.agyrs`）

| 工具（MCP / CLI） | 核心功能 | 关键特性 |
| :--- | :--- | :--- |
| `exec` / `agyrs exec` | 前台命令执行 | 支持 `bash`/`pwsh`/`python`、`direct_spawn` 直启（`AGYRS_SHELL_DIRECT_SPAWN`）、UTF-8/GB18030/UTF-16LE 流式防乱码、`options.verify_compact` 构建压噪与 `options.digest` 结构摘要。MCP 前台等待 `foreground_wait_ms` 到期或调用被取消时，可将仍在运行的命令交给后台。命令达到 `timeout_ms` 时会尝试终止进程树。一次性 CLI 等待命令结束，取消时终止进程树 |
| `exec_batch` | 并行或串行命令门禁 | 并发执行、轻量 DAG 编排（`id`/`after`/`after_any`、`$OUT_<id>`/`$FILE_<id>`）或串行门禁（`concurrency: 1`、`fail_fast` 主动中止在途项、`omit_passing_output`、逐项 `options` 覆盖、`verify_compact: "on_fail"`、`options.digest`） |
| `log_read` | 日志快照、分页续读与 RE2 正则筛选 | 磁盘转存分页、动态紧凑首屏拟合、`options.verify_compact` / `options.digest`、`read_hint` 行首直跳、跨页 ANSI/GB18030 有界恢复 |
| `job_start` / `job_wait` / `job_list` / `job_kill` | 托管后台作业生命周期 | `ready.text` / `ready.port`（内核 TCP 归属校验）、`abort_on_text` / `abort_on_error`、`CTRL_BREAK_EVENT` 优雅停机与整树清理 |
| `agyrs doctor` / `port-listeners` / `file-locks` | 原生只读体检与故障排查 | 原生 CLI 子命令（支持 `--json`），覆盖宿主环境、端口占用与文件锁 |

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
agyrs diff-impact --base main...WORKTREE --with-tests
agyrs affected-tests crates/agyrs-core/src/lib.rs
agyrs dep-graph crates/agyrs-core/src/lib.rs --direction both
agyrs refs Registry::select --def-file crates/agyrs-app/src/registry.rs --exclude-tests
agyrs repo-map --focus crates/agyrs-core/src --mode auto --max-files 30
agyrs pack crates/agyrs-core/src --from-deps 1 --compress deps --out context.md
agyrs verify --timeout 120 cargo test --workspace
agyrs schema batch_search --pretty

# Windows 终端与诊断 CLI
agyrs doctor --json
agyrs port-listeners 8080 --check-excluded --json
agyrs file-locks "D:\path\to\file.lock" --json
printf '%s' '{"command":"echo ok"}' | agyrs exec --stdin-json
```

## 常见问题

<details>
<summary><b>为什么 Windows 下跑短命令或 <code>exec_batch</code> 推荐选 <code>shell: "bash"</code>？</b></summary>

Windows 上每次冷启 `pwsh.exe` 都要承担约 `260–350 ms` 的 .NET 运行时初始化开销；实测 `exec(bash)` 执行 `git status` 仅 **`49.1 ms`**（比 `pwsh` 快 5.6×），4 项并发 `exec_batch(bash)` 仅 **`504.7 ms`**（而 `exec_batch(pwsh)` 并发起 4 个 `.NET` 进程会涨到 `934 ms+`）。因此除明确依赖 PowerShell 语法的命令外，优先选 `bash`。

</details>

<details>
<summary><b>12 个 MCP 工具会不会占用大量 Prompt 上下文？</b></summary>

默认常驻 `batch_search`、`apply_edits` 和 `exec`，其余 9 个工具按需加载；`diff-impact`、`dep-graph`、`affected-tests`、`refs`、`repo-map` 与 `pack` 仅走 CLI 并自动复用常驻 `--ipc` 热缓存。Turn-0 门禁要求常驻工具 Schema 合计不超过 11,500 字节，初始前缀不超过 22,000 字节。代码工具内联输出默认 9,800 字节、Shell 紧凑首屏默认 9,216 字节（避免触发反重力 ~10 KB 截断线）。

</details>

<details>
<summary><b>装了 <code>agyrs</code> 后，还会用到内置 <code>read_file</code> / <code>edit_file</code> 吗？</b></summary>

需要全文且已知文件不超过 800 行时，用 `read_file` 整读。已知行段用 `read_slices` 或 `read_file` 按范围读。长度未知时，先搜索符号或取大纲。普通单文件改写（支持 `Edits[]`）走 `edit_file`，单条只读 `git`、依赖 `ANTIGRAVITY_*` 宿主令牌的命令及高危远端/不可逆命令走原生 `run_command`；而多路检索、大文件大纲、跨文件原子重构、依赖查环、噪声构建压缩与后台终端托管则交给 `agyrs`。

</details>

<details>
<summary><b>正在运行 MCP 服务时如何安全升级 <code>agyrs.exe</code>？</b></summary>

运行 `pwsh -File scripts/sync-plugin.ps1` 完成升级。需要核对安装文件和二进制指纹时，升级后再单独运行 `pwsh -File scripts/sync-plugin.ps1 -Verify`。脚本不会强杀运行中的宿主进程，而是通过同目录改名旧映像实现锁安全热替换，保留用户自定义规则与配置，并自动通知启用了 `--hot-reload`（Windows 模板默认开启；`-NoReload` 仅跳过本次同步发送 reload 信号，关闭常驻 `--hot-reload` 代理应在 `mcp_config.json` `env` 设置 `AGYRS_HOT_RELOAD=0`，重跑 `sync-plugin.ps1` 也会自动剥离 `args` 中的 `--hot-reload`）的常驻代理在空闲时无损蓝绿切换新进程，无需重启会话（也可通过 `agyrs reload --status` / `agyrs reload` 手动查看或触发）。

</details>

<details>
<summary><b>Workspace 结构、开发者全检命令与安全规范</b></summary>

完整架构守卫、协作边界与不可退让契约见 [`AGENTS.md`](AGENTS.md) 与 [`specs/NON_GOALS.md`](specs/NON_GOALS.md)。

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

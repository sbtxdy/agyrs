<div align="center">

<img src="plugin/assets/logo.svg" alt="agyrs 标志" width="72" />

# agyrs

**在 Windows 上用 AI 编程助手搜索、修改和测试代码**

[![CI](https://img.shields.io/github/actions/workflow/status/sbtxdy/agyrs/ci.yml?branch=main&label=CI&style=flat-square)](https://github.com/sbtxdy/agyrs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/sbtxdy/agyrs?style=flat-square)](https://github.com/sbtxdy/agyrs/releases)
[![MIT](https://img.shields.io/badge/license-MIT-22C55E?style=flat-square)](LICENSE)

[English](README.md) · **简体中文** · [快速开始](#快速开始) · [操作示例](#操作示例) · [配置参考](docs/configuration.md) · [更新日志](CHANGELOG.md)

</div>

`agyrs.exe` 是用 Rust 编写的 [MCP](https://modelcontextprotocol.io/) 服务和命令行工具。
在 Antigravity 或其他 MCP 客户端中，你可以让它查找调用方、预览跨文件修改，再验证结果。
静态分析开箱即用。需要语义信息时，工具才会启动本机语言服务器。

## 快速开始

1. 从[发布页](https://github.com/sbtxdy/agyrs/releases)下载 `windows-x86_64` ZIP 并解压，无需安装 Rust。
2. 在解压目录打开 PowerShell 7。默认安装和完整校验需要 Node.js 20+。
3. 运行下方命令安装并校验 Antigravity 插件。不同版本请以压缩包内的 README 为准。

> [!WARNING]
> 升级前，请把个人文件备份到插件目录外。
> Antigravity 安装脚本会清理额外的规则、技能和资源。请先确认[升级影响范围](#升级)。

```powershell
pwsh -File scripts/sync-plugin.ps1
```

在 **Customizations → Installed** 启用 `agyrs` 后新开会话。如果只需代码工具，安装时加 `-SkipShell`。
加 `-Verify` 只读校验已有安装。使用发布包且只需基础安装检查时，可加 `-HostTarget Antigravity`。

**可以先这样问编程助手**

> 用 agyrs 找出这个项目处理配置错误的代码，列出定义、两个调用方和最相关的测试。先不要改文件。

### 从源码构建

需要 Git、Rust 1.96+、x64 版 MSVC C++ 生成工具和 Windows SDK。默认的源码检查还需 Node.js 20+。运行完整的 L3 + E2E 请与 CI 一样使用 Node.js 26。[预验证](docs/configuration.md#preverification)需要 `--permission` 和 `--test-isolation=none` 参数。

```powershell
git clone https://github.com/sbtxdy/agyrs.git
cd agyrs
cargo build --locked --release -p agyrs-app
```

构建后可单独使用 `target/release/agyrs.exe`。若要从源码直接安装插件，在仓库根目录运行上面选好的同步命令即可，脚本会自动构建。
如需复用已有的构建产物，请加 `-BinaryPath target/release/agyrs.exe`。

### 其他 MCP 客户端

下面是只读配置示例。请把可执行文件和项目目录两处路径换成本机的实际路径。

```json
{
  "mcpServers": {
    "agyrs": {
      "command": "C:/tools/agyrs/agyrs.exe",
      "args": ["mcp", "--workspace", "D:/work/project", "--profile", "code", "--read-only"]
    }
  }
}
```

移除 `--read-only` 后即可编辑。把 `code` 换为 `code+verify` 后还可用 `verify_delta` 比较已有的验证记录。
这两种配置都禁止执行命令，包括格式化和编辑时附带的验证。启用执行权限前请先阅读[权限与数据存储说明](SECURITY.md)。

## 操作示例

以下命令假设 `agyrs.exe` 已加入 `PATH`，也可以用可执行文件的绝对路径。
先确认当前程序支持哪些工具、语法和宿主默认配置。

```powershell
agyrs schema --manifest
agyrs schema batch_search --pretty
agyrs schema --host antigravity inspect
agyrs doctor --json
```

### 查找实现和调用方

在 agyrs 源码根目录，查找缓存失效逻辑，查看调用方和相关测试。

```powershell
agyrs search --mode totals invalidate_paths -p crates/agyrs-core
agyrs analyze task_context --symbol WorkspaceEngine::invalidate_paths --def-file crates/agyrs-core/src/workspace/mod.rs
agyrs read crates/agyrs-core/src/workspace/mod.rs::WorkspaceEngine::invalidate_paths~1
agyrs affected-tests crates/agyrs-core/src/workspace/mod.rs
```

这个方法调用了 `update_mutated_paths`。影响分析会分别列出直接调用方和共用此函数的其他入口。
静态分析可能遗漏动态调用。工具只会建议检查命令，确认后再执行。

### 预览和应用修改

读取命令里的 `~1` 会多显示上下各一行。下面预览对方法上方注释的修改。

```powershell
agyrs apply --path crates/agyrs-core/src/workspace/mod.rs --target "already-warm indexes" --replacement "cached indexes" --dry-run --show-diff
```

预览应显示一处替换、零个文件被修改。若修改计划保存在 JSON 文件中，可用 `agyrs apply --json-file patch.json --dry-run --show-diff` 预览。

通过 MCP 实际修改时，请保持同一会话。支持 `cwd` 的工具都传入工作区绝对路径。

1. 调用 `checkpoint` 并传入 `{"action":"mark","label":"before"}` 标记修改前的状态。把完整搜索正文或 `read_slices` 返回的源码 `rev` 填入 `expected_rev`。`view_rev` 只用于比较报告。
2. 用 `apply_edits` 预览，设置 `dry_run:true`、`show_diff:true` 和 `strict_rev:true`。对支持语法检查的代码，加 `syntax_check:"strict"` 拦截新语法错误。
3. 确认差异后，带上 `plan_id` 和原修改内容、原选项，去掉 `dry_run` 后应用。预览格式化结果时同时传 `format:true` 和 `preview_format:true`。这会执行项目格式化器，可能产生副作用，请只运行可信程序。提交时保留 `format:true`，去掉两个预览开关。若源码已变，重新读取并预览。对可信的 Node 测试，可用 [preverify 和 candidate_id](docs/configuration.md#preverification) 在写入前对照两个副本。请从工作区根目录操作，暂不支持含 `.git` 指针文件的 Git 关联工作树和子模块。
4. 分别查看 `write`、`verify` 和 `rollback`。附带的验证在写入后运行。如需在同步验证失败时回滚，请提前设置 `rollback_on_verify_fail:true`。
5. 调用 `changes` 时传入 `{"target":"before"}` 核对标记后的改动。省略 `target` 会从 `initial` 开始比较。需要撤回时，先用 `checkpoint` 预览回滚，再带上返回的 `plan_rev` 确认。指定标签只撤回标记后的事务，`last` 只撤回最近一次事务。

### 验证修复

在源码仓库中，修改前后各运行一次相同的检查。两次使用同一工作区、会话和私有数据目录。

```powershell
agyrs verify --record --session-id dev -- cargo test -p agyrs-core
```

第二次运行后，用 `agyrs verify-delta --session-id dev --json` 比较结果。先看 `state`，为 `compared` 时再看 `summary.complete` 判断比对证据是否完整。按测试名筛选时，即使命令成功，也可能得到 `state:"incomplete"` 和 `summary:null`。`verify` 表示记录状态，为 `incomplete` 或 `stale` 时请查看原始回执和命令退出码。`verify-delta` 成功退出只表示查询完成。查看 `tests` 确认是否执行了测试。`tests:"zero"` 表示没有运行任何测试。

## 工具一览

**Antigravity** 默认启用 15 个工具，常驻 `batch_search`、`apply_edits`、`read_slices` 和 `exec`，其余 11 个（含 `quick_outline`）按需加载。

- 在一次 `batch_search` 中按函数名批量查找，给 `text` 或 `regex` 查询设置 `queries[].definition_body:true` 可优先获取正文和源码版本。零上下文下，`enclosing_role:"def"` 命中 1–4 个定义，或 `enclosing:true` 按单个标识符或 `fn 名称` 查到唯一定义时，会尝试自动返回 2–16 行、最多 512 个 UTF-8 字节的完整正文。自动展开要求结果完整、版本一致、预算足够，可用 `definition_body:false` 关闭。预算允许时，简单的 Rust 方法若直接转调 `self` 上的另一方法，还可附带同一 `impl` 中唯一候选的签名，每批只显示一次。 查找少量同名 Rust 方法及其引用时，`enclosing:true` 还可用 `[scope L…]` 显示附近的 `impl` 或接收者声明原文，并附文件版本，供核对归属，不推断类型。
- 显式请求的正文放不下时，搜索按编码合并精确行段，给出 `read_slices` 请求。同一工作区和编码的已知缺口一次补齐。同文件多个符号放进 `symbols`，独立行段各占一项，展开后每次最多 30 项。保留必要的写后核验。
- 只给出一个源码路径且需要分页时，MCP 首屏默认以 4 KiB 为目标，启用扩展读取时为 2,560 字节。能一次返回的文件仍完整显示。未知位置可用顶层 `preview_lines: 80` 预览。多项搜索超出预算时，`[spill Q2 L60-74]` 指向暂存文件中第 2 项结果所在的第 60–74 行。

不熟悉项目时，可先调用 `analyze` 并传入 `{"action":"task_context","query":"修复缓存失效"}`。省略 `query` 可查看模块地图。

| 任务 | MCP 工具 |
| --- | --- |
| 查找代码或按范围读取 | `batch_search`、`quick_outline`、`read_slices` |
| 查调用方、依赖和受影响的测试 | `analyze`、`inspect`、`trace` |
| 修改代码 | `apply_edits`、`rename_symbol`、`code_actions` |
| 查看、比较或撤回改动 | `changes`、`verify_delta`、`checkpoint` |
| 执行命令和找回输出 | `exec`、`exec_batch`、`log_read` |
| 在同一连接上管理作业 | `job_start`、`job_wait`、`job_list`、`job_kill`、`log_read` |

要启用四个可选的作业工具，请在安装时用 [`-ShellTools`](plugin/README.md#antigravity-settings) 指定工具列表。
未启用 `job_wait` 时，MCP 的 `exec` 和 `exec_batch` 同步执行，超时上限为 120 秒。脚本可选 Git Bash、PowerShell 7 或 Python。
直接调用本机程序时，传入 `program` 和 `args`，省略 `command`、`shell` 和 `login`。用 CLI 查看 Node.js 版本可执行 `agyrs exec --program node --arg --version`。

## 常用配置

在服务启动前设置这些选项。宿主的覆盖规则、高级选项和实验开关见[配置参考](docs/configuration.md)。

| 设置 | 作用 |
| --- | --- |
| `AGYRS_LSP_DISABLE=1` | 在服务启动时停用语言服务器。单次 CLI 纯静态查询还需加 `--no-ipc`。`rename_symbol` 和 `code_actions` 依赖语言服务。 |
| `AGYRS_INDEX_DISK_CACHE=0` | 停用磁盘索引复用。默认缓存可能包含源码。 |
| `AGYRS_MAX_INLINE_BYTES` | 设置单次响应的字节上限，建议不超过客户端限制。 |
| `AGYRS_SHELL_SCRUB_ENV=1` | 过滤子进程继承的环境变量。Antigravity 安装时加 `-ScrubEnv`。 |

## 升级

Antigravity 默认安装到 `~/.gemini/config/plugins/agyrs/`。
在原同步命令后加 `-DryRun` 预览升级。预览会列出将移除的顶层规则和技能，可能不会逐一显示目录内的文件。
Antigravity 默认保留自定义的 `rules/AGENTS.md` 和 `hooks.json`。详见[受管文件与自定义钩子](plugin/README.md#upgrade-and-file-ownership)。

确认后去掉 `-DryRun` 执行升级。安装器先将旧程序改名，再将已校验的新程序移到原路径。运行中的 MCP 会话继续使用旧版本。请等同步完成后再新开会话。

## 常见问题

- **端口或文件被占用。** 把 `agyrs port-listeners 8080 --json` 或 `agyrs file-locks "D:\work\project" --json` 中的端口、绝对路径换成实际值。这两条命令只查询，不会终止进程。
- **找不到工具。** 检查所选配置和[宿主设置](plugin/README.md)。如 Antigravity 报预加载错误，同步时加 `-ToolLoading lazy` 后新开会话。
- **结果不完整。** 查看 `scan_complete` 和 `reasons`。在原会话、原工作区用 `cursor.arguments` 调用 `cursor.tool`。版本不匹配时重新查询。
- **测试日志只有摘要。** 在原连接上用 `log_id` 调用 `log_read` 读取已保留的输出。检查 `stdout_log_truncated` 和 `stderr_log_truncated` 判断日志是否有缺失。后台命令用 `job_wait` 等待退出。`status_known:false` 表示结果未知。
- **需要审批。** 遇到 `HOST_APPROVAL_REQUIRED` 时走宿主审批流程。重试前查看编辑回执。若显示 `effects: unknown`，先核对磁盘上的文件。

**终端命令拥有当前 Windows 账户的权限。** 即使启用了环境变量过滤，命令输出、作业日志和验证结果仍可能含有敏感信息。
分享前请先脱敏。存放检查点、索引和较大查询结果的 `PLUGIN_DATA` 私有目录应位于工作区外。

[搜索与分析指南](skills/agyrs-code-intel/SKILL.md) · [编辑与终端指南](skills/agyrs-edit-shell/SKILL.md) · [安全说明](SECURITY.md) · [贡献指南](CONTRIBUTING.md) · [技术取舍](specs/NON_GOALS.md)

agyrs 源于对 [INK-Q/agy-fast](https://github.com/INK-Q/agy-fast) 的 Rust 重写，采用 [MIT 许可证](LICENSE)。

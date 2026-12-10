# Non-Goals & 不可退让契约

> 仅保留无法由编译器、Clippy、`architecture.rs`、`contract_snapshot.rs` 或 `check-hygiene.mjs` 自动推导的故意取舍与跨模块边界。

## 1. 代码引擎（Code Engine）

- **进程与缓存**：一次性 CLI 不暗起后台守护或文件监听（仅显式 `agyrs mcp --ipc` 短连，工具转发按 `debug`/`release` 构建配置隔离、`InvalidatePaths` 缓存失效跨配置互通；`--no-ipc` 一次性命令退出前必回收自启 LSP 子进程）；热切换仅在显式 `--hot-reload`（或 `AGYRS_HOT_RELOAD=1`）下作薄 stdio 代理且不持 `<plugin_dir>` 目录监听句柄；持久化缓存、增量索引（`AGYRS_INDEX_DISK_CACHE`）、会话撤回检查点、大结果落盘与 Hook 状态仅存于工作区外 `PLUGIN_DATA` 私有目录（`AGYRS_PLUGIN_DATA` / `PLUGIN_DATA` / `%LOCALAPPDATA%\agyrs\data`），绝不写工作区或生成 `.agyrs`。
- **`batch_search`**：Git 查询严格只读（`branch`/`tag` 仅放行精确只读白名单并强制 `core.editor=false`）；冷扫描读取文本与句柄 `FileFingerprint` 原子绑定防缓存投毒；Windows 暖索引对大小写不一致子路径先对齐索引拼写，与新会话返回相同磁盘路径拼写。
- **`quick_outline` & `read_slices`**：纯语法提取，零 LSP/类型推导/宏展开；不叠加 `imports` 参数（归 `analyze` / `dep-graph`）；不做整文件倾倒（仅大输出溢出时落盘只读文件并返回区间读提示）；不把 `method` 并入 `fn|func|function|def` 同义词。超深数千层嵌套 Rust `use` 等极端病态 AST 不改写手写状态机。
- **`apply_edits`**：会话撤回检查点按 `workspace + session` 隔离并存于工作区外私有存储（仅临时测试使用一次性 temp 目录），绝不写工作区；不支持 `sequential` 链式 hunk 或纯行号盲替换；`expected_rev` 过期时自动套用要求旧上下文唯一；新建保留显式 UTF-8 BOM，覆写沿用磁盘编码；`format: true` 受执行权限门控并在持文件锁前以原编码/BOM/行尾规范管道格式化。独占落盘硬链接回退失败不删既有目标；部分回滚失败及非 `--no-ipc` CLI 本地写盘须通知常驻 IPC 失效缓存；检查点不在持全局会话锁期间等待文件锁；`verify` 失败且 `rollback_on_verify_fail == false` 仍返回 `is_error == false`。并发外进程独占锁下 `verify` 内联回滚的细粒度锁归因属系统边界。
- **`analyze` 与跨文件 LSP 能力**（`diff-impact` / `dep-graph` / `affected-tests` / `refs` / `repo-map` / `pack` / `diagnostics` / `semantic-refs`、`rename_symbol` 与 `verify`）：8 项只读分析引擎通过 Lazy MCP 工具 `analyze(action: ...)`（`readOnlyHint: true`）暴露，保留原 CLI 子命令及 `--ipc` 缓存复用；`verify` 仍仅 CLI / 内联触发；`diagnostics` / `semantic_refs` / `rename_symbol` 仅在显式调用时按需懒启本机已有 LSP（`rust-analyzer` / `typescript-language-server` / `basedpyright-langserver` / `pyright-langserver` / `gopls`，支持 `AGYRS_LSP_DISABLE` 关闭），不可用时前两项自动降级至 Tree-sitter 并在输出首行显式标注，而 `rename_symbol`（LSP `WorkspaceEdit` 转 CAS `apply_edits` 原子落盘）拒绝无 LSP 盲改。调用方与差异右端来自同一版本；`diff-impact` 未跟踪列表用 `-z` 并透传截断或失败状态；`dep-graph` 跟踪含非 `tsconfig*` 命名 `extends`/`references` 配置指纹；`affected-tests` 合计零用例仅验证编译；`refs` 沿用零 LSP 的 AST 定义发现与导入优先排序；`repo-map` 与 `pack` 基于全仓静态导入图与既有 AST 骨架渲染，不引入在线分词器模型。
- **内嵌 MCP Apps（`ui://`）**：复用同一 `agyrs` 进程提供 `ui://agyrs/workbench` 与 `ui://agyrs/inline-card`（MIME `text/html;profile=mcp-app`，声明空域 `csp`）；7 个纯 UI 后端工具（含 `aux_pane` 入口 `ui_workbench_overview` 与 6 个子工具）全部强制声明 `_meta.ui.visibility: ["app"]`（零 Turn-0 模型 token 且不写入模型 `instructions`）；支持 `AGYRS_MCP_APPS=0` 全局关闭，保留非 UI `content[0].text` <= `9,800 B` 的独立硬预算。

## 2. Windows 终端与诊断引擎（`agyrs-shell` / `agyrs-win32`）

- **执行与环境**：每次执行均为干净冷启，不维护预热 shell 池；不自动改写用户命令文本；高危命令（`git push`/`reset --hard`/强删/写只读目录等）由内置门禁拦截并返回 `HOST_APPROVAL_REQUIRED` 引导改走宿主 `run_command`；默认启用输出侧 Secret 脱敏（`AGYRS_SHELL_REDACT_OUTPUT=1`）并保留 `AGYRS_SHELL_SCRUB_ENV=1` 显式开启；UNC/网络路径永不写入本地缓存，本地 `PATH` 命中缓存须校验沿途目录 `mtime`（Bash 模式排除 `.com`，PowerShell 模式对齐 `Get-Verb` 与默认内置别名）；追加注册表 `Path` 严禁重排宿主 `PATH`，不覆盖非空 `LANG`/`LC_ALL`。纯库级 `exec::launch` 手动传入空 `env` 且无 `extra_env` 不作额外兜底。
- **作业、分页与诊断**：不提供跨会话持久化作业；默认禁用 `job_wait` 时 `exec` 同步等待至多 `FOREGROUND_MS` 而不交接不可达 `job_id`；启用作业时仍不主动杀自然退出的后台子进程，不为淘汰后代启常驻轮询线程；DAG `$FILE_*` 临时目录随 `HandedOff` 下游作业保活至终结。随机偏移分页严禁 O(N) 重扫，UTF-16LE 窗口按偶字节边界对齐读取；等待超时返回可续传偏移；3 项诊断仅 CLI 触发、严格只读且脱敏，不宣称沙箱拦截。
- **`.cmd`/`.bat` 直启回退边界**：`Pwsh` 遇同名 `.ps1` 遮蔽即跳过直启；`Bash` 仅放行无 MSYS POSIX 路径风险的显式 `.cmd`/`.bat` 调用，永不为裸命令名自动补全 `.cmd`/`.bat`；参数含 `"` 或非 `\t` 控制字符、批处理路径含控制/元字符或尾随 `\`、UNC 或 ≥248 UTF-16 码元 `cwd`、命令行超 `8,191` UTF-16 码元、或含 `%` 且显式设置 `CD` 环境变量时均静默回退真实 shell（`None`），缺失或无效 `COMSPEC` 亦干净回退。
- **IOCP 与 Job 完成端口边界**：stdout/stderr 管道复用按需启停的共享 Win32 IOCP（64 KiB 单槽背压与 `CancelIoEx` 清理），到达 `EXIT_DRAIN_HARD_CAP_MS` 后释放 OS 句柄与缓冲而不杀自然退出的后台孙进程；若受限容器拒绝 `JobObjectAssociateCompletionPortInformation`，`ProcessHandle` 自动回退至 `WaitForSingleObject` 等待线程。

## 3. 插件同步与生命周期 Hooks（`plugin` / `scripts`）

- **锁安全热替换与配置隔离**：通过同目录改名旧 `.exe` 安全替换；`--hot-reload` 继承并预置客户端 `roots/list`、`active_roots` 与 `session_default_root`（新 worker 就绪即可跨兄弟根操作），关闭宽限期覆盖 IPC 取消回滚（6s）与串联排空链路（40s），存在未完成前沿调用或运行中作业时延迟切换；不静默覆盖用户 `hooks.json` 与 `rules/AGENTS.md`。
- **生命周期 Hooks 与热重启检查点**：支持 `SessionStart`、`PreToolUse`、`PostToolUse`、`PreInvocation` 四个宿主 Hook 覆盖内置 `edit_file|write_file`（只读拦截、外部快照进统一 `PLUGIN_DATA` 检查点与首轮漂移提醒）；持久化检查点跨 `--hot-reload` 保留，仅临时内存/temp 测试检查点触发重置告警；Supervisor 独立写通道重构与冷建库异步取消暂缓。
- **故意不兜底的窄竞态与 OS 边界**：
  - 多工作区并发下全局检查点预算底线的跨工作区标签淘汰。
  - 冷启动 `job_start` 与内嵌 `ExecutionService::close` 的并发关闭竞态。
  - Windows 上并发 `job_kill(discard: true)` 与 `log_read` 触发的 `STATUS_DELETE_PENDING`。
  - Windows Restart Manager 查询文件锁（`file-locks`）时可能阻塞在内核或驱动持有的锁上。

## 4. 明确接受的低频与理论边界

- **搜索与解码极限**：`TailRing` 超 64 MiB 跨页回绕且遇跨页未闭合 ANSI 与半截 UTF-8 序列、无扩展名普通文件与 `DEFAULT_IGNORE_DIRS` 同名、显式 `encoding: "utf8"` 遇损坏 UTF-8 BOM 时损失解码保留 `\u{FEFF}`、以及超大仓触发 5 万文件 `exclude_tests` 回落共享路径列表均属明确接受的低频取舍。
- **Git / AST 极低频形态**：Git 纯 `reftable` 引用存储后端与跨行/嵌套构造器调用启发式识别暂不纳入静态索引范围（`use {}` 万层极端病态嵌套沿用第 1 节上限守卫）。
- **直启词法取舍**：`direct_spawn` 在 `Runtime::Pwsh` 下有意保留未加引号的单横线含 `.` 参数（如 `-Dfoo.bar=1`、`-I.`、`-mhttp.server`）为单个完整 `argv`，不复刻 `pwsh.exe` 按 `.` 拆分的词法怪癖。

# Non-Goals & 不可退让契约

> 仅保留无法由编译器、Clippy、`architecture.rs`、`contract_snapshot.rs` 或 `check-hygiene.mjs` 自动推导的故意取舍与跨模块边界。改动下列语义或新增公共能力前必须先核对本清单。

## 1. 代码引擎（Code Engine）

- **进程与缓存边界**：CLI 一次性执行保持 `workspace_engine = None`，严禁悄悄拉起后台守护或文件监听（仅显式 `agyrs mcp --ipc` 按需短连宿主）；运行态热切换仅在显式 `agyrs mcp --hot-reload`（或 `AGYRS_HOT_RELOAD=1`）下作为薄 stdio 代理运行，通过 Named Pipe 控制面或空闲轻 `stat` 检测新二进制并蓝绿交接子 worker，不持 `<plugin_dir>` 目录级监听句柄；所有目录表、Trigram 与 AST 缓存仅驻留内存，绝不往用户仓库写入 `.agyrs` 等隐藏缓存；`agyrs-core` 零 Tree-sitter 依赖，禁放工具名、Schema 或示例。
- **插件资源**：代码引擎技能由插件目录分发，快照由 SessionStart 或 CLI 提供。Windows Shell 的 MCP 日志资源仅支持按句柄读取（`resources/list` 不列举跨工作区历史日志）。
- **`batch_search`**：`-w`（`wordBoundary`）对文本和正则均保持 ASCII 词字符集 `[A-Za-z0-9_$]`，不发明跨符号边界；`type: "git"` 严格只读；目录扫盘跳过 `>8 MiB` 文件（`DIR_SEARCH_MAX_FILE_BYTES`）且单文件命中封顶 `100` 条（`DIR_PER_FILE_CAP`）；未命中内存索引激活条件（非目录、`includeIgnored`、穿透隐藏目录或非常规编码）时透明降级为并行/融合扫盘并保持输出契约一致；AST 能力仅经 `Arc<dyn agyrs_core::AstAnalyzer>`。
- **`quick_outline`**：纯语法提取，零 LSP/类型推导/宏展开；不叠加 `imports` 列表参数（由 `dep_graph` 负责）；不做整文件全文倾倒；不把 `method` 并入 `fn|func|function|def` 同义词（0 匹配时列出 `available kinds: ...`）；大纲保留 names / standard / signatures 三种显示模式，行范围和符号体由 `read_slices` 读取。
- **`apply_edits`**：会话撤回快照仅存于用户私有临时区（默认 `128 MiB`，可通过 `AGYRS_CHECKPOINT_MAX_BYTES` 在 `16 MiB..=1 GiB` 间调节），绝不写入工作区；不支持 `sequential` 链式 hunk 或纯行号盲替换（必须锚定文本）；`dryRun: true` 跳过 `verify`；默认拦截逃逸 `cwd`；可重复指定 `--writable-dir`、设置 `AGYRS_WRITABLE_DIRS` 或由多根工作区自动授权兄弟根（文件写入与 `verifyCwd` 共用同一写边界），`--read-only-dir` 优先；提交成功且 `rollbackOnVerifyFail == false` 时，即使 `verify` 失败仍须返回 `is_error == false` 与 `[effects: applied — ...]`；参数增删须同步 `tools.rs`、`cli/*.rs`、`cli/help.rs` 与白名单契约测试。
- **`diff_impact` / `dep_graph`**：不做 LSP/编译器级类型推导调用图；不隐藏焦点与深度内的真实双向模块循环；`gix_odb::Store` 读完即弃，严禁跨请求持有长生命周期 packfile 内存映射。
- **`verify` 与双壳入口**：校验失败时 `stderr` 附于 `stdout` 之后，不做按时间戳交错合并；MCP CLI 退出前必须刷新 `stdio` 并显式调用 `std::process::exit(...)`。

## 2. Windows 终端与诊断引擎（`agyrs-shell` / `agyrs-win32`）

- **执行与环境（Tier 2–3）**：每次执行均为干净冷启，不维护常驻预热 shell 池；不自动改写用户命令文本（`cmd //c` 等仅给告警）；WSL 辅助脚本编译期内嵌，不回退外部 C#/Node/PS 脚本；UNC/网络路径探测结果永不写入本地运行时缓存；追加注册表 `Path` 严禁重排宿主已有 `PATH`，宿主已设非空 `LANG`/`LC_ALL` 时不得覆盖；WSL 会话守卫在关闭与 `Drop` 时确定性取消并排空。
- **排队与后台作业（Tier 4–5）**：不提供跨会话持久化作业；不维护 `request_id` 幂等存储与 `request_status` 工具；不主动杀自然退出的后台子进程，且不为淘汰后代启常驻后台轮询线程（`evicted_controls` 仅惰性清理）；进程级 `ServerJob` 须存全局 `OUTER_SERVER_JOB`（`OnceLock`）；关闭与移交竞态由单锁 `TrackedHandles` 原子守护（捕获移交须立刻停机丢弃）。
- **解码与分页（Tier 0/2）**：`agyrs-shell` 本体不内置构建压噪或 JSON 摘要（统一二进制的 `options.verify_compact` 由 `agyrs-app` 经 `BuildOutputCompactor` 注入）；随机偏移分页严禁 O(N) 从第 `0` 字节重扫大日志；首屏线长预算、字段顺序与省略规则统一收敛在 `crates/agyrs-shell/src/shared/present.rs`。
- **诊断、MCP/CLI 与安全审计**：4 项诊断仅通过 CLI 提供，严格只读（绝不自动杀进程或改环境）且进程命令行必须脱敏，独立 CLI 子命令与 `doctor` 复用同一 `diag/` 核心；MCP `stdout` 严禁任何日志；不恢复 v4 `job_output`、v5 `approval*`、`request_status`、`compact_mode` 等退役字段；`main.rs` 须在 Tokio 初始化前拦截 `__win32-console-break`；不宣称文件系统沙箱或审批拦截，脱敏保持线性正则；全仓异步审计必须经 `audit::spawn_audit_append` 先同步登记刷盘屏障。

## 3. 插件同步与分发（`plugin` / `scripts`）

- **锁安全热替换**：Windows 同步通过同目录改名旧 `.exe` 实现安全替换，绝不暴力强杀正在服务的宿主或其他会话进程；启用 `--hot-reload` 后，存在未完成前台调用或运行中 `job_start`/evicted 后代作业时延迟切换直到空闲再无损交接，不静默截断正在运行的子进程树。
- **配置隔离与可移植渲染**：默认仅注册 `SessionStart` 钩子（`hook-post-tool` 可由用户按需在 `hooks.json` 手动启用）；不静默覆盖用户已定制的 `hooks.json` 与本地修改的 `rules/AGENTS.md`（未修改默认规则自动升级）；模板一律使用 `__AGYRS_BIN__` / `__AGYRS_BIN_CMD__` 占位符，渲染 JSON 必须 UTF-8 无 BOM，Unix 打包须保留二进制与 `scripts/install-plugin.sh` 可执行权限。

## 4. 热重启检查点边界与 OS 窄竞态取舍

- **`#7c` 热重启检查点重置边界**：`checkpoints_reset == true` 时允许热切换并由 CLI 与 `sync-plugin.ps1` 显式告警提示内存检查点已清空；绝不跨子 worker 重启持久化内存检查点日志（checkpoint journal）。
- **`#10c` 故意不兜底的窄竞态与 OS 边界**：
  - 游离孙进程（detached grandchild）继承 stdout/stderr 管道导致阻塞 `ReadFile` 线程在有限退出排空硬上限后仍存活。
  - 多工作区并发场景下全局检查点预算底线（默认 128 MiB，可通过 `AGYRS_CHECKPOINT_MAX_BYTES` 调节）的跨工作区标签淘汰。
  - 冷启动 `job_start` 与内嵌 `ExecutionService::close` 之间的并发关闭竞态。
  - Windows 上并发 `job_kill(discard: true)` 与 `log_read` 触发的 `STATUS_DELETE_PENDING`。
  - Windows Restart Manager / `port-listeners` 在不可强杀的内核/驱动文件锁上的阻塞。

### 回归测试锚点 (2026-12-05 暗病深挖加固)

| 编号 | 回归测试函数 |
| :--- | :--- |
| `#1` | `wait_for_streams_drain_captures_late_pipe_bytes_without_lost_wakeup` |
| `#2` | `transient_locked_unreadable_file_self_heals_under_active_watcher_and_caps_permanent_failures` |
| `#3` | `local_apply_with_dir_policy_notifies_resident_ipc_cache` |
| `#4` | `batch_cat_file_kills_stalled_child_without_stdin_pipe_deadlock` |
| `#5` | `wsl_session_guard_marks_unhealthy_on_timeout_and_deducts_admission_budget` |
| `#6` | `supervisor_recovers_from_active_worker_broken_pipe_without_exiting` |
| `#7a` | `checkpoint_rollback_respects_outside_cwd_opt_in_while_preserving_readonly_guards` |
| `#7b` | `aliased_workspace_accepts_canonical_paths_verify_cwd_and_checkpoint_paths` |
| `#7c` | `reload_cli_warns_when_hot_reload_resets_checkpoints` |
| `#8` | `job_list_sees_retained_job_immediately_after_exit_notification` |
| `#9` | `hook_post_tool_handles_multi_root_oversized_payload_and_junction_subdir` |
| `#10a` | `shared_walk_key_skips_caching_when_exclude_filters_present` |
| `#10b` | `case_only_rename_restores_permissions_and_symlink_on_rollback` |
| `#11` | `wait_for_streams_drain_captures_delayed_reader_when_job_tree_empty_or_reader_unstarted` |
| `#12` | `binary_search_resource_paging_reconstructs_mixed_gb18030_utf16le_and_ansi_losslessly` |
| `#13` | `ipc_forwards_client_workspace_roots_for_sibling_apply_and_checkpoint` |
| `#14` | `hot_reload_env_explicit_disable_overrides_flag_without_affecting_worker` |
| `#15` | `quota_eviction_advances_floor_baseline_expiry_hint_and_rollback` |
| `#16` | `demotes_dependency_frames_and_falls_back_when_all_frames_are_in_deps` |
| `#17` | `names_view_passes_through_scope_containers_and_excludes_impl_from_private_count` |

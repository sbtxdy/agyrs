# Non-Goals & 不可退让契约

> 仅保留无法由编译器、Clippy、`architecture.rs`、`contract_snapshot.rs` 或 `check-hygiene.mjs` 自动推导的故意取舍与跨模块边界。

## 1. 代码引擎（Code Engine）

- **进程与缓存**：一次性 CLI 不暗起后台守护或文件监听（仅显式 `agyrs mcp --ipc` 短连）；热切换仅在显式 `--hot-reload`（或 `AGYRS_HOT_RELOAD=1`）下作薄 stdio 代理且不持 `<plugin_dir>` 目录监听句柄；索引与 AST 仅驻留内存，绝不写仓库缓存。
- **`batch_search`**: `-w`（`word_boundary`）对文本/正则均保持 ASCII 词集 `[A-Za-z0-9_$]`；`type: "git"` 严格只读；未命中内存索引激活条件时透明降级并保持输出契约一致。仅大小写改名后，常驻搜索须与新会话返回相同的磁盘路径拼写。
- **`quick_outline`**: 纯语法提取，零 LSP/类型推导/宏展开；不叠加 `imports` 参数（归 `dep_graph`）；不做整文件倾倒；不把 `method` 并入 `fn|func|function|def` 同义词。
- **`apply_edits`**: 会话撤回检查点仅存于用户私有临时区，绝不写工作区；不支持 `sequential` 链式 hunk 或纯行号盲替换。`expected_rev` 过期时，自动套用要求旧上下文在当前全文唯一。新建文本保留显式 UTF-8 BOM，覆写可解码文本沿用磁盘编码与 BOM 状态。提交成功且 `rollback_on_verify_fail == false` 时，即使 `verify` 失败仍须返回 `is_error == false` 与 `[effects: applied — ...]`。
- **CLI-only `diff-impact` / `dep-graph` / `verify`**（`diff-impact` 与 `dep-graph` 经 `--ipc` 复用常驻分析缓存）：调用方必须与差异右端来自同一版本（提交、暂存区或工作区），读取受限时标出结果不完整；`affected-tests` 为薄二进制入口推荐所属包的测试，所有目标合计零用例时仅验证编译。不做 LSP/编译器级调用图；不隐藏焦点与深度内的真实双向循环；校验失败时 `stderr` 附于 `stdout` 后，不按时间戳交错合并。

## 2. Windows 终端与诊断引擎（`agyrs-shell` / `agyrs-win32`）

- **执行与环境**：每次执行均为干净冷启，不维护预热 shell 池；不自动改写用户命令文本（`cmd //c` 等仅告警）；WSL 辅助脚本编译期内嵌，不回退外部脚本；UNC/网络路径探测结果永不写入本地运行时缓存；追加注册表 `Path` 严禁重排宿主已有 `PATH`，宿主已设非空 `LANG`/`LC_ALL` 时不得覆盖；WSL 会话守卫在关闭与 `Drop` 时确定性取消并排空。
- **作业、分页与诊断**：不提供跨会话持久化作业或幂等存储；不主动杀自然退出的后台子进程，不为淘汰后代启常驻后台轮询线程（仅惰性清理）；随机偏移分页严禁 O(N) 从第 `0` 字节重扫大日志。文本就绪等待超时须返回可直接传给下一次 `job_wait` 的字节偏移，保留跨输出块的匹配机会。4 项诊断仅通过 CLI 提供、严格只读且命令行必须脱敏；不宣称文件系统沙箱或审批拦截。

## 3. 插件同步与热重启边界（`plugin` / `scripts`）

- **锁安全热替换与配置隔离**：通过同目录改名旧 `.exe` 安全替换，绝不暴力强杀在服宿主；`--hot-reload` 在存在未完成前台调用或运行中后台/淘汰后代作业时延迟切换；不静默覆盖用户已定制的 `hooks.json` 与本地修改的 `rules/AGENTS.md`。
- **`#7c` 热重启检查点重置**：`checkpoints_reset == true` 允许热切换并显式告警，绝不跨 worker 重启持久化检查点日志。
- **`#10c` 故意不兜底的窄竞态与 OS 边界**：
  - 游离孙进程继承 stdout/stderr 管道导致阻塞 `ReadFile` 线程在有限退出排空硬上限后仍存活。
  - 多工作区并发下全局检查点预算底线的跨工作区标签淘汰。
  - 冷启动 `job_start` 与内嵌 `ExecutionService::close` 的并发关闭竞态。
  - Windows 上并发 `job_kill(discard: true)` 与 `log_read` 触发的 `STATUS_DELETE_PENDING`。
  - Windows Restart Manager / `port-listeners` 在不可强杀内核/驱动文件锁上的阻塞。

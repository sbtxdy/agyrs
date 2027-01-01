# Non-Goals 与技术取舍

> 第 1–3 节保护长期行为契约。标为“实验”的段落允许更换技术路线，其中的权限、正确性、隔离和回退要求继续有效。第 4 节记录可重评的实现选择。第 5 节列出暂缓工作和已知缺陷，不能作为新增回归的豁免。

重评一项技术选择时，先说明要改善的用户场景和不能改变的行为。用同一环境的对照数据、反例、失败时的回退办法和可复跑验收支撑结论。涉及执行权限、跨 crate 契约、事务或并发一致性的改动仍需 L3 和独立审查。若要改变对外承诺，须先明确讨论并更新相应契约。

## 1. 代码引擎（Code Engine）

- **验证归属**：`verify_delta` 和 `changes` 只读比对，`complete` 只说明比对证据完整。基线测试失败消失但本次仍有其他测试失败、Node 有取消用例、命令显式筛选部分测试（包括经 Bash、PowerShell 或 cmd 包装器执行的命令，例如 Node `--test-only`、`--test-name-pattern`、`--test-skip-pattern` 或 `--test-shard`；Go `-run` / `-test.run`、`-skip` / `-test.skip` 或含筛选参数的 `GOFLAGS`；Cargo 测试名、libtest `--skip` / `--ignored` / `--exclude-should-panic` 或 nextest `-E` / `--filter-expr` / `--partition` 或 `--run-ignored ignored-only`；Pester `-TestName`、`-FullNameFilter`、`-TagFilter` / `-Tag`、`-ExcludeTagFilter` / `-ExcludeTag`、`-Path` 或 `-ExcludePath` 的唯一参数缩写；以及 .NET `dotnet test --filter`），或 Cargo 失败用例与终结摘要数量不一致时，比较返回 `incomplete`，不把无法证明执行过的用例计为已解决。`verify --record` 可通过 IPC 确定会话，执行权限和命令仍留在调用端。嵌套子仓编辑归属最深的已声明工作区，子仓目录策略继续生效。

- **进程与缓存**：一次性 CLI 仅短连显式启用 IPC 的常驻进程，不暗起后台守护或文件监听。`--no-ipc` 一次性命令退出前必回收自启 LSP 进程树。持久化缓存、增量索引（`AGYRS_INDEX_DISK_CACHE`）、会话撤回检查点、代码查询大结果与 Hook 状态仍仅存于工作区外 `PLUGIN_DATA` 私有目录（`AGYRS_PLUGIN_DATA` / `PLUGIN_DATA` / `%LOCALAPPDATA%\agyrs\data`），绝不写工作区或生成 `.agyrs`。同一宿主多会话的 Workspace/LSP Broker 按默认 IPC、用户 SID、规范化工作区根和语言服务配置指纹隔离，仅复用索引与语言服务，不转发工具调用或 Shell 命令。
- **宿主与会话隔离**：仅维护 Antigravity 插件，保留通用 MCP 和 CLI。未识别的客户端使用 Generic，显式旧 Codex 配置和专属 Hook 报退役，旧插件和私有数据不自动迁移或清除。工具转发按 IPC 目录和 `debug`/`release` 构建配置隔离，会话独立。`InvalidatePaths` 可跨构建配置传递，同目录常驻实例之间只通知已验证的相同工作区根。自定义目录与指定端点保持隔离。多个进程对同一文件的写入共用 `%LOCALAPPDATA%\agyrs-shared\locks` 下的用户锁。
- **`batch_search`**：Git 查询严格只读（`branch`/`tag` 仅放行精确只读白名单并强制 `core.editor=false`）；冷扫描读取文本与句柄 `FileFingerprint` 原子绑定防缓存投毒；Windows 暖索引对大小写不一致子路径先对齐索引拼写，与新会话返回相同磁盘路径拼写。
- **`quick_outline` 与 `read_slices`** 只做语法提取，不启动 LSP、不推导类型、不展开宏。`imports` 归 `analyze` / `dep-graph`。`read_slices` 的每个切片只填 `path` 时请求整份文件，加 `start_line` 并省略 `end_line` 时从指定行读到末尾。也可按行段、行号及半径或符号读取。响应受预算限制，未读完时提供续读提示，大输出可转存为只读文件。不把 `method` 并入 `fn|func|function|def` 同义词。超深数千层嵌套 Rust `use` 等极端病态 AST 不改写手写状态机。
- **`apply_edits`**：会话撤回检查点按 `workspace + session` 隔离（仅测试用临时目录）；不支持 `sequential` 链式 hunk 或纯行号盲替换；`expected_rev` 过期时自动套用要求旧上下文唯一；新建保留显式 UTF-8 BOM，覆写沿用磁盘编码；`format: true` 受执行权限门控并在持文件锁前以原编码/BOM/行尾规范管道格式化。独占落盘硬链接回退失败不删既有目标；检查点只保存文件内容，无法恢复原硬链接身份的删除操作会在 unlink 前拒绝；部分回滚失败及非 `--no-ipc` CLI 本地写盘须通知常驻 IPC 失效缓存；检查点不在持全局会话锁期间等待文件锁；`verify` 失败且 `rollback_on_verify_fail == false` 仍返回 `is_error == false`。并发外进程独占锁下 `verify` 内联回滚的细粒度锁归因属系统边界。
- **预验证（`preverify` / `candidate_id`）**：仅常驻 MCP `apply_edits` 接受，不提供 CLI 入口或独立工具。预览阶段就执行代码，`dry_run:true` 也须同时具备写入与执行权限。原始与候选内容在工作区外的两份私有副本中分别测试，测试文件不得被本次编辑修改；只有候选通过且两次执行的用例集合一致才签发一次性 `candidate_id`，零执行、全跳过或报告不完整不得授权写入。凭据仅存进程内存，绑定工作区与会话，5 分钟过期，取用即作废。提交前复核声明的输入、工作区与 Node 身份，只写入已测试的字节，不重跑测试或格式化。无法固定 Node 可执行文件及沿途目录时停止，不改用后续 `PATH` 项。Node 权限模型不是沙箱，只用于可信测试与代码，结论不超出声明的输入。限额与环境要求见[配置参考](../docs/configuration.md#preverification)。
- **写入与失效边界**：写入默认限于工作区根与显式授权的可写目录（`AGYRS_ALLOW_OUTSIDE_CWD` 可放宽），只读目录策略始终优先，CAS 冲突不得盲重试；可写子目录不替代显式工作区根。常驻实例之间按已验证的精确根通知。CLI 本地写入还会通知本机覆盖该路径的父工作区和嵌套工作区，接收端仍校验路径边界。部分回滚或取消宽限期外落盘继续保守报告失效。Windows 仅改文件名大小写时（含 Broker 与回滚路径），语言服务先收到旧名删除，再收到新名创建。
- **退役接口**：工具、动作和子命令级退役返回简短的 `retired` 错误并给出替代；参数级退役不保留兼容分支，由 `additionalProperties: false` 的 Schema 拒收。
- **`analyze` 与跨文件 LSP 能力**：`verify` 仅 CLI / 内联触发，不单独暴露为 MCP 工具；`diagnostics` / `semantic_refs` / `inspect` / `code_actions` / `rename_symbol` 以及显式启用 `semantic: true` 的 `trace` 仅在显式调用时按需懒启本机 LSP（支持 `AGYRS_LSP_DISABLE` 关闭），无 LSP 时支持静态回退的查询须标注缺口。`inspect` 的 `static` 模式跳过 LSP，`warm` 只复用已就绪的服务，`auto` 可按需启动。`required` 缺少语义证据时返回错误，`warmup:true` 仅预热，失败时也不回退。`rename_symbol` 与 `code_actions` 拒绝无 LSP 盲改。调用方与差异右端须来自同一版本；`diff-impact` 未跟踪列表用 `-z` 并透传截断或失败状态；`dep-graph` 跟踪含非 `tsconfig*` 命名 `extends`/`references` 配置指纹；`affected-tests` 只建议命令。零用例表示未执行测试，只有明确完成编译的命令才能据此确认编译通过；`refs` 沿用零 LSP 的 AST 定义发现与导入优先排序；独立 `repo-map` 已退役，迁移到 `task_context`、`dep-graph` 与 `quick_outline`，`pack` 继续基于静态导入图与既有 AST 骨架渲染，不引入在线分词器模型。
- **Wave 4 分析实验**：新增 `patch_impact` 只能只读预演，保留输入源码版本并报告无法解析或超出预算的部分，不写入文件、不执行验证命令。`doctor --host ... --performance` 仍是 CLI 诊断，只读并对采样时长和输出大小设上限。构建统一包含完整 Tree-sitter 语法，不再生成缺语法变体。

## 2. Windows 终端与诊断引擎（`agyrs-shell` / `agyrs-win32`）

- **执行与环境**：每次执行均为干净冷启，不维护预热 shell 池；不自动改写用户命令文本；高危命令（`git push`/`reset --hard`/强删/写只读目录等）由内置门禁拦截并返回 `HOST_APPROVAL_REQUIRED` 引导改走宿主原生审批（Antigravity `run_command`、未知宿主仅提示审批流程），宿主识别不改变权限；Shell 输出不做凭据替换，外发前由宿主负责脱敏；审计记录、命令预览和诊断仍脱敏，`AGYRS_SHELL_SCRUB_ENV=1` 独立控制子进程环境清洗；UNC/网络路径永不写入本地缓存，本地 `PATH` 命中缓存须校验沿途目录 `mtime`，不得绕过搜索路径中优先级更高的同名脚本；追加注册表 `Path` 严禁重排宿主 `PATH`，不覆盖非空 `LANG`/`LC_ALL`。纯库级 `exec::launch` 手动传入空 `env` 且无 `extra_env` 不作额外兜底。
- **Wave 4 Shell 诊断与原生执行边界**：`exec` 仅在非零退出且错误文本命中已知文件占用特征时，可在 300 ms 预算内只读调用 Restart Manager 并以内联 `locked_by` 提示结果；不新增诊断 MCP 工具、不终止占用进程，超时或查询失败不得延迟或覆盖原始命令错误。显式 `program + args` 保留受策略约束的原生执行，`command` 始终交给真实 Shell，保持退出码、短路、管道和编码语义。暂停在进程内模拟 Bash 或扩展 GNU 工具语义。
- **控制台与作业输入**：MCP 的标准句柄、可见窗口和任务间停止信号须相互隔离。后台作业只接受 `job_start` 提供的一次性 `stdin`，不保留交互式输入通道。调用已退役的 `job_write` 会收到迁移提示。`job_start` 的严格 Schema 将 `interactive` 作为未知字段拒收。`exec` 也只接受启动时提供的输入。禁止把输入正文写入审计。
- **输出与批处理数据**：预览和摘要只影响展示，自动摘要须区分零测试、跳过和失败。省略提示须说明覆盖范围和续读办法。`log_read` 凭 `log_id` 按字节偏移读取已保留的日志，返回解码文本。每个输出流默认最多转存 64 MiB。转存超限或采集中断时，读完保留部分仍可能得到 `complete:false` 且没有后续游标。`exec_batch` 只运行相互独立的命令，保留并发上限、`fail_fast`、每项结果和日志分页，不传递 `$OUT_*` / `$FILE_*`，不推断 DAG，也不支持 `resume_id`。
- **响应预算与续读**：`exec`、`exec_batch`、`log_read` 的工具结果帧不得超过宿主 `inline_max_bytes`，`content` 的 JSON 二次转义、`structuredContent` 和 MCP 外层都计入；超限时优先保留 `content`，工具错误也省略 `structuredContent`。游标按实际交付内容计算，放不下时明确报告未完成。因预算省略的内容须能在日志有效期内凭 `log_id`、`read_hint` 或游标续读，续读不重跑命令，不能仅凭游标为空判定日志完整。批次缩短输出前须保留日志；作业回执优先保留控制 ID，`job_list` 仅在 ID 也放不下时用同一连接的 `result_cursor` 续页。多作业等待或终止超预算时可省略调用方已知的 `job_id`，以 `by_input_order:true` 标示按输入顺序对应。改动后跑 `node --test tests/unified/shell-output.mjs tests/unified/execution.mjs`。
- **作业、分页与诊断**：不提供跨会话持久化作业；默认禁用 `job_wait` 时 `exec` 同步等待至多 `FOREGROUND_MS` 而不交接不可达 `job_id`；启用作业时仍不主动杀自然退出的后台子进程，不为淘汰后代启常驻轮询线程。`ready.port` 仅在监听进程归属本作业时报告就绪。`job_kill` 参数校验后，服务检查请求是否已取消；检查通过才派发停止。派发后的取消 MCP 请求只停止响应等待，不撤销停止操作；已发出的 `CTRL_BREAK` 不可撤回，进程仍可能按宽限期被强退。随机偏移分页严禁 O(N) 重扫，UTF-16LE 窗口按偶字节边界对齐读取；等待超时返回可续传偏移；3 项独立诊断仅 CLI 触发、严格只读且脱敏，不宣称沙箱拦截。
- **`.cmd`/`.bat` 启动边界**：显式 `program + args` 解析到批处理文件时，通过 `COMSPEC` 指定的 `cmd.exe` 启动。`cwd` 须为本地路径且短于 248 个 UTF-16 码元，完整命令行不得超过 8,191 个 UTF-16 码元。批处理路径不得含控制字符、危险元字符或尾随 `\`。参数不得含 `"` 或制表符以外的控制字符。显式设置 `CD` 环境变量时，参数也不得含 `%`。若无法满足这些条件或 `COMSPEC` 缺失或无效，启动计划校验返回 `SPAWN_FAILED`，不回退到其他 Shell。
- **IOCP 与 Job 完成端口边界**：stdout/stderr 管道复用按需启停的共享 Win32 IOCP（64 KiB 单槽背压与 `CancelIoEx` 清理），到达 `EXIT_DRAIN_HARD_CAP_MS` 后释放 OS 句柄与缓冲而不杀自然退出的后台孙进程；若受限容器拒绝 `JobObjectAssociateCompletionPortInformation`，`ProcessHandle` 自动回退至 `WaitForSingleObject` 等待线程。
- **Windows 目录监听与枚举**：目录监听统一使用 `notify` 和完整重扫恢复路径。目录枚举统一使用标准遍历器，并遵循相同的忽略规则、文件数上限和重扫逻辑。

## 3. 插件同步与生命周期 Hooks（`plugin` / `scripts`）

- **插件升级与配置隔离**：安装器在同目录暂存新程序并校验 SHA-256，先将旧 `.exe` 改名备份，再将新程序移入原路径。两步之间该路径可能短暂不可用。切换失败时尝试恢复旧程序，恢复失败须报告备份位置。已有 MCP 进程继续服务到退出，升级完成后新建会话才加载新版本。同步升级主动剥离旧 `--hot-reload`、`--hot-reload-worker` 和 `AGYRS_HOT_RELOAD` 配置，且不静默覆盖用户 `hooks.json` 与 `rules/AGENTS.md`，保留无关的 Antigravity MCP 条目。
- **宿主边界**：`plugin/hooks.template.json` matcher 锁定 Antigravity 内置工具 `edit_file|write_file`。截断的前置编辑请求复用路径检查，无法确认目标时拒绝。Windows Shell 的内联和独立验证与 `exec` 共用命令门禁，均不对 stdout/stderr 做凭据替换；`ANTIGRAVITY_*` 不传入 Shell 子进程。
- **可选读取预览**：`read_slices` 可用 `preview_lines` 请求单文件首段。Antigravity 的 `read_file` 预览须单独显式开启，仅以 `PostToolUse` 处理宿主已交付的、无指定范围的成功源码结果。禁止绕过宿主重新读盘。保留显式范围和无法识别的原始响应，预览标明实际行数、未展示部分和续读位置。

## 4. 可重评的技术路线与已知取舍

### 精简与稳定期

暂停新增独立 MCP 工具、虚拟 Shell 语法或内置命令、底层实验性机制。批处理 DAG、交互作业和复合文本等待已经退役，不再接受扩展。沿用现有稳定行为，继续修复正确性、安全、兼容性和资源回收问题，允许补测试、合并重复实现和减少维护成本。只有维护者明确同意调整范围并同步更新这里和 AGENTS.md 后，才解冻其他冻结项。

### 实验能力去留

在调整默认值、支持范围或契约前逐项复评。保留普通磁盘缓存、按需启动 LSP 和现有工具直启作为基线。下次评估最迟在下一大版本候选版前进行。

**2026-12-17 逐项结论**。Windows 本地 NTFS，基线 `adf7d77f`，每次只切换一项。除构建外，数字为交替对照的中位数，箭头从常规路径指向可选路径。MCP 使用独立进程和隔离的宿主目录。时间不含宿主 UI，不能外推到所有工程。

| 项目与决定 | 场景、收益与反例 | 维护边界与回退 |
| --- | --- | --- |
| `slim` 限源码构建（阶段3退役） | 历史对照显示体积收益不足以抵偿构建矩阵和缺语法拒写维护成本。 | v6 阶段3删除 feature 和缺语法分支，统一完整语法构建。 |
| `AGYRS_NATIVE_SCAN` 移除 | 9 轮冷进程首次 glob，仓库 16.06 → 28.10 ms，752 条 Rust 路径一致。单目录 1.2 万文件 79.49 → 73.29 ms。取消后重查一致，不保证中止在途冷扫描。 | 单一场景收益不足以维护专用 Win32 枚举、忽略规则和截断分支。删去开关即可，统一走标准遍历。 |
| `AGYRS_NATIVE_WATCH` 限多工作区（阶段3退役） | 历史对照显示单次延迟差小，专用 IOCP 目录监听增加了恢复和句柄维护面。 | v6 阶段3删除开关和 Win32 目录监听实现，统一 `notify` 与重扫恢复。 |
| `AGYRS_INDEX_USN` 移除 | 固定 V3，11 轮重开查询，仓库 89.12 → 89.83 ms，4,000 个小文件 119.36 → 121.41 ms。实测有效游标，模拟卷号、日志 ID、过期与未来序号异常均回退。 | 提示无法替代真实文件校验。移除日志 FFI、私有游标读写及开关。原游标留在原处，V3 格式不变。 |
| `AGYRS_INDEX_SHARED` 限双宿主（阶段3退役） | 历史对照显示首端发布开销和小文件空间成本偏高。 | v6 阶段3删除 V3 共享快照和开关，统一私有 V2 索引、指纹复核和失效通知。 |
| `AGYRS_WORKSPACE_BROKER` 限默认 IPC | 5 轮 65 个 C++ 文件，真实 clangd。进程组私有提交 391 → 208 MiB，对端首次语义引用 244 → 3.32 ms。首端静态查询 16 → 53 ms，暖语义查询 2.38 → 3.43 ms。 | 多个实例使用相同真实根路径、默认 IPC 和相同语言服务配置。目录链接作 `cwd` 可能无法复用。验证服务 PID、配置隔离、写入失效和末端退出。关闭后各自懒启。 |

**复核方法**。在旧基线复现已移除的分支，在当前树复查替代路径。先用 `cargo build --release --locked -p agyrs-app`，设置 `$env:AGYRS_UNIFIED_BIN = (Resolve-Path target/release/agyrs.exe).Path`。下列命令验证行为，耗时和资源按上表场景另计，不设时间门槛。

- 构建使用单一完整语法主路径，指定二进制跑 `node tests/phase1-workflows.mjs`。
- 扫描用仓库副本加一个 Rust 探针文件，以 `batch_search` 的 glob `**/*.rs`、`output_mode:"totals"` 首查并逐目录核对，监听回归跑 `cargo test -p agyrs-core --lib catalog` 和 notify watcher tests。
- 旧版 USN 和共享快照实验已退役。用 `node --test tests/unified/index-cache.mjs` 验证私有 V2 快照、限定范围搜索的复用开关和重开查询。用 `cargo test -p agyrs-core --lib disk_cache_roundtrip_corruption_rejection_and_cold_sync_reuse` 验证校验失败时丢弃损坏快照、按缓存未命中处理。
- Broker 用两端依次调用静态 `inspect`、`semantic_refs`、`lsp_status`，合计宿主、Broker 与语言服务进程。跑 `node --test --test-name-pattern="workspace broker" tests/unified/lsp.mjs`。插件升级跑 `node scripts/verify-install.mjs` 和同步脚本的迁移测试。

每项在本节记录场景、基线、可复跑命令、实测收益、反例、回退和跨模块维护成本。以真实工作流为主，微基准只作补充。权限、隔离、正确性及失败恢复须满足第 1–3 节。未列出的实验同样适用，解冻后新增实验须先写明评估节点和退出路径。

- **转为稳定功能**需有可重复的普遍收益和可承担的维护成本。
- **限特定场景保留**需写明受益用户、启用条件、支持边界和回退办法。
- **弃用并移除**适用于收益不足、风险无法控制或到期仍缺乏保留依据的能力。先列出影响、替代方案和迁移安排，再按契约变更流程独立移除和验证。到期不自动删除，也不默认续期。

### Phase 3.0 复用评估（2026-12-25）

**本轮收尾，暂缓 Phase 3.1。** 保留现有同根调用图快照和工作区隔离，不新增持久化缓存或跨 Worktree 共享。

在 Windows 本机以 `4bebc068` 为基线，依次执行 `task_context`、`pack_context`、`symbol_refs` 和 `patch_impact`。冷启动共解析 1,430 次，其中动作内重复 592 次，跨动作重复 33 次。新进程使用同根快照时降至 849 次，换到内容相同的另一棵工作树仍为 1,430 次。该组合用于对照，不能据此推算真实任务中跨树共享的净收益。

若实际任务反复出现解析瓶颈，优先复评同一工作区内的重复提取。只有在相近分支的并行开发成为常见负载、预计能缩短整轮耗时至少 10% 或显著减少重复计算，并能保证根隔离、失效正确和结果一致时，才重评跨树共享。

### 其他取舍

- **进程启动**：保留当前私有控制台和无窗口路径。可用 `node scripts/bench-shell-startup.mjs --rounds 24` 分别比较作业配置、首次与第二次调用、原生直启与 Bash。任何控制台复用或预热方案都要再验证首次调用后协议可用、无弹窗、并发任务互不干扰、信号归属和进程树回收。当前不采用共享 `AllocConsole`，不同配置的耗时差不能当成复用收益。
- **展示策略**：日志识别阈值、导航扫描量、预留分配及宿主预算可据实测调整。验证须包含机器数据、失败根因、超出展示预算时按字节偏移续读、采集不完整时的截断标记和批处理各项日志的独立分页。

- **搜索与解码极限**：`TailRing` 超 64 MiB 跨页回绕且遇跨页未闭合 ANSI 与半截 UTF-8 序列、无扩展名普通文件与 `DEFAULT_IGNORE_DIRS` 同名、显式 `encoding: "utf8"` 遇损坏 UTF-8 BOM 时损失解码保留 `\u{FEFF}`、以及超大仓触发 5 万文件 `exclude_tests` 回落共享路径列表均属明确接受的低频取舍。
- **Git / AST 极低频形态**：Git 纯 `reftable` 引用存储后端与跨行/嵌套构造器调用启发式识别暂不纳入静态索引范围（`use {}` 万层极端病态嵌套沿用第 1 节上限守卫）。
- **显式原生参数边界**：`program + args` 作为显式 argv 交给受策略约束的原生执行，不通过 PowerShell/Bash 词法猜测或改写参数。自由格式的 `command` 始终交给所选真实 Shell。

## 5. 暂缓工作与已知问题（非永久契约）

- **暂缓**：冷建库异步取消。连续只读命令的跨调用自动提示暂缓，指南保留批处理建议。
- **Windows 限制**：日志读者持有快照至读取结束，策略读取与原子发布共用锁。Restart Manager 每次最多等待 4 秒，已进入内核或驱动的查询可能继续占用最多 4 个进程内探测槽，直至系统返回。
- **排空等待**：MCP stdio 收到 EOF 后为已取消请求保留 6 秒排空期，输出与畸形 `Content-Length` 帧排空各限 2 秒。超时返回明确的传输错误。已进入系统调用的阻塞任务由操作系统调度，写入状态须据磁盘确认。

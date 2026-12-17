# Non-Goals 与技术取舍

> 第 1–3 节保护长期行为契约。标为“实验”的段落允许更换技术路线，其中的权限、正确性、隔离和回退要求继续有效。第 4 节记录可重评的实现选择。第 5 节列出暂缓工作和已知缺陷，不能作为新增回归的豁免。

重评一项技术选择时，先说明要改善的用户场景和不能改变的行为。用同一环境的对照数据、反例、失败时的回退办法和可复跑验收支撑结论。涉及执行权限、跨 crate 契约、事务或并发一致性的改动仍需 L3 和独立审查。若要改变对外承诺，须先明确讨论并更新相应契约。

## 1. 代码引擎（Code Engine）

- **验证归属**：`verify_delta` 和 `changes` 只读比对，`complete` 只说明比对证据完整。`verify --record` 可通过 IPC 确定会话，执行权限和命令仍留在调用端。嵌套子仓编辑归属最深的已声明工作区，子仓目录策略继续生效。

- **进程与缓存**：一次性 CLI 仅短连显式启用 IPC 的常驻进程，不暗起后台守护或文件监听。`--no-ipc` 一次性命令退出前必回收自启 LSP 进程树。热切换仅在显式 `--hot-reload`（或 `AGYRS_HOT_RELOAD=1`）下作薄 stdio 代理且不持 `<plugin_dir>` 目录监听句柄。除 Wave 4 共享只读索引外，持久化缓存、增量索引（`AGYRS_INDEX_DISK_CACHE`）、会话撤回检查点、大结果落盘与 Hook 状态仍仅存于工作区外 `PLUGIN_DATA` 私有目录（`AGYRS_PLUGIN_DATA` / `PLUGIN_DATA` / `%LOCALAPPDATA%\agyrs\data`），绝不写工作区或生成 `.agyrs`。
- **Wave 4 共享索引与 Broker 实验**：共享索引快照可存于 `%LOCALAPPDATA%\agyrs-shared\index-cache`，目录限当前用户访问且位于工作区与宿主 `PLUGIN_DATA` 之外。快照以规范化工作区根、格式和解析器版本作为键；V3 的 Manifest、Content、Compressed Trigram、SymbolTable 四分区属于同一代，写入器先以不可变文件完整写入并校验分区，再原子发布 Manifest。读取器固定一个 Manifest 代次，仅映射所需的文件或索引块并核对分区哈希，以支持 scoped O(K) 读取。索引损坏、版本不匹配、失效通知遗漏或映射失败时回退到现有文件指纹校验和重建。跨宿主写入完成后，只有在 Workspace 与 LSP 派生缓存失效已确认时才发送 `InvalidatePaths` ACK；未收到 ACK 或无法确认索引代次时须重新校验文件指纹。共享快照的内容复用必须校验文件指纹和变更标记，不依赖卷日志或旧游标。共享 Workspace/LSP Broker 只由显式语义或代码工具调用按需启动，静态一次性 CLI、`--no-ipc` 与 `AGYRS_LSP_DISABLE=1` 不启动或连接 Broker。Named Pipe 同时校验当前用户 SID 和规范化工作区根；LSP 服务槽位还按规范化嵌套项目根、语言及有效服务器配置指纹隔离。Broker 只复用索引与语言服务，不转发工具调用或 Shell 命令；语言服务进程树由 Job Object 托管，所有客户端断开或空闲 TTL 到期后退出。
- **双宿主协作**：工具转发按宿主与 `debug`/`release` 构建配置隔离，会话按宿主隔离。`InvalidatePaths` 可跨构建配置传递。仅两个默认 IPC 目录中已验证的相同工作区根可跨宿主接收路径失效通知。自定义目录与指定端点保持隔离。两端对同一文件的写入共用 `%LOCALAPPDATA%\agyrs-shared\locks` 下的用户锁。
- **`batch_search`**：Git 查询严格只读（`branch`/`tag` 仅放行精确只读白名单并强制 `core.editor=false`）；冷扫描读取文本与句柄 `FileFingerprint` 原子绑定防缓存投毒；Windows 暖索引对大小写不一致子路径先对齐索引拼写，与新会话返回相同磁盘路径拼写。
- **`quick_outline` & `read_slices`**：纯语法提取，零 LSP/类型推导/宏展开；不叠加 `imports` 参数（归 `analyze` / `dep-graph`）；不做整文件倾倒（仅大输出溢出时落盘只读文件并返回区间读提示）；不把 `method` 并入 `fn|func|function|def` 同义词。超深数千层嵌套 Rust `use` 等极端病态 AST 不改写手写状态机。
- **`apply_edits`**：会话撤回检查点按 `workspace + session` 隔离（仅测试用临时目录）；不支持 `sequential` 链式 hunk 或纯行号盲替换；`expected_rev` 过期时自动套用要求旧上下文唯一；新建保留显式 UTF-8 BOM，覆写沿用磁盘编码；`format: true` 受执行权限门控并在持文件锁前以原编码/BOM/行尾规范管道格式化。独占落盘硬链接回退失败不删既有目标；部分回滚失败及非 `--no-ipc` CLI 本地写盘须通知常驻 IPC 失效缓存；检查点不在持全局会话锁期间等待文件锁；`verify` 失败且 `rollback_on_verify_fail == false` 仍返回 `is_error == false`。并发外进程独占锁下 `verify` 内联回滚的细粒度锁归因属系统边界。
- **`analyze` 与跨文件 LSP 能力**：`verify` 仅 CLI / 内联触发，不单独暴露为 MCP 工具；`diagnostics` / `semantic_refs` / `inspect` / `code_actions` / `rename_symbol` 以及显式启用 `semantic: true` 的 `trace` 仅在显式调用时按需懒启本机 LSP（支持 `AGYRS_LSP_DISABLE` 关闭），无 LSP 时只读查询降级至静态 AST 并显式标注缺口，`rename_symbol` 与 `code_actions` 拒绝无 LSP 盲改。调用方与差异右端须来自同一版本；`diff-impact` 未跟踪列表用 `-z` 并透传截断或失败状态；`dep-graph` 跟踪含非 `tsconfig*` 命名 `extends`/`references` 配置指纹；`affected-tests` 只建议命令。零用例表示未执行测试，只有明确完成编译的命令才能据此确认编译通过；`refs` 沿用零 LSP 的 AST 定义发现与导入优先排序；`repo-map` 与 `pack` 基于静态导入图与既有 AST 骨架渲染，不引入在线分词器模型。
- **Wave 4 分析与构建实验**：新增 `patch_impact` 只能只读预演，保留输入源码版本并报告无法解析或超出预算的部分，不写入文件、不执行验证命令。`doctor --host ... --performance` 仍是 CLI 诊断，只读并对采样时长和输出大小设上限。Tree-sitter 精简构建通过显式 feature 选择，默认完整保留当前语法；精简构建省略的语言须在能力清单和查询结果中明确显示，不能伪装为成功的空结果。

## 2. Windows 终端与诊断引擎（`agyrs-shell` / `agyrs-win32`）

- **执行与环境**：每次执行均为干净冷启，不维护预热 shell 池；不自动改写用户命令文本；高危命令（`git push`/`reset --hard`/强删/写只读目录等）由内置门禁拦截并返回 `HOST_APPROVAL_REQUIRED` 引导改走宿主原生审批（Codex `exec_command`、Antigravity `run_command`、未知宿主仅提示审批流程），宿主识别不改变权限；Shell 输出不做凭据替换，外发前由宿主负责脱敏；审计记录、命令预览和诊断仍脱敏，`AGYRS_SHELL_SCRUB_ENV=1` 独立控制子进程环境清洗；UNC/网络路径永不写入本地缓存，本地 `PATH` 命中缓存须校验沿途目录 `mtime`（Bash 模式排除 `.com`，PowerShell 模式对齐 `Get-Verb` 与默认内置别名）；追加注册表 `Path` 严禁重排宿主 `PATH`，不覆盖非空 `LANG`/`LC_ALL`。纯库级 `exec::launch` 手动传入空 `env` 且无 `extra_env` 不作额外兜底。
- **Wave 4 Shell 诊断与微管道实验**：`exec` 仅在非零退出且错误文本命中已知文件占用特征时，可在 300 ms 预算内只读调用 Restart Manager 并以内联 `locked_by` 提示结果；不新增诊断 MCP 工具、不终止占用进程，超时或查询失败不得延迟或覆盖原始命令错误。保留 `direct_spawn` 和 `direct_micro` 的既有范围。受限 Git Bash 快路径仍启动真实工具，保持退出码、短路、管道和编码语义。无法确定时回退真实 Shell，不能改写或丢弃用户命令。暂停在进程内模拟 Bash 或扩展 GNU 工具语义。
- **控制台与作业输入**：MCP 的标准句柄、可见窗口和任务间停止信号须相互隔离。显式 `job_start(interactive:true)` 才能在原连接上由 `job_write` 继续输入。按同一作业的收件顺序写入和关闭，排队计入时限，取消和超时须报告已写入的字节数，部分送达后封闭输入。普通执行和交接不开放后续写入，停止生效后拒绝输入。禁止把输入正文写入审计。
- **输出与批处理数据**：预览、摘要和预留预算只影响展示。MCP 自动摘要要能找回原文，区分零测试、跳过和失败。省略提示须表明覆盖范围和续读办法。批内传值依赖完整的生产者输出，缺失、截断、解码损失或超限要有可操作的诊断。精确字节通过 `raw_file:true` 交付。
- **作业、分页与诊断**：不提供跨会话持久化作业；默认禁用 `job_wait` 时 `exec` 同步等待至多 `FOREGROUND_MS` 而不交接不可达 `job_id`；启用作业时仍不主动杀自然退出的后台子进程，不为淘汰后代启常驻轮询线程；DAG `$FILE_*` 临时目录随 `HandedOff` 下游作业保活至终结。随机偏移分页严禁 O(N) 重扫，UTF-16LE 窗口按偶字节边界对齐读取；等待超时返回可续传偏移；3 项独立诊断仅 CLI 触发、严格只读且脱敏，不宣称沙箱拦截。
- **`.cmd`/`.bat` 直启回退边界**：`Pwsh` 遇同名 `.ps1` 遮蔽即跳过直启；`Bash` 仅放行无 MSYS POSIX 路径风险的显式 `.cmd`/`.bat` 调用，永不为裸命令名自动补全 `.cmd`/`.bat`；参数含 `"` 或非 `\t` 控制字符、批处理路径含控制/元字符或尾随 `\`、UNC 或 ≥248 UTF-16 码元 `cwd`、命令行超 `8,191` UTF-16 码元、或含 `%` 且显式设置 `CD` 环境变量时均静默回退真实 shell（`None`），缺失或无效 `COMSPEC` 亦干净回退。
- **IOCP 与 Job 完成端口边界**：stdout/stderr 管道复用按需启停的共享 Win32 IOCP（64 KiB 单槽背压与 `CancelIoEx` 清理），到达 `EXIT_DRAIN_HARD_CAP_MS` 后释放 OS 句柄与缓冲而不杀自然退出的后台孙进程；若受限容器拒绝 `JobObjectAssociateCompletionPortInformation`，`ProcessHandle` 自动回退至 `WaitForSingleObject` 等待线程。
- **Windows 目录监听与枚举**：目录变更可用 `ReadDirectoryChangesExW` 接入现有 IOCP，只有在事件语义与溢出恢复验证通过后才可替代 `notify`，并保留完整重扫恢复路径。非 NTFS 文件系统、API 不可用或缓冲区能力不足时继续使用 `notify`。目录枚举统一使用标准遍历器，启用原生监听也须遵循相同的忽略规则、文件数上限和重扫逻辑。

## 3. 插件同步与生命周期 Hooks（`plugin` / `scripts`）

- **锁安全热替换与配置隔离**：通过同目录改名旧 `.exe` 安全替换；`--hot-reload` 继承并预置客户端 `roots/list`、`active_roots` 与 `session_default_root`（新 worker 就绪即可跨兄弟根操作），关闭宽限期覆盖 IPC 取消回滚（6s）与串联排空链路（48s），存在未完成前沿调用或运行中作业时延迟切换；不静默覆盖用户 `hooks.json` 与 `rules/AGENTS.md`。
- **Wave 4 Codex 跨版本热重载**：仅显式开启热重载的 Codex 代理可以在同一插件的受管版本目录之间切换。请求须指定预期 SHA-256，启动前固定和校验候选程序，切换前核对实际 worker 的 SHA-256 和当前宿主的工具集合、Schema 兼容性。路径、哈希或兼容性校验失败时保留原 worker。沿用进行中请求、后台作业、会话根与检查点的交接规则。
- **热重启检查点**：持久化 `PLUGIN_DATA` 检查点跨 `--hot-reload` 保留，仅临时内存/temp 测试检查点触发重置告警。常驻引擎的写入任务即使晚于调用方退出才完成，也须通知缓存；超出取消宽限期仍报告 `effects: unknown`。
- **宿主边界**：`plugin/hooks.template.json` matcher 锁定 Antigravity 内置工具 `edit_file|write_file`。截断的前置编辑请求复用路径检查，无法确认目标时拒绝。Windows Shell 的内联和独立验证与 `exec` 共用命令门禁，均不对 stdout/stderr 做凭据替换；`ANTIGRAVITY_*` 不传入 Shell 子进程。
- **可选读取预览**：`read_slices` 可用 `preview_lines` 请求单文件首段。Antigravity 的 `read_file` 预览须单独显式开启，仅以 `PostToolUse` 处理宿主已交付的、无指定范围的成功源码结果。禁止绕过宿主重新读盘。保留显式范围和无法识别的原始响应，预览标明实际行数、未展示部分和续读位置。

## 4. 可重评的技术路线与已知取舍

### 精简与稳定期

暂停新增独立 MCP 工具、虚拟 Shell 语法或内置命令、底层实验性机制。冻结批处理 DAG、交互作业等高级能力的功能扩张。沿用现有开关和默认行为，继续修复正确性、安全、兼容性和资源回收问题，允许补测试、合并重复实现和减少维护成本。只有维护者明确同意调整范围并同步更新这里和 AGENTS.md 后，才解冻对应项。

### 实验能力去留

在调整默认值、支持范围或契约前逐项复评。保留普通磁盘缓存、按需启动 LSP 和现有工具直启作为基线。下次评估最迟在下一大版本候选版前进行。

**2026-12-17 逐项结论**。Windows 本地 NTFS，基线 `adf7d77f`，每次只切换一项。除构建外，数字为交替对照的中位数，箭头从常规路径指向可选路径。MCP 使用独立进程和隔离的宿主目录。时间不含宿主 UI，不能外推到所有工程。

| 项目与决定 | 场景、收益与反例 | 维护边界与回退 |
| --- | --- | --- |
| `slim` 限源码构建 | 两次 release 均为 48,101,888 → 37,737,984 B，缩小 21.5%。两轮构建 171 → 200 秒、89 → 95 秒，缓存命中有差异。原七项任务均通过，各 19 次调用。 | 只适合无需 C#、PHP、Ruby 解析且在意体积的用户。19 → 16 种语法。搜索、分析和编辑仍须提示缺失，三类严格写入均拒绝且原文不变。需要这些语言时用默认构建，不增加发行组合。 |
| `AGYRS_NATIVE_SCAN` 移除 | 9 轮冷进程首次 glob，仓库 16.06 → 28.10 ms，752 条 Rust 路径一致。单目录 1.2 万文件 79.49 → 73.29 ms。取消后重查一致，不保证中止在途冷扫描。 | 单一场景收益不足以维护专用 Win32 枚举、忽略规则和截断分支。删去开关即可，统一走标准遍历。 |
| `AGYRS_NATIVE_WATCH` 限多工作区 | 5 轮各开 12 个根，线程 77 → 66，句柄 225 → 202。每组 60 次写入的查询可见延迟 1.12 → 1.04 ms。单次延迟差小。 | 本地 NTFS 多根可选。继续测试 IOCP 溢出重扫、取消、重挂与句柄释放。不可用或关闭时用 `notify`。 |
| `AGYRS_INDEX_USN` 移除 | 固定 V3，11 轮重开查询，仓库 89.12 → 89.83 ms，4,000 个小文件 119.36 → 121.41 ms。实测有效游标，模拟卷号、日志 ID、过期与未来序号异常均回退。 | 提示无法替代真实文件校验。移除日志 FFI、私有游标读写及开关。原游标留在原处，V3 格式不变。 |
| `AGYRS_INDEX_SHARED` 限双宿主 | 7 轮两端私有 V2 对共享 V3。本仓库快照总计 30.66 → 21.02 MB，第二端首查 65.58 → 75.29 ms，首端启动至后台发布 117 → 3,382 ms。4,000 个小文件反增至 0.91 → 1.56 MB。 | 仅适合愿意以构建开销换取双端快照复用的工程。保留权限隔离、原子发布、同大小同时间改写和损坏恢复测试。关闭后回到私有缓存。 |
| `AGYRS_WORKSPACE_BROKER` 限双宿主 | 5 轮 65 个 C++ 文件，真实 clangd。进程组私有提交 391 → 208 MiB，对端首次语义引用 244 → 3.32 ms。首端静态查询 16 → 53 ms，暖语义查询 2.38 → 3.43 ms。 | 两端使用相同真实根路径、默认 IPC 和相同语言服务配置。目录链接作 `cwd` 可能无法复用。验证服务 PID、配置隔离、写入失效和末端退出。关闭后各自懒启。 |
| Codex 跨版本热重载限频繁升级 | 5 轮普通重连对受管切换，同源码不同摘要的兼容二进制。连续成功读取间最大间隔 50.54 → 77.00 ms，含约 4 ms 采样及调度。热切换保留连接，不能据此承诺更快。 | 需要维持 stdio 时显式开启。监督进程等待作业结束，校验哈希、工具和语法。错误哈希与不兼容 slim 均拒绝，原进程仍可用。关闭后正常重启。 |

**复核方法**。在旧基线复现已移除的分支，在当前树复查替代路径。先用 `cargo build --release --locked -p agyrs-app`，设置 `$env:AGYRS_UNIFIED_BIN = (Resolve-Path target/release/agyrs.exe).Path`。下列命令验证行为，耗时和资源按上表场景另计，不设时间门槛。

- 构建对照用独立 `--target-dir`，精简版加 `--no-default-features --features slim`。分别指定二进制跑 `node tests/phase1-workflows.mjs`。用 `cargo test -p agyrs-edits --no-default-features --features slim --lib grammar` 检查写入保护。
- 扫描用仓库副本加一个 Rust 探针文件，以 `batch_search` 的 glob `**/*.rs`、`output_mode:"totals"` 首查并逐目录核对。旧版跑 `cargo test -p agyrs-core --lib catalog::native`，现跑 `cargo test -p agyrs-core --lib catalog`。监听开关各跑 `cargo test --release -p agyrs-core --lib watch_registration_and_write_to_sync_latency -- --ignored --nocapture` 和 `cargo test -p agyrs-win32 --lib iocp_reactor::directory`。
- 旧版 USN 在可读日志的 NTFS 上跑 `cargo test -p agyrs-win32 --lib win32::usn -- --include-ignored`。磁盘缓存置 1，两端共用本地数据根、分设私有目录。先全文搜索，等完整快照发布后用第二端首查并重开。共享和损坏恢复跑 `node --test tests/unified/index-cache.mjs`。
- Broker 用两端依次调用静态 `inspect`、`semantic_refs`、`lsp_status`，合计宿主、Broker 与语言服务进程。跑 `node --test --test-name-pattern="workspace broker" tests/unified/lsp.mjs`。热重载跑 `node --test tests/unified/reload.mjs` 和 `cargo test -p agyrs-app managed_handoff_rejects_contract_or_digest_drift`。

每项在本节记录场景、基线、可复跑命令、实测收益、反例、回退和跨模块维护成本。以真实工作流为主，微基准只作补充。权限、隔离、正确性及失败恢复须满足第 1–3 节。未列出的实验同样适用，解冻后新增实验须先写明评估节点和退出路径。

- **转为稳定功能**需有可重复的普遍收益和可承担的维护成本。
- **限特定场景保留**需写明受益用户、启用条件、支持边界和回退办法。
- **弃用并移除**适用于收益不足、风险无法控制或到期仍缺乏保留依据的能力。先列出影响、替代方案和迁移安排，再按契约变更流程独立移除和验证。到期不自动删除，也不默认续期。

### 其他取舍

- **进程启动**：保留当前私有控制台和无窗口路径。可用 `node scripts/bench-shell-startup.mjs --rounds 24` 分别比较作业配置、首次与第二次调用、原生直启与 Bash。任何控制台复用或预热方案都要再验证首次调用后协议可用、无弹窗、并发任务互不干扰、信号归属和进程树回收。当前不采用共享 `AllocConsole`，不同配置的耗时差不能当成复用收益。
- **展示策略**：日志识别阈值、导航扫描量、预留分配及宿主预算可据实测调整。验证须包含机器数据、失败根因、超出预算时的精确续读和批处理下游的原始字节。

- **搜索与解码极限**：`TailRing` 超 64 MiB 跨页回绕且遇跨页未闭合 ANSI 与半截 UTF-8 序列、无扩展名普通文件与 `DEFAULT_IGNORE_DIRS` 同名、显式 `encoding: "utf8"` 遇损坏 UTF-8 BOM 时损失解码保留 `\u{FEFF}`、以及超大仓触发 5 万文件 `exclude_tests` 回落共享路径列表均属明确接受的低频取舍。
- **Git / AST 极低频形态**：Git 纯 `reftable` 引用存储后端与跨行/嵌套构造器调用启发式识别暂不纳入静态索引范围（`use {}` 万层极端病态嵌套沿用第 1 节上限守卫）。
- **直启词法取舍**：`direct_spawn` 在 `Runtime::Pwsh` 下有意保留未加引号的单横线含 `.` 参数（如 `-Dfoo.bar=1`、`-I.`、`-mhttp.server`）为单个完整 `argv`，不复刻 `pwsh.exe` 按 `.` 拆分的词法怪癖。

## 5. 暂缓工作与已知问题（非永久契约）

- **暂缓**：冷建库异步取消。连续只读命令的跨调用自动提示暂缓，指南保留批处理建议。
- **Windows 限制**：日志读者持有快照至读取结束，策略读取与原子发布共用锁。Restart Manager 每次最多等待 4 秒，已进入内核或驱动的查询可能继续占用最多 4 个进程内探测槽，直至系统返回。
- **排空等待**：MCP stdio 收到 EOF 后为已取消请求保留 6 秒排空期，输出与畸形 `Content-Length` 帧排空各限 2 秒。热重载代理观察到宿主 EOF 后，在有界时间内交接排队请求，关闭 Worker 输入，再单独保留上述请求与输出排空时间。此时单次宿主写入限 2 秒。超时返回明确的传输错误。已进入系统调用的阻塞任务由操作系统调度，写入状态须据磁盘确认。

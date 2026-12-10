import { DiffFileCard, renderDiffFiles } from './diff-view.ts';
import { ContextPillItem, HostBridge, el, resolveFileTarget } from './host.ts';

type TabKey = 'checkpoints' | 'graph' | 'runtime';

interface TimelineTx {
  tx_id: string;
  rollback_target: string;
  label?: string;
  file_count?: number;
  paths?: string[];
  summary?: string;
}

interface LspServerSnap {
  language: string;
  server_name: string;
  project_root: string;
  installed: boolean;
  state: string;
  open_documents?: number;
  pid?: number;
  last_error?: string;
}

interface RepoStatusSnap {
  root: string;
  file_count?: number;
  loaded_content_bytes?: number;
  trigram_bytes?: number;
  watcher_active?: boolean;
  disk_cache_enabled?: boolean;
}

interface OverviewPayload {
  read_only?: boolean;
  worker_mode?: boolean;
  pid?: number;
  build_git_sha?: string;
  workspace_roots?: string[];
  workspace_status?: {
    repos?: RepoStatusSnap[];
    ast_cache_entries?: number;
    diff_cache_entries?: number;
  };
  lsp?: {
    disabled?: boolean;
    max_servers?: number;
    idle_timeout_secs?: number;
    servers?: LspServerSnap[];
  };
  checkpoints?: TimelineTx[];
}

const bridge = new HostBridge('agyrs-workbench');
const root = document.getElementById('app') ?? document.body;

let activeTab: TabKey = 'checkpoints';
let overview: OverviewPayload | null = null;
let diffRequest = 0;
let preview: { tx: TimelineTx; files: DiffFileCard[] } | null = null;
let pendingRollback: { target: string; paths?: string[] } | null = null;
let graphMode: 'impact' | 'dep' = 'impact';
let impactData: Record<string, unknown> | null = null;
let depData: Record<string, unknown> | null = null;
let depPathsInput = '';
let depDirection = 'both';
let depDepth = 1;
const selectedPills = new Map<string, ContextPillItem>();

let statusBarEl: HTMLElement | null = null;
let contentEl: HTMLElement | null = null;
let tabButtons = new Map<TabKey, HTMLButtonElement>();

function showStatus(message: string, kind: 'info' | 'ok' | 'err' = 'info'): void {
  if (!statusBarEl) return;
  statusBarEl.textContent = message;
  statusBarEl.className = kind === 'err' ? 'status-banner err' : kind === 'ok' ? 'status-banner ok' : 'status-banner';
}

bridge.setStatusSink(showStatus);

function syncTabButtons(): void {
  for (const [key, btn] of tabButtons) {
    btn.className = key === activeTab ? 'tab-btn active' : 'tab-btn';
  }
}

async function refreshOverview(): Promise<void> {
  showStatus('Loading workbench state...');
  const res = await bridge.callTool('ui_workbench_overview', {});
  if (!res.ok) {
    showStatus(res.text || 'Failed to load workbench overview', 'err');
    return;
  }
  overview = (res.structured as OverviewPayload | null) ?? overview;
  showStatus('Workbench synced', 'ok');
  renderActiveTab();
}

async function loadCheckpointDiff(tx: TimelineTx): Promise<void> {
  const request = ++diffRequest;
  const target = tx.rollback_target;
  preview = null;
  pendingRollback = null;
  renderActiveTab();
  showStatus(`Loading diff from ${tx.tx_id}...`);
  const res = await bridge.callTool('ui_checkpoint_diff', { target });
  if (request !== diffRequest) return;
  if (!res.ok) {
    showStatus(res.text || 'Failed to load checkpoint diff', 'err');
    return;
  }
  const card = (res.structured?.ui_card as Record<string, unknown> | undefined) ?? res.structured;
  preview = { tx, files: Array.isArray(card?.files) ? (card.files as DiffFileCard[]) : [] };
  showStatus(`Loaded diff from ${tx.tx_id} (${preview.files.length} file(s))`, 'ok');
  renderActiveTab();
}

async function executeRollback(target: string, paths: string[] | undefined, dryRun: boolean): Promise<void> {
  showStatus(dryRun ? `Previewing rollback for ${target}...` : `Rolling back ${target}...`);
  const args: Record<string, unknown> = { target, dry_run: dryRun };
  if (paths && paths.length > 0) args.paths = paths;
  const res = await bridge.callTool('ui_checkpoint_rollback', args);
  if (!res.ok) {
    showStatus(res.text || 'Rollback failed', 'err');
    return;
  }
  pendingRollback = null;
  showStatus(res.text.split('\n')[0] || 'Rollback finished', 'ok');
  if (!dryRun) {
    ++diffRequest;
    preview = null;
    renderActiveTab();
    await refreshOverview();
  }
}

function renderCheckpointsTab(host: HTMLElement): void {
  const readOnly = Boolean(overview?.read_only);
  const top = el('div', 'row-head');
  top.appendChild(
    el('span', 'muted', readOnly ? 'Read-only server (--read-only): rollback locked' : 'Select a transaction to inspect or rollback'),
  );
  const refreshBtn = el('button', 'btn', 'Refresh timeline');
  refreshBtn.type = 'button';
  refreshBtn.addEventListener('click', () => {
    void refreshOverview();
  });
  top.appendChild(refreshBtn);
  host.appendChild(top);

  const txs = overview?.checkpoints ?? [];
  if (txs.length === 0) {
    host.appendChild(el('div', 'empty-note', 'No checkpoints recorded in this session yet.'));
    return;
  }

  const list = el('div', 'list');
  for (const tx of txs) {
    const row = el('div', 'row-card');
    const head = el('div', 'row-head');
    const left = el('div', 'controls');
    left.appendChild(el('span', 'mono', tx.tx_id));
    if (tx.label) left.appendChild(el('span', 'badge badge-info', tx.label));
    if (typeof tx.file_count === 'number') {
      left.appendChild(el('span', 'badge', `${tx.file_count} file(s)`));
    }
    const actions = el('div', 'controls');
    const diffBtn = el('button', 'btn', 'View Diff');
    diffBtn.type = 'button';
    diffBtn.addEventListener('click', () => {
      void loadCheckpointDiff(tx);
    });
    const dryBtn = el('button', 'btn', 'Dry-run');
    dryBtn.type = 'button';
    dryBtn.addEventListener('click', () => {
      void executeRollback(tx.rollback_target, undefined, true);
    });
    const rbBtn = el('button', 'btn btn-danger', 'Rollback batch');
    rbBtn.type = 'button';
    rbBtn.disabled = readOnly;
    rbBtn.addEventListener('click', () => {
      pendingRollback = { target: tx.rollback_target };
      renderActiveTab();
    });
    actions.append(diffBtn, dryBtn, rbBtn);
    head.append(left, actions);
    row.appendChild(head);
    if (tx.summary) row.appendChild(el('div', 'muted', tx.summary));
    list.appendChild(row);
  }
  host.appendChild(list);

  if (pendingRollback) {
    const bar = el('div', 'confirm-bar');
    const scope = pendingRollback.paths?.length
      ? `${pendingRollback.paths.join(', ')} to ${pendingRollback.target}`
      : `all transactions after ${pendingRollback.target}`;
    bar.appendChild(el('span', undefined, `Confirm rollback of ${scope}?`));
    const btns = el('div', 'controls');
    const confirmBtn = el('button', 'btn btn-danger', 'Confirm Rollback');
    confirmBtn.type = 'button';
    confirmBtn.addEventListener('click', () => {
      if (pendingRollback) {
        void executeRollback(pendingRollback.target, pendingRollback.paths, false);
      }
    });
    const cancelBtn = el('button', 'btn', 'Cancel');
    cancelBtn.type = 'button';
    cancelBtn.addEventListener('click', () => {
      pendingRollback = null;
      renderActiveTab();
    });
    btns.append(confirmBtn, cancelBtn);
    bar.appendChild(btns);
    host.appendChild(bar);
  }

  if (preview) {
    const { tx, files } = preview;
    const title = el('div', 'title-row', `Changes from ${tx.tx_id} through latest`);
    host.appendChild(title);
    host.appendChild(
      renderDiffFiles(files, bridge, {
        baseRoot: overview?.workspace_roots?.[0],
        expandedByDefault: files.length <= 3,
        readOnly,
        onRollbackFile: (relPath) => {
          pendingRollback = { target: tx.rollback_target, paths: [relPath] };
          renderActiveTab();
        },
      }),
    );
  }
}

function togglePill(key: string, label: string, text: string, checked: boolean): void {
  if (checked) {
    selectedPills.set(key, { label, text });
  } else {
    selectedPills.delete(key);
  }
  renderActiveTab();
}

function renderPillBar(host: HTMLElement): void {
  if (selectedPills.size === 0 || !bridge.canUpdateModelContext()) return;
  const bar = el('div', 'pill-bar');
  bar.appendChild(el('span', undefined, `${selectedPills.size} symbol/file item(s) selected`));
  const controls = el('div', 'controls');
  const sendBtn = el('button', 'btn btn-primary', 'Attach Pill to Next Message');
  sendBtn.type = 'button';
  sendBtn.addEventListener('click', () => {
    void bridge.attachContextPills(Array.from(selectedPills.values()));
  });
  const clearBtn = el('button', 'btn', 'Clear');
  clearBtn.type = 'button';
  clearBtn.addEventListener('click', () => {
    selectedPills.clear();
    void bridge.attachContextPills([]);
    renderActiveTab();
  });
  controls.append(sendBtn, clearBtn);
  bar.appendChild(controls);
  host.appendChild(bar);
}

async function runImpactQuery(): Promise<void> {
  showStatus('Running diff_impact...');
  const res = await bridge.callTool('ui_diff_impact', { with_callers: true, with_tests: true });
  if (!res.ok) {
    showStatus(res.text || 'diff_impact failed', 'err');
    return;
  }
  impactData = (res.structured?.ui_card as Record<string, unknown> | undefined) ?? res.structured;
  showStatus('diff_impact updated', 'ok');
  renderActiveTab();
}

async function runDepQuery(): Promise<void> {
  const paths = depPathsInput
    .split(',')
    .map((s) => s.trim())
    .filter((s) => s.length > 0);
  if (paths.length === 0) {
    showStatus('Enter comma-separated path(s) for dep_graph', 'err');
    return;
  }
  showStatus('Running dep_graph...');
  const res = await bridge.callTool('ui_dep_graph', {
    paths,
    direction: depDirection,
    depth: depDepth,
    detect_cycles: true,
  });
  if (!res.ok) {
    showStatus(res.text || 'dep_graph failed', 'err');
    return;
  }
  depData = (res.structured?.ui_card as Record<string, unknown> | undefined) ?? res.structured;
  showStatus('dep_graph updated', 'ok');
  renderActiveTab();
}

function renderSelectableItemRow(
  key: string,
  label: string,
  pillText: string,
  filePath: string,
  line?: number,
  extra?: string,
): HTMLElement {
  const row = el('div', 'row-card');
  const head = el('div', 'row-head');
  const left = el('div', 'controls');
  if (bridge.canUpdateModelContext()) {
    const cb = document.createElement('input');
    cb.type = 'checkbox';
    cb.checked = selectedPills.has(key);
    cb.addEventListener('change', () => togglePill(key, label, pillText, cb.checked));
    left.appendChild(cb);
  }
  const btn = el('button', 'link-btn', line ? `${filePath}:${line}` : filePath);
  btn.type = 'button';
  btn.addEventListener('click', () => {
    void bridge.openFileInAuxPane(filePath, line);
  });
  left.appendChild(btn);
  if (label !== filePath) {
    left.appendChild(el('span', 'badge badge-info', label));
  }
  head.appendChild(left);
  if (extra) head.appendChild(el('span', 'muted', extra));
  row.appendChild(head);
  return row;
}

function renderGraphTab(host: HTMLElement): void {
  const bar = el('div', 'row-head');
  const modeControls = el('div', 'controls');
  const impBtn = el('button', graphMode === 'impact' ? 'btn btn-primary' : 'btn', 'Diff Impact');
  impBtn.type = 'button';
  impBtn.addEventListener('click', () => {
    graphMode = 'impact';
    renderActiveTab();
    if (!impactData) void runImpactQuery();
  });
  const depBtn = el('button', graphMode === 'dep' ? 'btn btn-primary' : 'btn', 'Dep Graph');
  depBtn.type = 'button';
  depBtn.addEventListener('click', () => {
    graphMode = 'dep';
    renderActiveTab();
  });
  modeControls.append(impBtn, depBtn);
  bar.appendChild(modeControls);

  if (graphMode === 'impact') {
    const runBtn = el('button', 'btn', 'Analyze Workspace Diff');
    runBtn.type = 'button';
    runBtn.addEventListener('click', () => {
      void runImpactQuery();
    });
    bar.appendChild(runBtn);
    host.appendChild(bar);
    renderPillBar(host);

    if (!impactData) {
      host.appendChild(el('div', 'empty-note', 'Click "Analyze Workspace Diff" to inspect changed symbols and callers.'));
      return;
    }
    const files = Array.isArray(impactData.files) ? (impactData.files as Record<string, unknown>[]) : [];
    const callers = Array.isArray(impactData.callers) ? (impactData.callers as Record<string, unknown>[]) : [];
    const baseRoot =
      (typeof impactData.repo_root === 'string' && impactData.repo_root) ||
      overview?.workspace_roots?.[0];

    host.appendChild(
      el('div', 'muted', `Impacted files: ${files.length} | Caller symbol groups: ${callers.length}`),
    );
    const list = el('div', 'list');
    for (const f of files) {
      const p = String(f.path ?? '');
      const target = resolveFileTarget(baseRoot, String(f.uri ?? f.abs_path ?? p));
      const syms = Array.isArray(f.symbols) ? (f.symbols as Record<string, unknown>[]) : [];
      const delta = `+${Number(f.added_lines ?? 0)} / -${Number(f.removed_lines ?? 0)}`;
      list.appendChild(
        renderSelectableItemRow(`file:${p}`, p, `Impacted file: ${p} (${delta})`, target, undefined, `${String(f.status ?? '')} ${delta}`),
      );
      for (const s of syms) {
        const symName = String(s.name ?? s.bare_name ?? '');
        const line = typeof s.line === 'number' ? s.line : undefined;
        const changeKind = String(s.change_kind ?? '');
        if (!symName) continue;
        list.appendChild(
          renderSelectableItemRow(
            `sym:${p}:${symName}`,
            symName,
            `Changed symbol ${symName} (${changeKind}) at ${p}:${line ?? 1}`,
            target,
            line,
            changeKind,
          ),
        );
      }
    }
    for (const grp of callers) {
      const sym = String(grp.symbol ?? grp.caller ?? 'caller');
      const hits = Array.isArray(grp.hits) ? (grp.hits as Record<string, unknown>[]) : [];
      for (const h of hits) {
        const p = String(h.path ?? '');
        const target = resolveFileTarget(baseRoot, p);
        const line = typeof h.line === 'number' ? h.line : undefined;
        list.appendChild(
          renderSelectableItemRow(
            `caller:${p}:${line ?? 0}:${sym}`,
            `caller of ${sym}`,
            `Caller of ${sym} at ${p}:${line ?? 1}`,
            target,
            line,
            String(h.snippet ?? ''),
          ),
        );
      }
    }
    host.appendChild(list);
    return;
  }

  host.appendChild(bar);
  const queryRow = el('div', 'controls');
  const input = document.createElement('input');
  input.className = 'input';
  input.style.flex = '1';
  input.placeholder = 'Comma-separated paths, e.g. crates/agyrs-mcp/src/tools.rs';
  input.value = depPathsInput;
  input.addEventListener('input', () => {
    depPathsInput = input.value;
  });
  const dirSel = document.createElement('select');
  dirSel.className = 'select';
  for (const d of ['both', 'deps', 'rdeps']) {
    const opt = document.createElement('option');
    opt.value = d;
    opt.textContent = d;
    if (d === depDirection) opt.selected = true;
    dirSel.appendChild(opt);
  }
  dirSel.addEventListener('change', () => {
    depDirection = dirSel.value;
  });
  const depthSel = document.createElement('select');
  depthSel.className = 'select';
  for (const n of [1, 2, 3]) {
    const opt = document.createElement('option');
    opt.value = String(n);
    opt.textContent = `depth=${n}`;
    if (n === depDepth) opt.selected = true;
    depthSel.appendChild(opt);
  }
  depthSel.addEventListener('change', () => {
    depDepth = Number(depthSel.value);
  });
  const goBtn = el('button', 'btn btn-primary', 'Query');
  goBtn.type = 'button';
  goBtn.addEventListener('click', () => {
    void runDepQuery();
  });
  queryRow.append(input, dirSel, depthSel, goBtn);
  host.appendChild(queryRow);
  renderPillBar(host);

  if (!depData) {
    host.appendChild(el('div', 'empty-note', 'Enter file or directory paths and click Query.'));
    return;
  }
  const nodes = Array.isArray(depData.nodes) ? (depData.nodes as Record<string, unknown>[]) : [];
  const edges = Array.isArray(depData.edges) ? (depData.edges as Record<string, unknown>[]) : [];
  const cycles = Array.isArray(depData.cycles) ? (depData.cycles as unknown[]) : [];
  const baseRoot =
    (typeof depData.root === 'string' && depData.root) || overview?.workspace_roots?.[0];
  host.appendChild(
    el('div', 'muted', `Nodes: ${nodes.length} | Edges: ${edges.length} | Cycles: ${cycles.length}`),
  );
  const list = el('div', 'list');
  for (const n of nodes) {
    const id = String(n.path ?? n.id ?? '');
    const target = resolveFileTarget(baseRoot, String(n.uri ?? id));
    const tags: string[] = [];
    if (n.is_focus) tags.push('focus');
    if (n.in_cycle) tags.push('cycle');
    tags.push(`in:${Number(n.in_degree ?? 0)} out:${Number(n.out_degree ?? 0)}`);
    list.appendChild(
      renderSelectableItemRow(`node:${id}`, id, `Dep graph node: ${id} (${tags.join(', ')})`, target, undefined, tags.join(' | ')),
    );
  }
  host.appendChild(list);
}

async function runControl(action: string, extra: Record<string, unknown> = {}): Promise<void> {
  showStatus(`Running ${action}...`);
  const res = await bridge.callTool('ui_runtime_control', { action, ...extra });
  if (!res.ok) {
    showStatus(res.text || `${action} failed`, 'err');
    return;
  }
  showStatus(res.text.split('\n')[0] || `${action} completed`, 'ok');
  await refreshOverview();
}

function renderRuntimeTab(host: HTMLElement): void {
  const readOnly = overview?.read_only === true;
  const actions = el('div', 'controls');
  const refreshIdx = el('button', 'btn', 'Refresh Index');
  refreshIdx.type = 'button';
  refreshIdx.disabled = readOnly;
  refreshIdx.addEventListener('click', () => {
    void runControl('refresh_index');
  });
  const clearDiff = el('button', 'btn', 'Clear Diff Cache');
  clearDiff.type = 'button';
  clearDiff.disabled = readOnly;
  clearDiff.addEventListener('click', () => {
    void runControl('clear_diff_cache');
  });
  const syncBtn = el('button', 'btn', 'Reload Status');
  syncBtn.type = 'button';
  syncBtn.addEventListener('click', () => {
    void refreshOverview();
  });
  actions.append(refreshIdx, clearDiff, syncBtn);
  host.appendChild(actions);
  if (readOnly) {
    host.appendChild(el('div', 'muted', 'Read-only server (--read-only): index/cache/LSP mutations locked.'));
  }

  const infoCard = el('div', 'row-card');
  infoCard.appendChild(
    el(
      'div',
      'mono',
      `pid=${overview?.pid ?? '-'} worker=${String(overview?.worker_mode ?? false)} sha=${overview?.build_git_sha ?? '-'} ast=${overview?.workspace_status?.ast_cache_entries ?? 0} diff_cache=${overview?.workspace_status?.diff_cache_entries ?? 0}`,
    ),
  );
  for (const repo of overview?.workspace_status?.repos ?? []) {
    infoCard.appendChild(
      el(
        'div',
        'muted',
        `Repo: ${repo.root} | files=${repo.file_count ?? 0} watcher=${String(repo.watcher_active ?? false)} disk_cache=${String(repo.disk_cache_enabled ?? false)}`,
      ),
    );
  }
  host.appendChild(infoCard);

  host.appendChild(el('div', 'title-row', 'Lazy LSP Proxy'));
  const servers = overview?.lsp?.servers ?? [];
  if (servers.length === 0) {
    host.appendChild(
      el(
        'div',
        'empty-note',
        overview?.lsp?.disabled
          ? 'LSP disabled via AGYRS_LSP_DISABLE'
          : 'No workspace roots tracked yet for LSP detection.',
      ),
    );
    return;
  }

  const list = el('div', 'list');
  for (const srv of servers) {
    const row = el('div', 'row-card');
    const head = el('div', 'row-head');
    const left = el('div', 'controls');
    left.appendChild(el('span', 'mono', `${srv.language} (${srv.server_name})`));
    const badgeCls =
      srv.state === 'ready'
        ? 'badge badge-success'
        : srv.state === 'failed'
          ? 'badge badge-danger'
          : 'badge';
    left.appendChild(el('span', badgeCls, srv.state));
    if (!srv.installed) left.appendChild(el('span', 'badge badge-warning', 'not installed'));

    const btns = el('div', 'controls');
    const warm = el('button', 'btn', 'Warmup');
    warm.type = 'button';
    warm.disabled = readOnly || !srv.installed;
    warm.addEventListener('click', () => {
      void runControl('lsp_warmup', { language: srv.language, cwd: srv.project_root });
    });
    const restart = el('button', 'btn', 'Restart');
    restart.type = 'button';
    restart.disabled = readOnly || !srv.installed;
    restart.addEventListener('click', () => {
      void runControl('lsp_restart', { language: srv.language, cwd: srv.project_root });
    });
    const stop = el('button', 'btn btn-danger', 'Stop');
    stop.type = 'button';
    stop.disabled = readOnly;
    stop.addEventListener('click', () => {
      void runControl('lsp_stop', { language: srv.language, cwd: srv.project_root });
    });
    btns.append(warm, restart, stop);
    head.append(left, btns);
    row.appendChild(head);
    row.appendChild(
      el(
        'div',
        'muted',
        `${srv.project_root} | docs=${srv.open_documents ?? 0} pid=${srv.pid ?? '-'}${srv.last_error ? ` | ${srv.last_error}` : ''}`,
      ),
    );
    list.appendChild(row);
  }
  host.appendChild(list);
}

function renderActiveTab(): void {
  if (!contentEl) return;
  contentEl.replaceChildren();
  if (activeTab === 'checkpoints') {
    renderCheckpointsTab(contentEl);
  } else if (activeTab === 'graph') {
    renderGraphTab(contentEl);
  } else {
    renderRuntimeTab(contentEl);
  }
}

function mountShell(): void {
  const shell = el('div', 'shell');
  const card = el('div', 'card');
  const header = el('div', 'header-bar');
  const title = el('div', 'title-row');
  title.appendChild(el('span', undefined, 'agyrs Workbench'));
  title.appendChild(el('span', 'badge badge-info', 'MCP Apps'));
  header.appendChild(title);

  const tabs = el('div', 'tabs');
  const defs: Array<[TabKey, string]> = [
    ['checkpoints', 'Checkpoints'],
    ['graph', 'Graph & Impact'],
    ['runtime', 'Runtime & LSP'],
  ];
  for (const [key, label] of defs) {
    const btn = el('button', 'tab-btn', label);
    btn.type = 'button';
    btn.addEventListener('click', () => {
      activeTab = key;
      syncTabButtons();
      renderActiveTab();
    });
    tabButtons.set(key, btn);
    tabs.appendChild(btn);
  }

  statusBarEl = el('div', 'status-banner', 'Connecting to Antigravity host...');
  contentEl = el('div', 'shell');

  card.append(header, tabs, contentEl);
  shell.append(statusBarEl, card);
  root.replaceChildren(shell);
  syncTabButtons();
}

mountShell();

void bridge
  .connect({
    onToolResult: ({ text, isError, structured }) => {
      if (isError) {
        showStatus(text || 'Workbench error', 'err');
        return;
      }
      if (structured) {
        overview = structured as OverviewPayload;
        showStatus('Workbench ready', 'ok');
        renderActiveTab();
      }
    },
  })
  .then(() => {
    if (!overview && bridge.canCallServerTools()) {
      void refreshOverview();
    } else if (!overview) {
      renderActiveTab();
    }
  })
  .catch((err) => {
    showStatus(`Connection error: ${err instanceof Error ? err.message : String(err)}`, 'err');
  });

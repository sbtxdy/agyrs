import { DiffFileCard, renderDiffFiles } from './diff-view.ts';
import { ContextPillItem, HostBridge, el, resolveFileTarget } from './host.ts';

const bridge = new HostBridge('agyrs-inline-card');
const root = document.getElementById('app') ?? document.body;

let statusEl: HTMLElement | null = null;
let bodyEl: HTMLElement | null = null;
const selectedPills = new Map<string, ContextPillItem>();
let lastResult: { text: string; isError: boolean; structured: Record<string, unknown> | null } | null = null;

function setStatus(msg: string, kind: 'info' | 'ok' | 'err' = 'info'): void {
  if (!statusEl) return;
  statusEl.textContent = msg;
  statusEl.className = kind === 'err' ? 'status-banner err' : kind === 'ok' ? 'status-banner ok' : 'status-banner';
}

bridge.setStatusSink(setStatus);

function renderCard(): void {
  if (!bodyEl) return;
  bodyEl.replaceChildren();
  if (!lastResult) {
    bodyEl.appendChild(el('div', 'muted', 'Waiting for tool result...'));
    return;
  }

  const card = (lastResult.structured?.ui_card as Record<string, unknown> | undefined) ?? null;
  if (!card) {
    bodyEl.appendChild(el('div', 'mono', lastResult.text || '(No UI card payload)'));
    return;
  }

  const kind = String(card.kind ?? 'preview');
  const details = document.createElement('details');
  details.open = false;

  const summary = document.createElement('summary');
  summary.className = 'row-head';
  const left = el('div', 'controls');

  if (kind === 'apply_edits_preview') {
    const files = Array.isArray(card.files) ? (card.files as DiffFileCard[]) : [];
    const dryRun = Boolean(card.dry_run);
    const sum = (card.summary as Record<string, unknown> | undefined) ?? undefined;
    const txId = typeof card.tx_id === 'string' ? card.tx_id : undefined;
    left.appendChild(el('span', 'badge badge-info', dryRun ? 'Dry-Run Diff' : 'Applied Diff'));
    left.appendChild(el('span', 'mono', `${Number(sum?.changed ?? files.length)} file(s)`));
    if (txId) left.appendChild(el('span', 'badge', txId));
    summary.appendChild(left);
    details.appendChild(summary);
    const wrap = el('div', 'shell');
    const baseRoot = typeof card.repo_root === 'string' ? card.repo_root : undefined;
    wrap.appendChild(renderDiffFiles(files, bridge, { baseRoot, expandedByDefault: files.length <= 2 }));
    details.appendChild(wrap);
    bodyEl.appendChild(details);
    return;
  }

  if (kind === 'diff_impact') {
    const files = Array.isArray(card.files) ? (card.files as Record<string, unknown>[]) : [];
    const callers = Array.isArray(card.callers) ? (card.callers as Record<string, unknown>[]) : [];
    const baseRoot = typeof card.repo_root === 'string' ? card.repo_root : undefined;
    left.appendChild(el('span', 'badge badge-info', 'Diff Impact'));
    left.appendChild(el('span', 'mono', `${files.length} file(s), ${callers.length} caller group(s)`));
    summary.appendChild(left);
    details.appendChild(summary);

    const wrap = el('div', 'shell');
    if (selectedPills.size > 0 && bridge.canUpdateModelContext()) {
      const pillBar = el('div', 'pill-bar');
      pillBar.appendChild(el('span', undefined, `${selectedPills.size} selected`));
      const attachBtn = el('button', 'btn btn-primary', 'Attach Pill');
      attachBtn.type = 'button';
      attachBtn.addEventListener('click', () => {
        void bridge.attachContextPills(Array.from(selectedPills.values()));
      });
      pillBar.appendChild(attachBtn);
      wrap.appendChild(pillBar);
    }

    const list = el('div', 'list');
    for (const f of files) {
      const p = String(f.path ?? '');
      const target = resolveFileTarget(baseRoot, String(f.uri ?? f.abs_path ?? p));
      const row = el('div', 'row-card');
      const head = el('div', 'row-head');
      const c = el('div', 'controls');
      if (bridge.canUpdateModelContext()) {
        const cb = document.createElement('input');
        cb.type = 'checkbox';
        cb.checked = selectedPills.has(p);
        cb.addEventListener('change', () => {
          if (cb.checked) selectedPills.set(p, { label: p, text: `Impacted file: ${p}` });
          else selectedPills.delete(p);
          renderCard();
        });
        c.appendChild(cb);
      }
      const btn = el('button', 'link-btn', p);
      btn.type = 'button';
      btn.addEventListener('click', () => {
        void bridge.openFileInAuxPane(target);
      });
      c.appendChild(btn);
      head.appendChild(c);
      head.appendChild(el('span', 'muted', `+${Number(f.added_lines ?? 0)} / -${Number(f.removed_lines ?? 0)}`));
      row.appendChild(head);
      list.appendChild(row);
    }
    for (const grp of callers) {
      const sym = String(grp.symbol ?? grp.caller ?? '');
      const hits = Array.isArray(grp.hits) ? (grp.hits as Record<string, unknown>[]) : [];
      for (const h of hits) {
        const p = String(h.path ?? '');
        const target = resolveFileTarget(baseRoot, p);
        const line = typeof h.line === 'number' ? h.line : undefined;
        const row = el('div', 'row-card');
        const btn = el('button', 'link-btn', `${p}:${line ?? 1} (${sym})`);
        btn.type = 'button';
        btn.addEventListener('click', () => {
          void bridge.openFileInAuxPane(target, line);
        });
        row.appendChild(btn);
        list.appendChild(row);
      }
    }
    wrap.appendChild(list);
    details.appendChild(wrap);
    bodyEl.appendChild(details);
    return;
  }

  if (kind === 'dep_graph') {
    const nodes = Array.isArray(card.nodes) ? (card.nodes as Record<string, unknown>[]) : [];
    const edges = Array.isArray(card.edges) ? (card.edges as Record<string, unknown>[]) : [];
    const cycles = Array.isArray(card.cycles) ? (card.cycles as unknown[]) : [];
    const baseRoot = typeof card.root === 'string' ? card.root : undefined;
    left.appendChild(el('span', 'badge badge-info', 'Dep Graph'));
    left.appendChild(el('span', 'mono', `${nodes.length} node(s), ${edges.length} edge(s), ${cycles.length} cycle(s)`));
    summary.appendChild(left);
    details.appendChild(summary);
    const wrap = el('div', 'shell');
    const list = el('div', 'list');
    for (const n of nodes) {
      const id = String(n.id ?? n.path ?? '');
      const target = resolveFileTarget(baseRoot, id);
      const row = el('div', 'row-card');
      const head = el('div', 'row-head');
      const btn = el('button', 'link-btn', id);
      btn.type = 'button';
      btn.addEventListener('click', () => {
        void bridge.openFileInAuxPane(target);
      });
      head.appendChild(btn);
      head.appendChild(el('span', 'muted', `in:${Number(n.in_degree ?? 0)} out:${Number(n.out_degree ?? 0)}`));
      row.appendChild(head);
      list.appendChild(row);
    }
    wrap.appendChild(list);
    details.appendChild(wrap);
    bodyEl.appendChild(details);
    return;
  }

  left.appendChild(el('span', 'badge badge-info', kind));
  summary.appendChild(left);
  details.appendChild(summary);
  details.appendChild(el('pre', 'diff-body', JSON.stringify(card, null, 2)));
  bodyEl.appendChild(details);
}

function mount(): void {
  const shell = el('div', 'shell');
  const card = el('div', 'card');
  bodyEl = el('div', 'shell');
  statusEl = el('div', 'status-banner', 'Ready');
  card.appendChild(bodyEl);
  shell.append(card, statusEl);
  root.replaceChildren(shell);
}

mount();

void bridge
  .connect({
    onToolInput: () => {
      setStatus('Running...');
    },
    onToolResult: (result) => {
      lastResult = result;
      setStatus(result.isError ? 'Completed with errors' : 'Expand summary above to inspect details', result.isError ? 'err' : 'ok');
      renderCard();
    },
  })
  .catch((err) => {
    setStatus(`UI bridge error: ${err instanceof Error ? err.message : String(err)}`, 'err');
  });

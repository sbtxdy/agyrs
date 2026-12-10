import { HostBridge, el, resolveFileTarget } from './host.ts';

export interface DiffFileCard {
  path: string;
  abs_path?: string;
  uri?: string;
  rename_to?: string | null;
  action?: string;
  status?: string;
  added?: number;
  removed?: number;
  line_delta?: number;
  hunks?: number;
  hunk_count?: number;
  diff?: string;
  diff_preview?: string;
  truncated?: boolean;
}

export function renderUnifiedDiffBlock(diffText: string): HTMLElement {
  const pre = el('div', 'diff-body');
  const lines = diffText.split('\n');
  for (const line of lines) {
    let cls = 'diff-line';
    if (line.startsWith('+++') || line.startsWith('---') || line.startsWith('@@')) {
      cls += ' diff-hunk';
    } else if (line.startsWith('+')) {
      cls += ' diff-add';
    } else if (line.startsWith('-')) {
      cls += ' diff-del';
    }
    pre.appendChild(el('div', cls, line));
  }
  return pre;
}

export function renderDiffFiles(
  files: DiffFileCard[],
  bridge: HostBridge,
  options: {
    baseRoot?: string;
    expandedByDefault?: boolean;
    onRollbackFile?: (relPath: string) => void;
    readOnly?: boolean;
  } = {},
): HTMLElement {
  const container = el('div', 'list');
  if (files.length === 0) {
    container.appendChild(el('div', 'empty-note', 'No diff entries.'));
    return container;
  }

  for (const f of files) {
    const details = document.createElement('details');
    details.className = 'diff-file';
    if (options.expandedByDefault) {
      details.open = true;
    }

    const summary = document.createElement('summary');
    summary.className = 'diff-file-head';

    const left = el('div', 'controls');
    const rawTarget = f.uri || f.abs_path || f.path;
    const targetUri = resolveFileTarget(options.baseRoot, rawTarget);
    const label = f.rename_to ? `${f.path} -> ${f.rename_to}` : f.path;
    const pathBtn = el('button', 'link-btn', label);
    pathBtn.type = 'button';
    pathBtn.title = 'Open file in side pane';
    pathBtn.addEventListener('click', (ev) => {
      ev.preventDefault();
      ev.stopPropagation();
      void bridge.openFileInAuxPane(targetUri);
    });
    left.appendChild(pathBtn);

    const status = f.action || f.status;
    if (status) {
      left.appendChild(el('span', 'badge', status));
    }
    if (typeof f.added === 'number' || typeof f.removed === 'number') {
      left.appendChild(
        el('span', 'badge badge-info', `+${f.added ?? 0} / -${f.removed ?? 0}`),
      );
    } else if (typeof f.line_delta === 'number') {
      const sign = f.line_delta > 0 ? `+${f.line_delta}` : String(f.line_delta);
      left.appendChild(el('span', 'badge badge-info', `delta ${sign}`));
    }
    const hunks = f.hunks ?? f.hunk_count;
    if (typeof hunks === 'number' && hunks > 0) {
      left.appendChild(el('span', 'badge', `${hunks} hunk(s)`));
    }
    if (f.truncated) {
      left.appendChild(el('span', 'badge badge-warning', 'truncated'));
    }

    const right = el('div', 'controls');
    if (options.onRollbackFile) {
      const rbBtn = el('button', 'btn btn-danger', 'Rollback file');
      rbBtn.type = 'button';
      rbBtn.disabled = Boolean(options.readOnly);
      rbBtn.addEventListener('click', (ev) => {
        ev.preventDefault();
        ev.stopPropagation();
        options.onRollbackFile?.(f.rename_to ?? f.path);
      });
      right.appendChild(rbBtn);
    }

    summary.appendChild(left);
    summary.appendChild(right);
    details.appendChild(summary);

    const diffBody = f.diff ?? f.diff_preview;
    if (diffBody && diffBody.trim().length > 0) {
      details.appendChild(renderUnifiedDiffBlock(diffBody));
    } else {
      details.appendChild(el('div', 'muted', '  (Diff preview omitted or no textual diff)'));
    }

    container.appendChild(details);
  }

  return container;
}

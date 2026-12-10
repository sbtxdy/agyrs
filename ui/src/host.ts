import {
  App,
  applyDocumentTheme,
  applyHostStyleVariables,
  type McpUiHostContext,
  type StandardSchemaV1,
} from '@modelcontextprotocol/ext-apps';

export interface ToolInvokeResult {
  ok: boolean;
  text: string;
  structured: Record<string, unknown> | null;
}

export interface ContextPillItem {
  label: string;
  text: string;
}

const toggleAuxPaneResultSchema: StandardSchemaV1<{ isError?: boolean }> = {
  '~standard': {
    version: 1,
    vendor: 'agyrs',
    validate: (value) => ({
      value: (typeof value === 'object' && value !== null ? value : {}) as { isError?: boolean },
    }),
  },
};

export function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className?: string,
  text?: string,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

export function extractResultText(result: { content?: unknown[] } | null | undefined): string {
  if (!result || !Array.isArray(result.content)) return '';
  const parts: string[] = [];
  for (const item of result.content) {
    if (
      typeof item === 'object' &&
      item !== null &&
      'type' in item &&
      (item as { type: unknown }).type === 'text' &&
      'text' in item &&
      typeof (item as { text: unknown }).text === 'string'
    ) {
      parts.push((item as { text: string }).text);
    }
  }
  return parts.join('\n');
}

export function resolveFileTarget(rootDir: string | undefined, pathOrUri: string): string {
  if (pathOrUri.startsWith('file://')) return pathOrUri;
  const norm = pathOrUri.replace(/\\/g, '/');
  if (/^[a-zA-Z]:\//.test(norm) || norm.startsWith('/')) {
    return norm;
  }
  if (!rootDir) return norm;
  const cleanRoot = rootDir.replace(/\\/g, '/').replace(/\/+$/, '');
  const cleanRel = norm.replace(/^\.\//, '').replace(/^\/+/, '');
  return cleanRel ? `${cleanRoot}/${cleanRel}` : cleanRoot;
}

function encodeUriPathSegments(normalized: string, preserveDrive: boolean): string {
  const parts = normalized.split('/');
  const encoded = parts.map((seg, idx) => {
    if (idx === 0 && preserveDrive && /^[a-zA-Z]:$/.test(seg)) return seg;
    return encodeURIComponent(seg);
  });
  return encoded.join('/');
}

export function toFileUri(pathOrUri: string): string {
  if (pathOrUri.startsWith('file://')) return pathOrUri;
  const normalized = pathOrUri.replace(/\\/g, '/');
  if (/^[a-zA-Z]:\//.test(normalized)) {
    return `file:///${encodeUriPathSegments(normalized, true)}`;
  }
  if (normalized.startsWith('/')) {
    return `file://${encodeUriPathSegments(normalized, false)}`;
  }
  return `file:///${encodeUriPathSegments(normalized, false)}`;
}

export class HostBridge {
  readonly app: App;
  private statusSink?: (message: string, kind?: 'info' | 'ok' | 'err') => void;

  constructor(name: string) {
    this.app = new App({ name, version: '4.1.0' }, {});
  }

  setStatusSink(sink: (message: string, kind?: 'info' | 'ok' | 'err') => void): void {
    this.statusSink = sink;
  }

  notifyStatus(message: string, kind: 'info' | 'ok' | 'err' = 'info'): void {
    this.statusSink?.(message, kind);
  }

  applyContext(ctx: McpUiHostContext | undefined): void {
    if (!ctx) return;
    if (ctx.theme) applyDocumentTheme(ctx.theme);
    if (ctx.styles?.variables) applyHostStyleVariables(ctx.styles.variables);
  }

  async connect(handlers: {
    onToolInput?: (args: Record<string, unknown> | undefined) => void;
    onToolResult?: (result: {
      text: string;
      isError: boolean;
      structured: Record<string, unknown> | null;
    }) => void;
    onCancelled?: (reason?: string) => void;
  }): Promise<void> {
    this.app.ontoolinput = (params) => {
      handlers.onToolInput?.(params.arguments);
    };
    this.app.ontoolresult = (result) => {
      const structured =
        result.structuredContent && typeof result.structuredContent === 'object'
          ? (result.structuredContent as Record<string, unknown>)
          : null;
      handlers.onToolResult?.({
        text: extractResultText(result),
        isError: Boolean(result.isError),
        structured,
      });
    };
    this.app.ontoolcancelled = (params) => {
      handlers.onCancelled?.(params.reason);
    };
    this.app.onhostcontextchanged = (ctx) => {
      this.applyContext(ctx);
    };

    await this.app.connect();
    this.applyContext(this.app.getHostContext());
  }

  canCallServerTools(): boolean {
    return Boolean(this.app.getHostCapabilities()?.serverTools);
  }

  canUpdateModelContext(): boolean {
    return Boolean(this.app.getHostCapabilities()?.updateModelContext);
  }

  async callTool(name: string, args: Record<string, unknown> = {}): Promise<ToolInvokeResult> {
    try {
      const res = await this.app.callServerTool({ name, arguments: args });
      const text = extractResultText(res);
      const structured =
        res.structuredContent && typeof res.structuredContent === 'object'
          ? (res.structuredContent as Record<string, unknown>)
          : null;
      return {
        ok: !res.isError,
        text,
        structured,
      };
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      return { ok: false, text: msg, structured: null };
    }
  }

  async openFileInAuxPane(pathOrUri: string, line?: number): Promise<void> {
    const baseUri = toFileUri(pathOrUri);
    const uri = line && line > 0 ? `${baseUri}#L${line}` : baseUri;
    try {
      const res = await this.app.request(
        {
          method: 'com.google.antigravity/toggle-aux-pane',
          params: { tabType: 'fileView', uri },
        },
        toggleAuxPaneResultSchema,
      );
      if (res.isError) {
        this.notifyStatus(`Unable to open file in side pane: ${pathOrUri}`, 'err');
      } else {
        this.notifyStatus(`Opened ${pathOrUri}`, 'ok');
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      if (msg.includes('-32601') || msg.toLowerCase().includes('not found')) {
        this.notifyStatus(`Host does not support fileView pane: ${pathOrUri}`, 'info');
      } else {
        this.notifyStatus(`Open file failed: ${msg}`, 'err');
      }
    }
  }

  async attachContextPills(items: ContextPillItem[]): Promise<void> {
    if (!this.canUpdateModelContext()) {
      this.notifyStatus('Context attachment unavailable in this view.', 'info');
      return;
    }
    try {
      await this.app.updateModelContext({
        content: items.map((item) => ({
          type: 'text',
          text: item.text,
          _meta: { 'com.google.antigravity/ui': { label: item.label } },
        })),
      });
      this.notifyStatus(
        items.length > 0
          ? `Attached ${items.length} item(s) to next message`
          : 'Cleared attached context pills',
        'ok',
      );
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.notifyStatus(`Failed to attach context: ${msg}`, 'err');
    }
  }
}

import type { ConnState, HubSettings, InboundFrame, JobFrame, JobResult } from './types';

export interface HubClientOptions {
  onState: (state: ConnState, detail?: string) => void;
  onLog: (kind: string, text: string) => void;
  onJob: (job: JobFrame) => Promise<JobResult>;
  onCancel: (id: string) => void;
  onFatalClose?: (code: number, reason: string) => void;
}

const FATAL_CLOSE_CODES = new Set([4003, 4004]);

/**
 * WebSocket client for the hub's `/run` endpoint.
 *
 * The browser cannot set handshake headers, so `runnerToken` is sent as the
 * first frame; the hub closes the socket if it does not match the pair.
 */
export class HubClient {
  private ws: WebSocket | null = null;
  private retry = 1000;
  private timer: number | null = null;
  private disposed = false;
  private cfg: HubSettings;
  private jobQueue: Promise<void> = Promise.resolve();
  private readonly cancelledIds = new Set<string>();

  private readonly onVisibility = (): void => {
    if (
      typeof document !== 'undefined' &&
      !document.hidden &&
      !this.disposed &&
      !this.connected &&
      this.timer !== null
    ) {
      this.clearTimer();
      this.connect();
    }
  };

  private readonly onOnline = (): void => {
    if (!this.disposed && !this.connected) {
      this.clearTimer();
      this.connect();
    }
  };

  constructor(
    cfg: HubSettings,
    private readonly opts: HubClientOptions,
  ) {
    this.cfg = cfg;
    if (typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', this.onVisibility);
    }
    if (typeof window !== 'undefined') {
      window.addEventListener('online', this.onOnline);
    }
  }

  configure(cfg: HubSettings): void {
    this.cfg = cfg;
  }

  get connected(): boolean {
    return this.ws !== null && this.ws.readyState === 1;
  }

  connect(): void {
    this.teardown(false);
    if (!this.cfg.hubUrl || !this.cfg.pairId || !this.cfg.runnerToken) {
      this.opts.onState('offline', 'not paired');
      return;
    }

    const base = this.cfg.hubUrl.replace(/\/+$/, '').replace(/^http/, 'ws');
    const url = `${base}/run?pair=${encodeURIComponent(this.cfg.pairId)}`;
    this.opts.onState('connecting', url);

    let ws: WebSocket;
    try {
      ws = new WebSocket(url);
    } catch (err) {
      this.opts.onLog('error', `websocket: ${messageOf(err)}`);
      this.scheduleReconnect();
      return;
    }
    this.ws = ws;

    ws.onopen = () => {
      const title =
        typeof document !== 'undefined'
          ? document.title.replace(/\s*\u00b7\s*Jupyter(Lite|Lab).*$/, '')
          : '';
      ws.send(
        JSON.stringify({
          type: 'auth',
          token: this.cfg.runnerToken,
          label: title || 'browser tab',
          profile: 'jupyter',
        }),
      );
    };

    ws.onmessage = event => {
      void this.onMessage(event);
    };

    ws.onclose = event => {
      if (this.ws === ws) {
        this.ws = null;
      }
      if (this.disposed) {
        return;
      }
      if (FATAL_CLOSE_CODES.has(event.code)) {
        this.disposed = true;
        this.opts.onState('offline', `rejected (${event.code}: ${event.reason || 'auth failed'})`);
        this.opts.onLog('error', `connection rejected (${event.code}); re-pair to continue`);
        this.opts.onFatalClose?.(event.code, event.reason || '');
        return;
      }
      this.opts.onState('offline', `disconnected (${event.code})`);
      this.scheduleReconnect();
    };

    ws.onerror = () => {
      // onclose always follows; avoid duplicate logs.
    };
  }

  disconnect(): void {
    this.teardown(true);
    this.opts.onState('offline', 'disconnected by user');
  }

  dispose(): void {
    this.teardown(true);
    if (typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', this.onVisibility);
    }
    if (typeof window !== 'undefined') {
      window.removeEventListener('online', this.onOnline);
    }
  }

  private clearTimer(): void {
    if (this.timer !== null) {
      globalThis.clearTimeout(this.timer);
      this.timer = null;
    }
  }

  private teardown(stayDisposed: boolean): void {
    this.disposed = true;
    this.clearTimer();
    const ws = this.ws;
    this.ws = null;
    if (ws) {
      ws.onopen = null;
      ws.onmessage = null;
      ws.onclose = null;
      ws.onerror = null;
      try {
        ws.close(1000, 'client disconnect');
      } catch {
        // already closed
      }
    }
    this.disposed = stayDisposed;
  }

  private scheduleReconnect(): void {
    if (this.disposed || this.timer !== null) {
      return;
    }
    if (typeof document !== 'undefined' && document.hidden) {
      // Pause noisy reconnect loops while tab is hidden; visibilitychange wakes immediately.
      this.timer = globalThis.setTimeout(() => {
        this.timer = null;
        this.scheduleReconnect();
      }, 30_000) as unknown as number;
      return;
    }
    const baseDelay = this.retry;
    const jitter = Math.round(baseDelay * (0.75 + Math.random() * 0.5));
    this.retry = Math.min(this.retry * 2, 30_000);
    this.opts.onLog('info', `reconnecting in ${Math.max(1, Math.round(jitter / 1000))}s`);
    this.timer = globalThis.setTimeout(() => {
      this.timer = null;
      this.connect();
    }, jitter) as unknown as number;
  }

  private async onMessage(event: MessageEvent): Promise<void> {
    let frame: InboundFrame;
    try {
      frame = JSON.parse(String(event.data)) as InboundFrame;
    } catch {
      return;
    }

    if (frame.type === 'hello') {
      this.retry = 1000;
      this.opts.onState('connected', 'this tab is the runner');
      this.opts.onLog('info', 'authenticated with hub');
      return;
    }

    if (frame.type === 'cancel') {
      this.cancelledIds.add(frame.id);
      if (this.cancelledIds.size > 256) {
        const first = this.cancelledIds.values().next().value;
        if (first) {
          this.cancelledIds.delete(first);
        }
      }
      this.opts.onCancel(frame.id);
      return;
    }

    if (frame.type !== 'job') {
      return;
    }

    // Serialize job execution so concurrent MCP calls never race on the notebook model.
    const next = () => this.runJob(frame);
    this.jobQueue = this.jobQueue.then(next, next);
    await this.jobQueue;
  }

  private async runJob(frame: JobFrame): Promise<void> {
    if (this.cancelledIds.delete(frame.id)) {
      this.opts.onLog('info', `skipped cancelled job ${frame.id.slice(0, 8)}`);
      return;
    }
    const started = performance.now();
    const reason =
      typeof frame.args?._confirmationReason === 'string' && frame.args._confirmationReason
        ? ` — ${frame.args._confirmationReason}`
        : '';
    this.opts.onLog('job', `${frame.kind} (${frame.id.slice(0, 8)})${reason}`);
    try {
      const result = await this.opts.onJob(frame);
      this.send({
        type: 'result',
        id: frame.id,
        ok: result.ok,
        content: result.content,
        structured: result.structured,
        error: result.error,
      });
      const ms = Math.round(performance.now() - started);
      this.opts.onLog(result.ok ? 'ok' : 'error', `${frame.kind} ${ms}ms`);
    } catch (err) {
      const message = messageOf(err);
      this.send({
        type: 'result',
        id: frame.id,
        ok: false,
        content: [{ type: 'text', text: message }],
        error: { code: 'tool_error', message },
      });
      this.opts.onLog('error', `${frame.kind}: ${message}`);
    }
  }

  private send(frame: unknown): void {
    const ws = this.ws;
    if (!ws || ws.readyState !== 1) {
      this.opts.onLog('error', 'result dropped: socket not open');
      return;
    }
    ws.send(JSON.stringify(frame));
  }
}

export function messageOf(err: unknown): string {
  if (err instanceof Error) {
    return err.message;
  }
  return String(err);
}

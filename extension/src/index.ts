import type { JupyterFrontEnd, JupyterFrontEndPlugin } from '@jupyterlab/application';
import { Dialog, ICommandPalette, ISessionContextDialogs, showDialog } from '@jupyterlab/apputils';
import { PageConfig } from '@jupyterlab/coreutils';
import { IDocumentManager } from '@jupyterlab/docmanager';
import { INotebookTracker } from '@jupyterlab/notebook';
import { ISettingRegistry } from '@jupyterlab/settingregistry';
import { IStatusBar } from '@jupyterlab/statusbar';
import { ITranslator } from '@jupyterlab/translation';
import { Widget } from '@lumino/widgets';

import { HubClient, messageOf } from './client';
import { isAllowedHubUrl } from './helpers';
import { HubPanel } from './panel';
import { solveProofOfWork } from './pow';
import { ToolDispatcher } from './tools';
import type { ExecutionMode, HubSettings, JobFrame, JobResult, PairInfo, RotateInfo } from './types';

const PLUGIN_ID = 'jumcp:plugin';
const DEFAULT_HUB = 'https://jumcp.xyz';
const SESSION_CREDS_KEY = 'jumcp:session';

const COMMANDS = [
  'jumcp:open',
  'jumcp:pair',
  'jumcp:connect',
  'jumcp:disconnect',
];

const CONFIRM_KINDS = new Set([
  'cell_run',
  'notebook_run_all',
  'file_write',
  'file_delete',
  'file_move',
]);

/**
 * JupyterLab / JupyterLite runner: registers this tab with the jumcp.xyz hub,
 * then executes notebook/cell/file jobs sent by an MCP client.
 */
const plugin: JupyterFrontEndPlugin<void> = {
  id: PLUGIN_ID,
  description: 'Connect this JupyterLab or JupyterLite tab to jumcp.xyz so chat clients can drive notebooks.',
  autoStart: true,
  requires: [INotebookTracker, IDocumentManager, ITranslator],
  optional: [ISettingRegistry, ICommandPalette, IStatusBar, ISessionContextDialogs],
  activate: async (
    app: JupyterFrontEnd,
    tracker: INotebookTracker,
    docManager: IDocumentManager,
    translator: ITranslator,
    settingRegistry: ISettingRegistry | null,
    palette: ICommandPalette | null,
    statusBar: IStatusBar | null,
    sessionDialogs: ISessionContextDialogs | null,
  ): Promise<void> => {
    if (!settingRegistry) {
      console.warn('jumcp: settings registry unavailable; plugin disabled');
      return;
    }
    const settings = await settingRegistry.load(PLUGIN_ID);
    let cfg = readSettings(settings);

    const isLite =
      Boolean(PageConfig.getOption('litePluginSettings')) ||
      /jupyterlite/i.test(PageConfig.getOption('appName') || '');

    const makeDispatcher = (): ToolDispatcher =>
      new ToolDispatcher(app, tracker, docManager, sessionDialogs ?? null, translator, cfg.maxImageBytes);
    let dispatcher = makeDispatcher();

    let statusWidget: Widget | null = null;
    if (statusBar) {
      statusWidget = new Widget();
      statusWidget.node.className = 'jumcp-statusbar jumcp-offline';
      statusWidget.node.textContent = 'jumcp.xyz offline';
      statusBar.registerStatusItem(PLUGIN_ID, { item: statusWidget, align: 'right', rank: 1 });
    }

    const panel = new HubPanel({
      onPair: () => {
        void pair();
      },
      onDisconnect: () => client.disconnect(),
      onRotate: () => {
        void rotateUrl();
      },
      onUnpair: () => {
        void unpair();
      },
      logLimit: cfg.logLimit,
    });

    const client = new HubClient(cfg, {
      onState: (state, detail) => {
        panel.setState(state, detail);
        if (statusWidget) {
          statusWidget.node.textContent = `jumcp.xyz ${state}`;
          statusWidget.node.className = `jumcp-statusbar jumcp-${state}`;
        }
      },
      onLog: (kind, text) => panel.log(kind, text),
      onJob: async (job: JobFrame): Promise<JobResult> => {
        if (shouldConfirm(cfg.executionMode, isLite, job.kind)) {
          const allowed = await promptUserConfirmation(job, tracker);
          if (!allowed) {
            return {
              ok: false,
              content: [{ type: 'text', text: `User declined ${job.kind} in JupyterLab.` }],
              error: { code: 'user_cancelled', message: `user declined ${job.kind}` },
            };
          }
        }
        return dispatcher.dispatch(job);
      },
      onCancel: () => {
        const kernel = tracker.currentWidget?.sessionContext.session?.kernel;
        if (kernel) {
          void kernel.interrupt().catch(() => undefined);
          panel.log('info', 'interrupt requested for active kernel');
        }
      },
      onFatalClose: () => {
        void persistCreds('', '', '').then(() => {
          const next = readSettings(settings);
          lastKey = keyOf(next);
          apply(next);
          panel.setMcpUrl('');
        });
      },
    });

    app.shell.add(panel, 'right', { rank: 900 });
    panel.setConfig(cfg);

    let updatingSettings = false;
    let lastKey = keyOf(cfg);

    const apply = (next: HubSettings): void => {
      cfg = next;
      dispatcher = makeDispatcher();
      client.configure(cfg);
      panel.setConfig(cfg);
      panel.setMcpUrl(formatMcpUrl(cfg));
    };

    settings.changed.connect(() => {
      if (updatingSettings) {
        return;
      }
      const next = readSettings(settings);
      apply(next);
      const key = keyOf(next);
      if (key !== lastKey) {
        lastKey = key;
        if (next.autoConnect && isAllowedHubUrl(next.hubUrl, next.allowInsecureHub)) {
          client.connect();
        } else {
          client.disconnect();
        }
      }
    });

    async function persistCreds(pairId: string, runnerToken: string, mcpToken: string): Promise<void> {
      updatingSettings = true;
      try {
        if (cfg.ephemeralTokens && typeof sessionStorage !== 'undefined') {
          if (pairId && runnerToken) {
            sessionStorage.setItem(
              SESSION_CREDS_KEY,
              JSON.stringify({ pairId, runnerToken, mcpToken }),
            );
          } else {
            sessionStorage.removeItem(SESSION_CREDS_KEY);
          }
          await settings.set('pairId', '');
          await settings.set('runnerToken', '');
          await settings.set('mcpToken', '');
        } else {
          if (typeof sessionStorage !== 'undefined') {
            sessionStorage.removeItem(SESSION_CREDS_KEY);
          }
          await settings.set('pairId', pairId);
          await settings.set('runnerToken', runnerToken);
          await settings.set('mcpToken', mcpToken);
        }
      } finally {
        updatingSettings = false;
      }
    }

    async function pair(): Promise<void> {
      if (!isAllowedHubUrl(cfg.hubUrl, cfg.allowInsecureHub)) {
        panel.log(
          'error',
          `refusing insecure hub URL ${cfg.hubUrl}; use https:// or enable allowInsecureHub`,
        );
        return;
      }
      panel.setBusy(true);
      try {
        const base = cfg.hubUrl.replace(/\/+$/, '');
        const prevPairId = cfg.pairId;
        const prevRunnerToken = cfg.runnerToken;

        panel.log('info', `pairing with ${base} …`);

        let pow: { nonce: string; solution: string } | undefined;
        const challengeRes = await fetch(`${base}/pair/challenge`, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: '{}',
        });
        if (challengeRes.ok) {
          const challenge = (await challengeRes.json()) as { nonce: string | null; bits: number };
          if (challenge.bits > 0 && challenge.nonce) {
            panel.log('info', `solving proof-of-work (${challenge.bits} bits)…`);
            const startedAt = performance.now();
            const solution = await solveProofOfWork(challenge.nonce, challenge.bits);
            pow = { nonce: challenge.nonce, solution };
            panel.log('info', `proof-of-work solved in ${Math.round(performance.now() - startedAt)}ms`);
          }
        } else if (challengeRes.status === 429) {
          const body = (await challengeRes.json().catch(() => ({}))) as { retry_after?: number };
          throw new Error(`too many pairings; retry in ${body.retry_after ?? 'a while'}s`);
        } else if (challengeRes.status !== 404) {
          throw new Error(`pair challenge failed: HTTP ${challengeRes.status}`);
        }

        const res = await fetch(`${base}/pair`, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ label: `${isLite ? 'JupyterLite' : 'JupyterLab'} ${location.host}`, ...(pow ?? {}) }),
        });
        if (!res.ok) {
          throw new Error(`pair failed: HTTP ${res.status} ${await res.text()}`);
        }
        const info = (await res.json()) as PairInfo;
        await persistCreds(info.pair_id, info.runner_token, info.mcp_token);

        // Revoke previous pair best-effort only AFTER the new pairing succeeds.
        if (prevPairId && prevRunnerToken && prevPairId !== info.pair_id) {
          void fetch(`${base}/pair/revoke`, {
            method: 'POST',
            headers: {
              'content-type': 'application/json',
              authorization: `Bearer ${prevRunnerToken}`,
            },
            body: JSON.stringify({ pair_id: prevPairId }),
          }).catch(() => undefined);
        }

        const next = readSettings(settings);
        lastKey = keyOf(next);
        apply(next);
        panel.setMcpUrl(info.mcp_url);
        panel.log('info', `paired as ${info.pair_id}`);
        client.connect();
      } catch (err) {
        panel.log('error', messageOf(err));
      } finally {
        panel.setBusy(false);
      }
    }

    async function rotateUrl(): Promise<void> {
      if (!cfg.pairId || !cfg.runnerToken) {
        return;
      }
      if (!isAllowedHubUrl(cfg.hubUrl, cfg.allowInsecureHub)) {
        panel.log(
          'error',
          `refusing insecure hub URL ${cfg.hubUrl}; use https:// or enable allowInsecureHub`,
        );
        return;
      }
      try {
        const base = cfg.hubUrl.replace(/\/+$/, '');
        const res = await fetch(`${base}/pair/rotate`, {
          method: 'POST',
          headers: {
            'content-type': 'application/json',
            authorization: `Bearer ${cfg.runnerToken}`,
          },
          body: JSON.stringify({ pair_id: cfg.pairId }),
        });
        if (!res.ok) {
          throw new Error(`rotate failed: HTTP ${res.status}`);
        }
        const info = (await res.json()) as RotateInfo;
        await persistCreds(cfg.pairId, cfg.runnerToken, info.mcp_token);
        const next = readSettings(settings);
        lastKey = keyOf(next);
        apply(next);
        panel.setMcpUrl(info.mcp_url);
        panel.log('info', 'MCP URL rotated; previous URL is now invalid');
      } catch (err) {
        panel.log('error', messageOf(err));
      }
    }

    async function unpair(): Promise<void> {
      const prevPair = cfg.pairId;
      const prevToken = cfg.runnerToken;
      client.disconnect();
      if (prevPair && prevToken && isAllowedHubUrl(cfg.hubUrl, cfg.allowInsecureHub)) {
        const base = cfg.hubUrl.replace(/\/+$/, '');
        await fetch(`${base}/pair/revoke`, {
          method: 'POST',
          headers: {
            'content-type': 'application/json',
            authorization: `Bearer ${prevToken}`,
          },
          body: JSON.stringify({ pair_id: prevPair }),
        }).catch(() => undefined);
      }
      await persistCreds('', '', '');
      const next = readSettings(settings);
      lastKey = keyOf(next);
      apply(next);
      panel.setState('offline', 'unpaired');
      panel.log('info', `unpaired ${prevPair || ''}`.trim());
    }

    app.commands.addCommand('jumcp:open', {
      label: 'jumcp.xyz: Open panel',
      execute: () => {
        app.shell.activateById(panel.id);
      },
    });
    app.commands.addCommand('jumcp:pair', {
      label: 'jumcp.xyz: Pair this tab',
      execute: () => pair(),
    });
    app.commands.addCommand('jumcp:connect', {
      label: 'jumcp.xyz: Reconnect',
      execute: () => {
        if (!isAllowedHubUrl(cfg.hubUrl, cfg.allowInsecureHub)) {
          panel.log('error', `refusing insecure hub URL ${cfg.hubUrl}`);
          return;
        }
        client.connect();
      },
    });
    app.commands.addCommand('jumcp:disconnect', {
      label: 'jumcp.xyz: Disconnect',
      execute: () => client.disconnect(),
    });

    if (palette) {
      for (const command of COMMANDS) {
        palette.addItem({ command, category: 'jumcp.xyz' });
      }
    }

    if (cfg.pairId && cfg.runnerToken) {
      panel.setMcpUrl(formatMcpUrl(cfg));
      if (cfg.autoConnect) {
        if (isAllowedHubUrl(cfg.hubUrl, cfg.allowInsecureHub)) {
          client.connect();
        } else {
          panel.setState('offline', 'blocked insecure http:// hubUrl');
          panel.log('error', `refusing insecure hub URL ${cfg.hubUrl}`);
        }
      }
    } else {
      panel.setState('offline', 'not paired');
    }

    void app.restored.then(() => {
      app.shell.activateById(panel.id);
    });
  },
};

function shouldConfirm(mode: ExecutionMode, isLite: boolean, kind: string): boolean {
  if (!CONFIRM_KINDS.has(kind)) {
    return false;
  }
  if (mode === 'confirm') {
    return true;
  }
  if (mode === 'auto') {
    return false;
  }
  // auto-lite: automatic in browser-sandboxed JupyterLite, prompt on native JupyterLab
  return !isLite;
}

async function promptUserConfirmation(
  job: JobFrame,
  tracker: INotebookTracker,
): Promise<boolean> {
  const reason =
    typeof job.args?._confirmationReason === 'string' && job.args._confirmationReason
      ? job.args._confirmationReason
      : '';

  let preview = JSON.stringify(
    Object.fromEntries(Object.entries(job.args ?? {}).filter(([k]) => k !== '_confirmationReason')),
    null,
    2,
  );
  if (job.kind === 'cell_run' && typeof job.args?.cell_id === 'string') {
    const cellId = job.args.cell_id;
    let foundSource: string | null = null;
    tracker.forEach(nb => {
      if (foundSource !== null) {
        return;
      }
      const model = nb.content.model;
      if (!model) {
        return;
      }
      for (let i = 0; i < model.cells.length; i++) {
        const c = model.cells.get(i);
        if (c.id === cellId) {
          foundSource = c.sharedModel.getSource();
          break;
        }
      }
    });
    if (foundSource !== null) {
      preview = `# cell ${cellId}\n${foundSource}`;
    }
  } else if (job.kind === 'notebook_run_all') {
    const nb = tracker.currentWidget;
    const count = nb?.content.model?.cells.length ?? 0;
    const path = typeof job.args?.path === 'string' && job.args.path ? job.args.path : nb?.context.path || '(active notebook)';
    preview = `Run all ${count} cells in ${path}`;
  }
  const summary = preview.slice(0, 1200);

  const body = document.createElement('div');
  const p = document.createElement('p');
  p.textContent = reason
    ? `Allow remote MCP call "${job.kind}"? (${reason})`
    : `Allow remote MCP call "${job.kind}"?`;
  const pre = document.createElement('pre');
  pre.style.maxHeight = '220px';
  pre.style.overflow = 'auto';
  pre.textContent = summary;
  body.append(p, pre);

  const res = await showDialog({
    title: 'jumcp.xyz — Confirm Execution',
    body: new Widget({ node: body }),
    buttons: [Dialog.cancelButton({ label: 'Deny' }), Dialog.okButton({ label: 'Allow' })],
  });
  return res.button.accept;
}

function readSettings(settings: ISettingRegistry.ISettings): HubSettings {
  const get = (key: string): unknown => settings.get(key)?.composite;
  const str = (key: string, fallback = ''): string => {
    const value = get(key);
    return typeof value === 'string' ? value : fallback;
  };
  const num = (key: string, fallback: number): number => {
    const value = get(key);
    return typeof value === 'number' && Number.isFinite(value) ? value : fallback;
  };
  const bool = (key: string, fallback: boolean): boolean => {
    const value = get(key);
    return typeof value === 'boolean' ? value : fallback;
  };

  const hubUser = settings.get('hubUrl')?.user;
  const hubUrl =
    typeof hubUser === 'string' && hubUser
      ? hubUser
      : PageConfig.getOption('jumcpUrl') ||
        PageConfig.getOption('jupyChatUrl') ||
        PageConfig.getOption('mcpHubUrl') ||
        DEFAULT_HUB;

  const rawMode = str('executionMode', 'auto-lite');
  const executionMode: ExecutionMode =
    rawMode === 'confirm' || rawMode === 'auto' || rawMode === 'auto-lite'
      ? rawMode
      : 'auto-lite';

  const ephemeralTokens = bool('ephemeralTokens', false);
  let pairId = str('pairId');
  let runnerToken = str('runnerToken');
  let mcpToken = str('mcpToken');

  if (ephemeralTokens && typeof sessionStorage !== 'undefined') {
    try {
      const raw = sessionStorage.getItem(SESSION_CREDS_KEY);
      if (raw) {
        const parsed = JSON.parse(raw) as {
          pairId?: string;
          runnerToken?: string;
          mcpToken?: string;
        };
        pairId = parsed.pairId ?? '';
        runnerToken = parsed.runnerToken ?? '';
        mcpToken = parsed.mcpToken ?? '';
      } else {
        pairId = '';
        runnerToken = '';
        mcpToken = '';
      }
    } catch {
      pairId = '';
      runnerToken = '';
      mcpToken = '';
    }
  }

  return {
    hubUrl: hubUrl.replace(/\/+$/, ''),
    pairId,
    runnerToken,
    mcpToken,
    autoConnect: bool('autoConnect', true),
    executionMode,
    ephemeralTokens,
    allowInsecureHub: bool('allowInsecureHub', false),
    logLimit: Math.max(20, Math.min(2000, num('logLimit', 200))),
    maxImageBytes: Math.max(10_000, Math.min(2_000_000, num('maxImageBytes', 200_000))),
  };
}

function formatMcpUrl(cfg: HubSettings): string {
  if (!cfg.pairId || !cfg.mcpToken) {
    return '';
  }
  return `${cfg.hubUrl.replace(/\/+$/, '')}/mcp/${cfg.pairId}/${cfg.mcpToken}`;
}

function keyOf(cfg: HubSettings): string {
  return `${cfg.hubUrl}|${cfg.pairId}|${cfg.runnerToken}|${cfg.allowInsecureHub}`;
}

export default plugin;

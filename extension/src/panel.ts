import { Widget } from '@lumino/widgets';
import type { ConnState, HubSettings } from './types';

export interface HubPanelOptions {
  onPair: () => void;
  onDisconnect: () => void;
  onRotate: () => void;
  onUnpair: () => void;
  logLimit: number;
}

/**
 * Right-side panel: connection state, masked MCP URL to paste into a chat client,
 * pairing/rotation/revoke controls and an activity log.
 */
export class HubPanel extends Widget {
  private readonly _dot: HTMLElement;
  private readonly _state: HTMLElement;
  private readonly _detail: HTMLElement;
  private readonly _mcp: HTMLInputElement;
  private readonly _log: HTMLElement;
  private readonly _pairButton: HTMLButtonElement;
  private readonly _disconnectButton: HTMLButtonElement;
  private readonly _rotateButton: HTMLButtonElement;
  private readonly _unpairButton: HTMLButtonElement;
  private readonly _revealButton: HTMLButtonElement;
  private readonly _copyButton: HTMLButtonElement;
  private _revealed = false;

  constructor(private readonly opts: HubPanelOptions) {
    super();
    this.id = 'jupy-chat';
    this.title.label = 'jupy.chat';
    this.title.closable = true;
    this.addClass('jupy-chat-panel');

    this._dot = document.createElement('span');
    this._dot.className = 'jupy-chat-dot jupy-chat-offline';

    this._state = document.createElement('span');
    this._state.className = 'jupy-chat-state';
    this._state.textContent = 'offline';

    const status = document.createElement('div');
    status.className = 'jupy-chat-row jupy-chat-status-row';
    status.append(this._dot, this._state);

    this._detail = document.createElement('div');
    this._detail.className = 'jupy-chat-detail';
    this._detail.textContent = 'Not paired yet.';

    this._pairButton = document.createElement('button');
    this._pairButton.className = 'jp-mod-accept jupy-chat-button';
    this._pairButton.textContent = 'Pair this tab';
    this._pairButton.onclick = () => this.opts.onPair();

    this._disconnectButton = document.createElement('button');
    this._disconnectButton.className = 'jp-mod-reject jupy-chat-button';
    this._disconnectButton.textContent = 'Disconnect';
    this._disconnectButton.onclick = () => this.opts.onDisconnect();

    this._rotateButton = document.createElement('button');
    this._rotateButton.className = 'jupy-chat-button';
    this._rotateButton.textContent = 'Rotate URL';
    this._rotateButton.onclick = () => this.opts.onRotate();

    this._unpairButton = document.createElement('button');
    this._unpairButton.className = 'jupy-chat-button';
    this._unpairButton.textContent = 'Unpair';
    this._unpairButton.onclick = () => this.opts.onUnpair();

    this._copyButton = document.createElement('button');
    this._copyButton.className = 'jupy-chat-button';
    this._copyButton.textContent = 'Copy';
    this._copyButton.onclick = () => {
      if (this._mcp.value) {
        void navigator.clipboard?.writeText(this._mcp.value);
        this.log('info', 'MCP URL copied');
      }
    };

    this._revealButton = document.createElement('button');
    this._revealButton.className = 'jupy-chat-button';
    this._revealButton.textContent = 'Show';
    this._revealButton.onclick = () => {
      this._revealed = !this._revealed;
      this._mcp.type = this._revealed ? 'text' : 'password';
      this._revealButton.textContent = this._revealed ? 'Hide' : 'Show';
    };

    const buttons = document.createElement('div');
    buttons.className = 'jupy-chat-row';
    buttons.append(this._pairButton, this._disconnectButton, this._rotateButton, this._unpairButton);

    const label = document.createElement('div');
    label.className = 'jupy-chat-label';
    label.textContent = 'MCP server URL (secret)';

    this._mcp = document.createElement('input');
    this._mcp.className = 'jupy-chat-mcpurl';
    this._mcp.type = 'password';
    this._mcp.readOnly = true;
    this._mcp.placeholder = 'Pair this tab, then copy URL into ChatGPT / Claude / Gemini';
    this._mcp.onclick = () => this._mcp.select();

    const urlRow = document.createElement('div');
    urlRow.className = 'jupy-chat-row';
    urlRow.append(this._mcp, this._revealButton, this._copyButton);

    const hint = document.createElement('div');
    hint.className = 'jupy-chat-hint';
    const text1 = document.createTextNode(
      'Add this URL as a custom MCP connector. Keep this tab open: it is the compute. ' +
        'Treat the URL as a password; ',
    );
    const em = document.createElement('em');
    em.textContent = 'Rotate URL';
    const text2 = document.createTextNode(' invalidates leaked links and ');
    const em2 = document.createElement('em');
    em2.textContent = 'Unpair';
    const text3 = document.createTextNode(' revokes this tab.');
    hint.append(text1, em, text2, em2, text3);

    const logLabel = document.createElement('div');
    logLabel.className = 'jupy-chat-label';
    logLabel.textContent = 'Activity';

    this._log = document.createElement('div');
    this._log.className = 'jupy-chat-log';

    const node = document.createElement('div');
    node.className = 'jupy-chat-body';
    node.append(status, this._detail, buttons, label, urlRow, hint, logLabel, this._log);
    this.node.appendChild(node);
  }

  setState(state: ConnState, detail?: string): void {
    this._dot.className = `jupy-chat-dot jupy-chat-${state}`;
    this._state.textContent = state;
    if (detail) {
      this._detail.textContent = detail;
    }
  }

  setConfig(cfg: HubSettings): void {
    const hasPair = Boolean(cfg.pairId && cfg.runnerToken);
    this._rotateButton.disabled = !hasPair;
    this._unpairButton.disabled = !hasPair;
    if (cfg.pairId) {
      this._detail.textContent = `pair ${cfg.pairId}`;
    } else {
      this._detail.textContent = 'Not paired yet.';
    }
  }

  setMcpUrl(url: string): void {
    this._mcp.value = url;
    if (url) {
      this._detail.textContent = 'Ready. Copy the MCP URL into your chat client.';
    }
  }

  log(kind: string, text: string): void {
    const entry = document.createElement('div');
    entry.className = `jupy-chat-entry jupy-chat-${kind}`;
    const time = new Date().toLocaleTimeString();
    entry.textContent = `${time}  ${text}`;
    this._log.prepend(entry);
    while (this._log.childElementCount > this.opts.logLimit) {
      this._log.lastElementChild?.remove();
    }
  }

  setBusy(busy: boolean): void {
    this._pairButton.disabled = busy;
    this._disconnectButton.disabled = busy;
    this._pairButton.textContent = busy ? 'Pairing…' : 'Pair this tab';
  }
}

const test = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');

const { sha256Bytes, leadingZeroBits, solveProofOfWork } = require('../dist-test/pow.js');
const {
  isAllowedHubUrl,
  sanitizePathSegment,
  validateWorkspacePath,
  applyReplaceEdits,
  applyLinesEdit,
  parseNpyHead,
  fmtRange,
} = require('../dist-test/helpers.js');
const { sanitizeOutputs } = require('../dist-test/output.js');
const { HubClient } = require('../dist-test/client.js');

test('pure-JS SHA-256 matches Node crypto and solveProofOfWork meets target bits', async () => {
  const sample = Buffer.from('jumcp-pow-test-vector');
  const expected = new Uint8Array(crypto.createHash('sha256').update(sample).digest());
  const actual = sha256Bytes(new Uint8Array(sample));
  assert.deepEqual(actual, expected);

  const nonce = 'abcdef0123456789';
  const bits = 10;
  const sol = await solveProofOfWork(nonce, bits);
  const check = sha256Bytes(new TextEncoder().encode(nonce + sol));
  assert.ok(leadingZeroBits(check) >= bits);
});

test('isAllowedHubUrl enforces https except loopback or allowInsecure', () => {
  assert.equal(isAllowedHubUrl('https://jumcp.xyz', false), true);
  assert.equal(isAllowedHubUrl('http://localhost:8787', false), true);
  assert.equal(isAllowedHubUrl('http://127.0.0.1:8787', false), true);
  assert.equal(isAllowedHubUrl('http://[::1]:8787', false), true);
  assert.equal(isAllowedHubUrl('http://evil.example.com', false), false);
  assert.equal(isAllowedHubUrl('http://lan-box.local:8787', true), true);
  assert.equal(isAllowedHubUrl('ftp://jumcp.xyz', true), false);
});

test('path sanitization and workspace path validation block traversal and root wipe', () => {
  assert.equal(sanitizePathSegment('../../etc/passwd'), '______etc_passwd');
  assert.equal(sanitizePathSegment('cell-123_abc'), 'cell-123_abc');
  assert.equal(sanitizePathSegment('***', 'fallback'), '___');

  assert.equal(validateWorkspacePath('notes/todo.md'), 'notes/todo.md');
  assert.equal(validateWorkspacePath('./notes/./todo.md'), 'notes/todo.md');
  assert.equal(validateWorkspacePath('', { allowRoot: true }), '');
  assert.equal(validateWorkspacePath('./.', { allowRoot: true }), '');
  assert.throws(() => validateWorkspacePath('.', { allowRoot: false }));
  assert.throws(() => validateWorkspacePath('./.', { allowRoot: false }));
  assert.throws(() => validateWorkspacePath('.//', { allowRoot: false }));
  assert.throws(() => validateWorkspacePath('/', { allowRoot: false }));
  assert.throws(() => validateWorkspacePath('../secret.txt', { allowRoot: false }));
  assert.throws(() => validateWorkspacePath('/etc/passwd', { allowRoot: false }));
});

test('applyLinesEdit supports end_line=0 insert before line 1 and applyReplaceEdits patches', () => {
  const inserted = applyLinesEdit('a\nb\nc', 'ZERO', 1, 0);
  assert.deepEqual(inserted, { text: 'ZERO\na\nb\nc', start: 1, end: 0 });

  const replaced = applyReplaceEdits('foo bar foo', [
    { old_text: 'foo', new_text: 'baz', replace_all: true },
  ]);
  assert.deepEqual(replaced, { text: 'baz bar baz' });

  const failed = applyReplaceEdits('hello', [{ old_text: 'missing', new_text: 'x' }]);
  assert.equal(failed.errorCode, 'patch_failed');
});

test('parseNpyHead, fmtRange, and sanitizeOutputs work on edge cases', () => {
  // Minimal v1.0 NPY header
  const dict = "{'descr': '<f8', 'fortran_order': False, 'shape': (10, 20), }";
  const headerLen = dict.length;
  const buf = Buffer.alloc(10 + headerLen);
  buf[0] = 0x93;
  buf.write('NUMPY', 1, 'ascii');
  buf[6] = 1;
  buf[7] = 0;
  buf.writeUInt16LE(headerLen, 8);
  buf.write(dict, 10, 'ascii');
  const parsed = parseNpyHead(buf.toString('latin1'));
  assert.deepEqual(parsed, {
    dtype: '<f8',
    shape: [10, 20],
    fortran_order: false,
    header_bytes: headerLen,
  });

  assert.equal(fmtRange([0, 1.5]), '0.000..1.500');
  assert.equal(fmtRange([1e-5, 2500]), '1.00e-5..2.50e+3');

  const san = sanitizeOutputs([{ data: { 'image/png': 'AAAA', 'text/plain': 'hi' } }]);
  assert.equal(san[0].data['image/png'].omitted, true);
  assert.equal(san[0].data['text/plain'], 'hi');
});

test('HubClient authenticates with runnerToken, serializes jobs, formats JobError, and stops on 4004', async () => {
  const sent = [];
  const states = [];
  let fatalCalled = null;
  let lastSocket = null;

  class MockWebSocket {
    constructor(url) {
      this.url = url;
      this.readyState = 0;
      lastSocket = this;
      queueMicrotask(() => {
        this.readyState = 1;
        this.onopen?.();
      });
    }
    send(data) {
      sent.push(JSON.parse(data));
    }
    close(code, reason) {
      this.readyState = 3;
      this.onclose?.({ code: code ?? 1000, reason: reason ?? '' });
    }
  }
  globalThis.WebSocket = MockWebSocket;

  const activeOrder = [];
  const client = new HubClient(
    {
      hubUrl: 'https://jumcp.xyz',
      pairId: 's1_abc',
      runnerToken: 'runner_tok_0123456789abcdef',
      mcpToken: 'mcp_tok_0123456789abcdef',
      autoConnect: true,
      executionMode: 'auto-lite',
      ephemeralTokens: false,
      allowInsecureHub: false,
      logLimit: 50,
      maxImageBytes: 200000,
    },
    {
      onState: (s, d) => states.push([s, d]),
      onLog: () => {},
      onCancel: () => {},
      onFatalClose: (code, reason) => {
        fatalCalled = [code, reason];
      },
      onJob: async job => {
        activeOrder.push(`start:${job.id}`);
        if (job.kind === 'boom') {
          throw new Error('kaboom');
        }
        await new Promise(r => setTimeout(r, 20));
        activeOrder.push(`end:${job.id}`);
        return { ok: true, content: [{ type: 'text', text: job.id }] };
      },
    },
  );

  client.connect();
  await new Promise(r => setTimeout(r, 10));

  assert.equal(lastSocket.url, 'wss://jumcp.xyz/run?pair=s1_abc');
  assert.equal(sent[0].type, 'auth');
  assert.equal(sent[0].token, 'runner_tok_0123456789abcdef');
  assert.equal(sent[0].profile, 'jupyter');

  lastSocket.onmessage({ data: JSON.stringify({ type: 'hello', pair: true, pair_id: 's1_abc' }) });

  // Fire two jobs back-to-back without awaiting; jobQueue must serialize them
  lastSocket.onmessage({
    data: JSON.stringify({ type: 'job', id: 'j1', kind: 'ok_job', args: {} }),
  });
  lastSocket.onmessage({
    data: JSON.stringify({ type: 'job', id: 'j2', kind: 'boom', args: {} }),
  });
  await new Promise(r => setTimeout(r, 60));

  assert.deepEqual(activeOrder, ['start:j1', 'end:j1', 'start:j2']);
  const errResult = sent.find(f => f.type === 'result' && f.id === 'j2');
  assert.equal(errResult.ok, false);
  assert.deepEqual(errResult.error, { code: 'tool_error', message: 'kaboom' });

  // Fatal close 4004 triggers onFatalClose and stops reconnect
  lastSocket.close(4004, 'pair revoked');
  assert.deepEqual(fatalCalled, [4004, 'pair revoked']);
  client.disconnect();
  assert.equal(states[states.length - 1][0], 'offline');
});

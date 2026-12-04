export function isAllowedHubUrl(rawUrl: string, allowInsecure: boolean): boolean {
  let parsed: URL;
  try {
    parsed = new URL(rawUrl);
  } catch {
    return false;
  }
  if (parsed.protocol === 'https:') {
    return true;
  }
  if (parsed.protocol !== 'http:') {
    return false;
  }
  if (allowInsecure) {
    return true;
  }
  const host = parsed.hostname.toLowerCase();
  return host === 'localhost' || host === '127.0.0.1' || host === '[::1]' || host === '::1';
}

export function sanitizePathSegment(raw: string, fallback = 'item'): string {
  const cleaned = raw.replace(/[^a-zA-Z0-9_-]/g, '_').slice(0, 80);
  return cleaned || fallback;
}

export function validateWorkspacePath(
  rawPath: unknown,
  opts: { allowRoot: boolean } = { allowRoot: false },
): string {
  const p = String(rawPath ?? '').trim();
  if (!p || p === '.' || p === './' || p === '/') {
    if (opts.allowRoot) {
      return '';
    }
    throw new Error('path must refer to a file or subdirectory inside the workspace');
  }
  if (p.startsWith('/') || p.startsWith('\\')) {
    throw new Error('absolute paths are not allowed');
  }
  const parts = p.split(/[\\/]+/).filter(seg => Boolean(seg) && seg !== '.');
  if (parts.length === 0) {
    if (opts.allowRoot) {
      return '';
    }
    throw new Error('path must refer to a file or subdirectory inside the workspace');
  }
  for (const part of parts) {
    if (part === '..') {
      throw new Error('path traversal (..) is not allowed');
    }
  }
  return parts.join('/');
}

export interface ReplaceEdit {
  old_text: string;
  new_text: string;
  replace_all?: boolean;
}

export function applyReplaceEdits(
  initial: string,
  edits: ReplaceEdit[],
): { text: string } | { errorCode: string; message: string } {
  let text = initial;
  for (let i = 0; i < edits.length; i++) {
    const edit = edits[i];
    const oldText = String(edit.old_text ?? '');
    const newText = String(edit.new_text ?? '');
    if (!oldText) {
      return { errorCode: 'invalid_argument', message: `edit ${i}: old_text is empty` };
    }
    const at = text.indexOf(oldText);
    if (at < 0) {
      return { errorCode: 'patch_failed', message: `edit ${i}: old_text not found` };
    }
    text =
      edit.replace_all === true
        ? text.split(oldText).join(newText)
        : text.slice(0, at) + newText + text.slice(at + oldText.length);
  }
  return { text };
}

export function applyLinesEdit(
  initial: string,
  payload: string,
  rawStart: unknown,
  rawEnd: unknown,
): { text: string; start: number; end: number } | { errorCode: string; message: string } {
  const lines = initial.split('\n');
  const startNum = Number(rawStart ?? 1);
  const start = Number.isFinite(startNum) ? Math.max(1, Math.floor(startNum)) : 1;

  const endNum = rawEnd === undefined || rawEnd === null ? start : Number(rawEnd);
  const end = Number.isFinite(endNum) ? Math.max(start - 1, Math.floor(endNum)) : start;

  if (start > lines.length + 1) {
    return {
      errorCode: 'invalid_argument',
      message: `start_line ${start} is past the end (${lines.length} lines)`,
    };
  }
  lines.splice(start - 1, Math.max(0, end - start + 1), ...payload.split('\n'));
  return { text: lines.join('\n'), start, end };
}

export function parseNpyHead(head: string): Record<string, unknown> | null {
  try {
    if (head.charCodeAt(0) !== 0x93 || head.slice(1, 6) !== 'NUMPY') {
      return null;
    }
    const major = head.charCodeAt(6);
    let offset = 8;
    let len = 0;
    if (major === 1) {
      len = head.charCodeAt(8) | (head.charCodeAt(9) << 8);
      offset = 10;
    } else {
      len =
        head.charCodeAt(8) |
        (head.charCodeAt(9) << 8) |
        (head.charCodeAt(10) << 16) |
        (head.charCodeAt(11) << 24);
      offset = 12;
    }
    const header = head.slice(offset, offset + len);
    const dtype = /'descr':\s*'([^']+)'/.exec(header)?.[1] ?? null;
    const fortran = /'fortran_order':\s*(True|False)/.exec(header)?.[1] === 'True';
    const shapeRaw = /'shape':\s*\(([^)]*)\)/.exec(header)?.[1] ?? '';
    const shape = shapeRaw
      .split(',')
      .map(part => part.trim())
      .filter(Boolean)
      .map(Number);
    return { dtype, shape, fortran_order: fortran, header_bytes: len };
  } catch {
    return null;
  }
}

export function fmtRange(range: unknown): string {
  if (!Array.isArray(range) || range.length !== 2) {
    return '?';
  }
  const [a, b] = range as [number, number];
  const f = (n: number) =>
    n === 0
      ? '0.000'
      : Math.abs(n) >= 1000 || Math.abs(n) < 0.01
        ? n.toExponential(2)
        : n.toFixed(3);
  return `${f(a)}..${f(b)}`;
}

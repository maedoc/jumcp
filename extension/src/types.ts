export interface TextContent {
  type: 'text';
  text: string;
}

export interface ImageContent {
  type: 'image';
  data: string;
  mimeType: string;
}

export type Content = TextContent | ImageContent;

export interface JobError {
  code: string;
  message: string;
  hint?: string;
}

export interface JobResult {
  ok: boolean;
  content: Content[];
  structured?: Record<string, unknown>;
  error?: JobError;
}

export interface JobFrame {
  type: 'job';
  id: string;
  kind: string;
  args: Record<string, unknown>;
}

export interface CancelFrame {
  type: 'cancel';
  id: string;
}

export type InboundFrame = JobFrame | CancelFrame | { type: 'hello'; pair?: boolean; pair_id?: string };

export type ExecutionMode = 'auto-lite' | 'confirm' | 'auto';

export interface HubSettings {
  hubUrl: string;
  pairId: string;
  runnerToken: string;
  mcpToken: string;
  autoConnect: boolean;
  executionMode: ExecutionMode;
  ephemeralTokens: boolean;
  allowInsecureHub: boolean;
  logLimit: number;
  maxImageBytes: number;
}

export type ConnState = 'offline' | 'connecting' | 'connected';

export interface PairInfo {
  pair_id: string;
  runner_token: string;
  mcp_token: string;
  mcp_url: string;
  mcp_url_bearer?: string;
  runner_ws?: string;
}

export interface RotateInfo {
  mcp_token: string;
  mcp_url: string;
  mcp_url_bearer?: string;
}

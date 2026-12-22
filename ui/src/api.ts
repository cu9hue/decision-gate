import type {
  InboxResponse,
  PreferencePolarity,
  PreferenceScope,
  PreferenceStrength,
  RadarResponse,
  RuleProposal,
  StatusResponse,
  StreamEvent,
  TasteResponse,
} from './types';

export interface ConnectionConfig {
  baseUrl: string;
  token: string;
}

export class ApiError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

export class DgateClient {
  private readonly baseUrl: string;
  private readonly token: string;
  private readonly onAuthError?: (status: number, detail: string) => void;

  constructor(
    config: ConnectionConfig,
    hooks?: { onAuthError?: (status: number, detail: string) => void },
  ) {
    this.baseUrl = config.baseUrl.replace(/\/+$/, '');
    this.token = config.token.trim();
    this.onAuthError = hooks?.onAuthError;
  }

  private url(path: string): string {
    return `${this.baseUrl}${path}`;
  }

  private async request<T>(
    path: string,
    init?: RequestInit,
  ): Promise<T> {
    const res = await fetch(this.url(path), {
      ...init,
      headers: {
        Authorization: `Bearer ${this.token}`,
        ...(init?.body ? { 'Content-Type': 'application/json' } : {}),
        ...(init?.headers ?? {}),
      },
    });
    if (!res.ok) {
      let detail = res.statusText;
      try {
        const body = (await res.json()) as { error?: string };
        if (body.error) detail = body.error;
      } catch {
        // Ignore JSON parse failure
      }
      if (res.status === 401 || res.status === 403) {
        this.onAuthError?.(res.status, detail);
      }
      throw new ApiError(res.status, detail);
    }
    return (await res.json()) as T;
  }

  getStatus(signal?: AbortSignal): Promise<StatusResponse> {
    return this.request<StatusResponse>('/v1/status', { signal });
  }

  getInbox(project?: string, signal?: AbortSignal): Promise<InboxResponse> {
    const qs = project ? `?project=${encodeURIComponent(project)}` : '';
    return this.request<InboxResponse>(`/v1/inbox${qs}`, { signal });
  }

  getRadar(signal?: AbortSignal): Promise<RadarResponse> {
    return this.request<RadarResponse>('/v1/radar', { signal });
  }

  getTaste(project?: string, signal?: AbortSignal): Promise<TasteResponse> {
    const qs = project ? `?project=${encodeURIComponent(project)}` : '';
    return this.request<TasteResponse>(`/v1/taste${qs}`, { signal });
  }

  resolveDecision(
    id: string,
    payload: { version: number; choice?: string; reply_text: string },
  ) {
    return this.request<{ decision: unknown; proposals: RuleProposal[] }>(
      `/v1/decisions/${encodeURIComponent(id)}/resolve`,
      { method: 'POST', body: JSON.stringify(payload) },
    );
  }

  overrideDecision(
    id: string,
    payload: { version: number; instruction: string; halt_agent?: boolean },
  ) {
    return this.request<{ decision: unknown; proposals: RuleProposal[] }>(
      `/v1/decisions/${encodeURIComponent(id)}/override`,
      { method: 'POST', body: JSON.stringify(payload) },
    );
  }

  decideApoApproval(id: string, approve: boolean, payload: Record<string, unknown> = {}) {
    return this.request<unknown>(`/v1/apo/approvals/${encodeURIComponent(id)}/decide`, {
      method: 'POST',
      body: JSON.stringify({ approve, payload }),
    });
  }

  resolveBloomTag(tagId: number, payload?: { issue_key?: string; note?: string }) {
    return this.request<unknown>(`/v1/bloom/tags/${tagId}/resolve`, {
      method: 'POST',
      body: JSON.stringify(payload ?? {}),
    });
  }

  haltAgent(scope: string, reason: string) {
    return this.request<unknown>('/v1/radar/halt', {
      method: 'POST',
      body: JSON.stringify({ scope, reason }),
    });
  }

  resumeAgent(scope: string) {
    return this.request<unknown>('/v1/radar/resume', {
      method: 'POST',
      body: JSON.stringify({ scope }),
    });
  }

  approveProposal(
    id: string,
    overrides?: { scope?: PreferenceScope; target_kind?: string },
  ): Promise<RuleProposal> {
    return this.request<RuleProposal>(`/v1/proposals/${encodeURIComponent(id)}/approve`, {
      method: 'POST',
      body: JSON.stringify(overrides ?? {}),
    });
  }

  dismissProposal(id: string): Promise<RuleProposal> {
    return this.request<RuleProposal>(`/v1/proposals/${encodeURIComponent(id)}/dismiss`, {
      method: 'POST',
    });
  }

  supersedeTaste(
    id: string,
    payload: {
      polarity: PreferencePolarity;
      strength?: PreferenceStrength;
      rule_summary?: string;
      quote?: string;
    },
  ) {
    return this.request<unknown>(`/v1/taste/${encodeURIComponent(id)}/supersede`, {
      method: 'POST',
      body: JSON.stringify(payload),
    });
  }

  restoreTaste(id: string) {
    return this.request<unknown>(`/v1/taste/${encodeURIComponent(id)}/restore`, {
      method: 'POST',
    });
  }

  /**
   * Header-authenticated SSE subscriber (bearer token never placed in query string).
   */
  subscribeEvents(
    initialSeq: number,
    handlers: {
      onEvent: (ev: StreamEvent) => void;
      onStateChange: (state: 'connecting' | 'live' | 'reconnecting' | 'error') => void;
    },
  ): () => void {
    let closed = false;
    let lastSeq = initialSeq;
    let attempt = 0;
    let controller: AbortController | null = null;
    let retryTimer: ReturnType<typeof setTimeout> | null = null;

    const connect = async () => {
      if (closed) return;
      controller = new AbortController();
      handlers.onStateChange(attempt === 0 ? 'connecting' : 'reconnecting');

      try {
        const res = await fetch(this.url('/v1/events'), {
          method: 'GET',
          headers: {
            Authorization: `Bearer ${this.token}`,
            Accept: 'text/event-stream',
            ...(lastSeq > 0 ? { 'Last-Event-ID': String(lastSeq) } : {}),
          },
          signal: controller.signal,
        });

        if (res.status === 401 || res.status === 403) {
          this.onAuthError?.(res.status, 'Session unauthorized');
          handlers.onStateChange('error');
          return;
        }
        if (!res.ok || !res.body) {
          throw new Error(`SSE HTTP ${res.status}`);
        }

        attempt = 0;
        handlers.onStateChange('live');

        const reader = res.body.getReader();
        const decoder = new TextDecoder();
        let buffer = '';

        while (!closed) {
          const { done, value } = await reader.read();
          if (done) break;
          buffer += decoder.decode(value, { stream: true });
          const frames = buffer.split(/\r?\n\r?\n/);
          buffer = frames.pop() ?? '';

          for (const frame of frames) {
            const dataLines: string[] = [];
            let frameId: number | null = null;
            for (const line of frame.split(/\r?\n/)) {
              if (line.startsWith('id:')) {
                const parsed = Number(line.slice(3).trim());
                if (Number.isFinite(parsed)) frameId = parsed;
              } else if (line.startsWith('data:')) {
                dataLines.push(line.slice(5).trim());
              }
            }
            if (dataLines.length === 0) continue;
            try {
              const ev = JSON.parse(dataLines.join('\n')) as StreamEvent;
              if (typeof ev.seq === 'number') {
                lastSeq = Math.max(lastSeq, ev.seq);
              } else if (frameId !== null) {
                lastSeq = Math.max(lastSeq, frameId);
              }
              handlers.onEvent(ev);
            } catch {
              // Ignore heartbeat comments or malformed frames
            }
          }
        }
      } catch (err) {
        if (closed || (err instanceof DOMException && err.name === 'AbortError')) {
          return;
        }
      }

      if (!closed) {
        attempt += 1;
        const delayMs = Math.min(15_000, 1000 * 2 ** Math.min(attempt, 4));
        handlers.onStateChange('reconnecting');
        retryTimer = setTimeout(() => {
          void connect();
        }, delayMs);
      }
    };

    void connect();

    return () => {
      closed = true;
      if (retryTimer !== null) clearTimeout(retryTimer);
      controller?.abort();
    };
  }
}

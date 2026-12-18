// Test helpers for the session-store cache and reader: an in-memory `Storage`
// that can be told to fail, and canned session-store bodies.

import type {
  ClarificationDto,
  GetSessionOutput,
  SearchMode,
  SearchTicketsOutput,
  SessionHitDto,
  TicketDto,
} from 'shared/session-store-types';

/** An in-memory stand-in for `sessionStorage`; pass `.asStorage()`. */
export class FakeStorage {
  private readonly items = new Map<string, string>();
  /** Throws `QuotaExceededError` on a write once the values pass this size. */
  quotaBytes = Infinity;
  /** Makes every access throw, like a blocked `sessionStorage`. */
  broken = false;

  get length(): number {
    this.check();
    return this.items.size;
  }

  key(index: number): string | null {
    this.check();
    return [...this.items.keys()][index] ?? null;
  }

  getItem(key: string): string | null {
    this.check();
    return this.items.get(key) ?? null;
  }

  setItem(key: string, value: string): void {
    this.check();
    let used = value.length * 2;
    for (const [k, v] of this.items) if (k !== key) used += v.length * 2;
    if (used > this.quotaBytes) {
      throw new DOMException('quota', 'QuotaExceededError');
    }
    this.items.set(key, String(value));
  }

  removeItem(key: string): void {
    this.check();
    this.items.delete(key);
  }

  clear(): void {
    this.check();
    this.items.clear();
  }

  asStorage(): Storage {
    return this as unknown as Storage;
  }

  /** Raw view for assertions, bypassing `broken`. */
  dump(): Record<string, string> {
    return Object.fromEntries(this.items);
  }

  private check() {
    if (this.broken) throw new DOMException('blocked', 'SecurityError');
  }
}

export const ORG = '11111111-1111-4111-8111-111111111111';
export const USER = 'user-1';

export function hit(id: string, snippet = 'a snippet'): SessionHitDto {
  return {
    session_id: id,
    project_id: '22222222-2222-4222-8222-222222222222',
    name: `session ${id}`,
    status: 'idle',
    executor: 'CLAUDE_CODE',
    active_subagent: null,
    status_since: '2026-12-11T10:00:00Z',
    duration_bucket: '<1m',
    score: 0.5,
    matched_keywords: ['cache'],
    snippet,
  };
}

export function ticket(id: string, text = 'a snippet'): TicketDto {
  return {
    ticket_id: id,
    title: `session ${id}`,
    content: { source: 'prompt', text },
    status: 'idle',
    created_at: '2026-12-11T10:00:00Z',
    updated_at: '2026-12-11T10:05:00Z',
    match: { by: ['keyword'], matched_keywords: ['cache'], similarity: null },
  };
}

/** A REST search answer: page `number` of 10 tickets. */
export function tickets(
  ids: string[],
  options: {
    text?: string;
    next?: string | null;
    number?: number;
    mode?: SearchMode;
    clarification?: ClarificationDto | null;
  } = {}
): SearchTicketsOutput {
  const next = options.next === undefined ? null : options.next;
  const mode = options.mode ?? 'hybrid';
  return {
    items: ids.map((id) => ticket(id, options.text)),
    page: {
      size: 10,
      number: options.number ?? 1,
      has_more: next !== null,
      next_cursor: next,
    },
    meta: {
      mode,
      effective_mode: mode,
      degraded_reason: null,
      paraphrase_threshold: 0.5,
    },
    clarification: options.clarification ?? null,
  };
}

export function detail(id: string): GetSessionOutput {
  return {
    session: {
      session_id: id,
      project_id: '22222222-2222-4222-8222-222222222222',
      project_name: 'project',
      name: `session ${id}`,
      status: 'idle',
      executor: 'CLAUDE_CODE',
      active_subagent: null,
      status_since: '2026-12-11T10:00:00Z',
      duration_bucket: '<1m',
      created_at: '2026-12-11T09:00:00Z',
      updated_at: '2026-12-11T10:00:00Z',
      last_summary: 'summary',
    },
    transitions: [
      { from: null, to: 'todo', at: '2026-12-11T09:00:00Z', reason: 'event' },
    ],
    turns: [],
    turns_next_cursor: null,
  };
}

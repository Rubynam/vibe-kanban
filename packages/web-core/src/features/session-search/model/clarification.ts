// Clarification text comes from i18n keys per `reason` and per slot
// (AD-H18): the server sends codes only.

import type {
  AskFor,
  ClarificationDto,
  SessionStatus,
} from 'shared/session-store-types';

export interface ClarificationText {
  /** The one question, or the give-up message. */
  questionKey: string;
  /** Hints for the answer, most useful first. */
  slotKeys: string[];
  /** For `filtered_out`: the statuses the filter removed, with counts. */
  statusCounts: { status: SessionStatus; count: number }[];
}

export const clarifyReasonKey = (reason: ClarificationDto['reason']) =>
  `sessionSearch.clarify.reason.${reason}`;

export const askForKey = (slot: AskFor) =>
  `sessionSearch.clarify.askFor.${slot}`;

export function clarificationText(c: ClarificationDto): ClarificationText {
  const counts = Object.entries(c.status_counts ?? {}) as [
    SessionStatus,
    number | undefined,
  ][];
  return {
    questionKey: clarifyReasonKey(c.reason),
    slotKeys: c.reason === 'give_up' ? [] : c.ask_for.map(askForKey),
    statusCounts: counts
      .filter(([, n]) => (n ?? 0) > 0)
      .map(([status, n]) => ({ status, count: n ?? 0 })),
  };
}

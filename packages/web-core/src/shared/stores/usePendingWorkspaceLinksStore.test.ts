import { describe, expect, it } from 'vitest';
import {
  PENDING_WORKSPACE_LINK_TTL_MS,
  selectPendingLinksForIssue,
  type PendingWorkspaceLink,
} from './usePendingWorkspaceLinksStore';

const link = (
  overrides: Partial<PendingWorkspaceLink> = {}
): PendingWorkspaceLink => ({
  issueId: 'issue-1',
  localWorkspaceId: 'ws-1',
  name: 'ws',
  archived: false,
  linkedAt: 1_000,
  ...overrides,
});

describe('selectPendingLinksForIssue', () => {
  it('keeps a fresh link of the issue that has not synced yet', () => {
    expect(
      selectPendingLinksForIssue([link()], 'issue-1', new Set(), 2_000)
    ).toHaveLength(1);
  });

  it('drops links of other issues, synced links and expired links', () => {
    const links = [
      link({ issueId: 'issue-2' }),
      link({ localWorkspaceId: 'ws-synced' }),
      link({ localWorkspaceId: 'ws-old', linkedAt: 0 }),
    ];
    expect(
      selectPendingLinksForIssue(
        links,
        'issue-1',
        new Set(['ws-synced']),
        PENDING_WORKSPACE_LINK_TTL_MS + 1
      )
    ).toEqual([]);
  });
});

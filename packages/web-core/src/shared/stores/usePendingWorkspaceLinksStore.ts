import { create } from 'zustand';
import { createJSONStorage, persist } from 'zustand/middleware';

/**
 * A workspace the server has linked to an issue that the synced workspace
 * list may not show yet: Electric can take tens of seconds to deliver the new
 * row, and until then the issue would look as if it had no workspace.
 */
export interface PendingWorkspaceLink {
  issueId: string;
  localWorkspaceId: string;
  name: string | null;
  archived: boolean;
  linkedAt: number;
}

/** How long a pending link is shown if the synced row never arrives. */
export const PENDING_WORKSPACE_LINK_TTL_MS = 2 * 60 * 1000;

interface PendingWorkspaceLinksState {
  links: PendingWorkspaceLink[];
  addLink: (link: Omit<PendingWorkspaceLink, 'linkedAt'>) => void;
  removeLink: (localWorkspaceId: string) => void;
}

// Kept in sessionStorage so a reload shortly after linking still shows it.
export const usePendingWorkspaceLinksStore =
  create<PendingWorkspaceLinksState>()(
    persist(
      (set) => ({
        links: [],
        addLink: (link) =>
          set((state) => ({
            links: [
              ...state.links.filter(
                (existing) =>
                  existing.localWorkspaceId !== link.localWorkspaceId &&
                  Date.now() - existing.linkedAt < PENDING_WORKSPACE_LINK_TTL_MS
              ),
              { ...link, linkedAt: Date.now() },
            ],
          })),
        removeLink: (localWorkspaceId) =>
          set((state) => ({
            links: state.links.filter(
              (link) => link.localWorkspaceId !== localWorkspaceId
            ),
          })),
      }),
      {
        name: 'vk-pending-workspace-links',
        storage: createJSONStorage(() => sessionStorage),
      }
    )
  );

/**
 * Pending links of `issueId` that are not yet in `syncedLocalWorkspaceIds`
 * and have not expired.
 */
export function selectPendingLinksForIssue(
  links: PendingWorkspaceLink[],
  issueId: string,
  syncedLocalWorkspaceIds: ReadonlySet<string>,
  now: number = Date.now()
): PendingWorkspaceLink[] {
  return links.filter(
    (link) =>
      link.issueId === issueId &&
      !syncedLocalWorkspaceIds.has(link.localWorkspaceId) &&
      now - link.linkedAt < PENDING_WORKSPACE_LINK_TTL_MS
  );
}

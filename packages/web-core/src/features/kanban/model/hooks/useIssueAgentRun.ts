import { useCallback, useRef } from 'react';
import { useTranslation } from 'react-i18next';
import { ErrorDialog } from '@vibe/ui/components/ErrorDialog';
import { useProjectContext } from '@/shared/hooks/useProjectContext';
import { useAuth } from '@/shared/hooks/auth/useAuth';
import { useAppRuntime } from '@/shared/hooks/useAppRuntime';
import { useUserContext } from '@/shared/hooks/useUserContext';
import { useUserSystem } from '@/shared/hooks/useUserSystem';
import { useWorkspaceContext } from '@/shared/hooks/useWorkspaceContext';
import { workspacesApi } from '@/shared/lib/api';
import { getWorkspaceDefaults } from '@/shared/lib/workspaceDefaults';
import {
  buildLocalWorkspaceIdSet,
  buildWorkspaceCreatePrompt,
} from '@/shared/lib/workspaceCreateState';
import { isInProgressStatusName } from '@/features/kanban/model/inProgressStatus';
import {
  selectPendingLinksForIssue,
  usePendingWorkspaceLinksStore,
} from '@/shared/stores/usePendingWorkspaceLinksStore';

/**
 * "In progress" means an agent works on the issue in a workspace linked to it.
 * This hook enforces that on the client (the server refuses it too) and runs
 * the agent once an issue has entered that status. An issue with no workspace
 * yet gets one from its draft card (the repos "Create" would use), linked
 * before the move, so the user is not sent back to click Create first.
 */
export function useIssueAgentRun() {
  const { t } = useTranslation('common');
  const runtime = useAppRuntime();
  const { userId } = useAuth();
  const { projectId, getStatus, getIssue, getWorkspacesForIssue } =
    useProjectContext();
  const { workspaces } = useUserContext();
  const { activeWorkspaces, archivedWorkspaces } = useWorkspaceContext();
  const { config } = useUserSystem();
  const pendingLinks = usePendingWorkspaceLinksStore((state) => state.links);
  const addPendingLink = usePendingWorkspaceLinksStore(
    (state) => state.addLink
  );
  // Issues whose agent was started with the workspace made for them here.
  const agentStartedIssueIds = useRef(new Set<string>());

  /**
   * Local IDs of workspaces linked to the issue: synced ones, plus links made
   * here that the synced list does not show yet. Newest first; only those
   * this user owns on this machine can run the agent.
   */
  const getRunnableWorkspaceIds = useCallback(
    (issueId: string): string[] => {
      const synced = getWorkspacesForIssue(issueId);
      const syncedIds = new Set(
        synced
          .map((ws) => ws.local_workspace_id)
          .filter((id): id is string => id !== null)
      );
      const pending = selectPendingLinksForIssue(
        pendingLinks,
        issueId,
        syncedIds
      )
        .filter((link) => !link.archived)
        .map((link) => ({
          id: link.localWorkspaceId,
          at: new Date(link.linkedAt).toISOString(),
        }));
      const owned = synced
        .filter(
          (ws) =>
            !ws.archived &&
            !!ws.local_workspace_id &&
            ws.owner_user_id === userId
        )
        .map((ws) => ({ id: ws.local_workspace_id!, at: ws.updated_at }));
      return [...pending, ...owned]
        .sort((a, b) => b.at.localeCompare(a.at))
        .map((ws) => ws.id);
    },
    [getWorkspacesForIssue, pendingLinks, userId]
  );

  const hasLinkedWorkspace = useCallback(
    (issueId: string) =>
      getWorkspacesForIssue(issueId).length > 0 ||
      selectPendingLinksForIssue(pendingLinks, issueId, new Set()).length > 0,
    [getWorkspacesForIssue, pendingLinks]
  );

  const isInProgressStatus = useCallback(
    (statusId: string) => {
      const status = getStatus(statusId);
      return !!status && isInProgressStatusName(status.name);
    },
    [getStatus]
  );

  /** Whether `issueId` may move to `statusId`. */
  const canMoveToStatus = useCallback(
    (issueId: string, statusId: string): boolean =>
      !isInProgressStatus(statusId) ||
      getIssue(issueId)?.status_id === statusId ||
      hasLinkedWorkspace(issueId),
    [isInProgressStatus, getIssue, hasLinkedWorkspace]
  );

  /** How the "Workspace needed" message names the issue. */
  const describeIssue = useCallback(
    (issueId: string): string => {
      const issue = getIssue(issueId);
      if (issue?.simple_id) return issue.simple_id;
      if (issue?.title.trim()) return `"${issue.title.trim()}"`;
      return t('kanban.thisIssue');
    },
    [getIssue, t]
  );

  /**
   * Creates the workspace the issue's draft card shows (its repos and
   * branches, the user's default agent, the issue as prompt), starts the
   * agent in it and links it to the issue. Returns false, having said why,
   * when there is no complete draft or creating it fails.
   */
  const createWorkspaceFromDraft = useCallback(
    async (issueId: string): Promise<boolean> => {
      const issue = getIssue(issueId);
      const prompt = buildWorkspaceCreatePrompt(
        issue?.title ?? null,
        issue?.description ?? null
      );
      const defaults =
        runtime === 'local' && projectId && prompt && config?.executor_profile
          ? await getWorkspaceDefaults(
              workspaces,
              buildLocalWorkspaceIdSet(activeWorkspaces, archivedWorkspaces),
              projectId
            )
          : null;
      const repos = (defaults?.preferredRepos ?? []).flatMap((repo) =>
        repo.target_branch
          ? [{ repo_id: repo.repo_id, target_branch: repo.target_branch }]
          : []
      );
      if (
        !projectId ||
        !prompt ||
        !config?.executor_profile ||
        repos.length === 0 ||
        repos.length !== defaults?.preferredRepos.length
      ) {
        await ErrorDialog.show({
          title: t('kanban.inProgressNeedsWorkspaceTitle'),
          message: t('kanban.inProgressNeedsWorkspace', {
            issue: describeIssue(issueId),
          }),
          buttonText: t('ok'),
        });
        return false;
      }

      try {
        const { workspace } = await workspacesApi.createAndStart({
          name: issue?.title.trim() || null,
          repos,
          linked_issue: { remote_project_id: projectId, issue_id: issueId },
          executor_config: {
            executor: config.executor_profile.executor,
            variant: config.executor_profile.variant ?? null,
          },
          prompt,
          attachment_ids: null,
        });
        agentStartedIssueIds.current.add(issueId);
        // The server refuses "In progress" until this link exists.
        await workspacesApi.linkToIssue(workspace.id, projectId, issueId);
        addPendingLink({
          issueId,
          localWorkspaceId: workspace.id,
          name: workspace.name,
          archived: false,
        });
        return true;
      } catch (error) {
        await ErrorDialog.show({
          title: t('kanban.createWorkspaceForIssueErrorTitle'),
          message:
            error instanceof Error
              ? error.message
              : t('kanban.createWorkspaceForIssueError'),
          buttonText: t('ok'),
        });
        return false;
      }
    },
    [
      getIssue,
      runtime,
      projectId,
      config?.executor_profile,
      workspaces,
      activeWorkspaces,
      archivedWorkspaces,
      describeIssue,
      addPendingLink,
      t,
    ]
  );

  /**
   * Whether `issueId` may move to `statusId`. An issue with no workspace that
   * is moving to "In progress" gets one from its draft card first; when that
   * cannot be done, tells the user why and returns false.
   */
  const ensureCanMoveToStatus = useCallback(
    async (issueId: string, statusId: string): Promise<boolean> => {
      if (canMoveToStatus(issueId, statusId)) return true;
      return createWorkspaceFromDraft(issueId);
    },
    [canMoveToStatus, createWorkspaceFromDraft]
  );

  /**
   * Runs the agent for an issue that just entered "In progress", in the most
   * recently updated workspace linked to it that this user owns. Only the
   * local app can run agents; elsewhere this does nothing.
   */
  const runAgentForIssue = useCallback(
    async (issueId: string) => {
      if (runtime !== 'local') return;
      // Its workspace was just created with the agent already running.
      if (agentStartedIssueIds.current.delete(issueId)) return;

      const issue = getIssue(issueId);
      const prompt = buildWorkspaceCreatePrompt(
        issue?.title ?? null,
        issue?.description ?? null
      );
      if (!prompt) return;

      const [workspaceId] = getRunnableWorkspaceIds(issueId);
      if (!workspaceId) return;

      try {
        await workspacesApi.runAgent(workspaceId, prompt);
      } catch (error) {
        await ErrorDialog.show({
          title: t('kanban.runAgentErrorTitle'),
          message:
            error instanceof Error ? error.message : t('kanban.runAgentError'),
          buttonText: t('ok'),
        });
      }
    },
    [runtime, getIssue, getRunnableWorkspaceIds, t]
  );

  return {
    isInProgressStatus,
    canMoveToStatus,
    ensureCanMoveToStatus,
    runAgentForIssue,
  };
}

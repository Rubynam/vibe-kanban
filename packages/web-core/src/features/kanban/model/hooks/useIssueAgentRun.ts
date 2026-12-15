import { useCallback } from 'react';
import { useTranslation } from 'react-i18next';
import { ErrorDialog } from '@vibe/ui/components/ErrorDialog';
import { useProjectContext } from '@/shared/hooks/useProjectContext';
import { useAuth } from '@/shared/hooks/auth/useAuth';
import { useAppRuntime } from '@/shared/hooks/useAppRuntime';
import { workspacesApi } from '@/shared/lib/api';
import { buildWorkspaceCreatePrompt } from '@/shared/lib/workspaceCreateState';
import { isInProgressStatusName } from '@/features/kanban/model/inProgressStatus';

/**
 * "In progress" means an agent works on the issue in a workspace linked to it.
 * This hook enforces that on the client (the server refuses it too) and runs
 * the agent once an issue has entered that status.
 */
export function useIssueAgentRun() {
  const { t } = useTranslation('common');
  const runtime = useAppRuntime();
  const { userId } = useAuth();
  const { getStatus, getIssue, getWorkspacesForIssue } = useProjectContext();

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
      getWorkspacesForIssue(issueId).length > 0,
    [isInProgressStatus, getIssue, getWorkspacesForIssue]
  );

  /**
   * Whether `issueId` may move to `statusId`. When it may not, tells the user
   * why and returns false.
   */
  const ensureCanMoveToStatus = useCallback(
    async (issueId: string, statusId: string): Promise<boolean> => {
      if (canMoveToStatus(issueId, statusId)) return true;

      await ErrorDialog.show({
        title: t('kanban.inProgressNeedsWorkspaceTitle'),
        message: t('kanban.inProgressNeedsWorkspace', {
          issue: getIssue(issueId)?.simple_id ?? '',
        }),
        buttonText: t('ok'),
      });
      return false;
    },
    [canMoveToStatus, getIssue, t]
  );

  /**
   * Runs the agent for an issue that just entered "In progress", in the most
   * recently updated workspace linked to it that this user owns. Only the
   * local app can run agents; elsewhere this does nothing.
   */
  const runAgentForIssue = useCallback(
    async (issueId: string) => {
      if (runtime !== 'local') return;

      const issue = getIssue(issueId);
      const prompt = buildWorkspaceCreatePrompt(
        issue?.title ?? null,
        issue?.description ?? null
      );
      if (!prompt) return;

      const workspace = getWorkspacesForIssue(issueId)
        .filter(
          (ws) =>
            !ws.archived &&
            !!ws.local_workspace_id &&
            ws.owner_user_id === userId
        )
        .sort((a, b) => b.updated_at.localeCompare(a.updated_at))[0];
      if (!workspace?.local_workspace_id) return;

      try {
        await workspacesApi.runAgent(workspace.local_workspace_id, prompt);
      } catch (error) {
        await ErrorDialog.show({
          title: t('kanban.runAgentErrorTitle'),
          message:
            error instanceof Error ? error.message : t('kanban.runAgentError'),
          buttonText: t('ok'),
        });
      }
    },
    [runtime, getIssue, getWorkspacesForIssue, userId, t]
  );

  return {
    isInProgressStatus,
    canMoveToStatus,
    ensureCanMoveToStatus,
    runAgentForIssue,
  };
}

import { useCallback, useMemo, useState } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useTranslation } from 'react-i18next';
import {
  ClockCounterClockwiseIcon,
  GitBranchIcon,
  MagnifyingGlassIcon,
  XIcon,
} from '@phosphor-icons/react';
import type { DraftWorkspaceRepo, Repo } from 'shared/types';
import { repoApi } from '@/shared/lib/api';
import { getWorkspaceDefaults } from '@/shared/lib/workspaceDefaults';
import { buildLocalWorkspaceIdSet } from '@/shared/lib/workspaceCreateState';
import { saveProjectRepoDefaults } from '@/shared/hooks/useProjectRepoDefaults';
import { useUserContext } from '@/shared/hooks/useUserContext';
import { useWorkspaceContext } from '@/shared/hooks/useWorkspaceContext';
import { FolderPickerDialog } from '@/shared/dialogs/shared/FolderPickerDialog';
import {
  SelectionDialog,
  type SelectionPage,
} from '@/shared/dialogs/command-bar/SelectionDialog';
import {
  buildRepoSelectionPages,
  type RepoSelectionResult,
} from '@/shared/dialogs/command-bar/selections/repoSelection';
import { pickRepoBranch } from '@/shared/dialogs/command-bar/selections/pickRepoBranch';

const buttonClassName =
  'inline-flex items-center gap-half text-sm text-low hover:text-high ' +
  'disabled:cursor-not-allowed disabled:opacity-50';

interface IssueRepoPickerContainerProps {
  projectId: string;
}

/**
 * Repositories a new workspace of the project's issues starts with.
 * Shows what "Create" will use, and saves a change as the project's defaults.
 */
export function IssueRepoPickerContainer({
  projectId,
}: IssueRepoPickerContainerProps) {
  const { t } = useTranslation('common');
  const queryClient = useQueryClient();
  const { workspaces } = useUserContext();
  const { activeWorkspaces, archivedWorkspaces } = useWorkspaceContext();
  const [isBusy, setIsBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const localWorkspaceIds = useMemo(
    () => buildLocalWorkspaceIdSet(activeWorkspaces, archivedWorkspaces),
    [activeWorkspaces, archivedWorkspaces]
  );

  const { data, isPending, isError } = useQuery({
    queryKey: [
      'issueRepoPicker',
      projectId,
      workspaces.length,
      localWorkspaceIds.size,
    ],
    refetchOnMount: 'always',
    queryFn: async () => {
      const [allRepos, defaults] = await Promise.all([
        repoApi.list(),
        getWorkspaceDefaults(workspaces, localWorkspaceIds, projectId),
      ]);
      const reposById = new Map(allRepos.map((repo) => [repo.id, repo]));
      return (defaults?.preferredRepos ?? []).flatMap((selected) => {
        const repo = reposById.get(selected.repo_id);
        return repo ? [{ repo, branch: selected.target_branch ?? '' }] : [];
      });
    },
  });
  const selection = useMemo(() => data ?? [], [data]);

  const run = useCallback(async (action: () => Promise<void>) => {
    setError(null);
    setIsBusy(true);
    try {
      await action();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setIsBusy(false);
    }
  }, []);

  const save = useCallback(
    async (next: { repo: Repo; branch: string }[]) => {
      const repos: DraftWorkspaceRepo[] = next.map(({ repo, branch }) => ({
        repo_id: repo.id,
        target_branch: branch,
      }));
      await saveProjectRepoDefaults(projectId, repos);
      await queryClient.invalidateQueries({
        queryKey: ['issueRepoPicker', projectId],
      });
    },
    [projectId, queryClient]
  );

  // Adds the repo, or changes its branch if it is already selected.
  const selectRepo = useCallback(
    async (repo: Repo) => {
      const branch = await pickRepoBranch(repo);
      if (!branch) return;
      const isSelected = selection.some((item) => item.repo.id === repo.id);
      await save(
        isSelected
          ? selection.map((item) =>
              item.repo.id === repo.id ? { repo, branch } : item
            )
          : [...selection, { repo, branch }]
      );
    },
    [save, selection]
  );

  const handleChoose = () =>
    run(async () => {
      const selectedIds = new Set(selection.map((item) => item.repo.id));
      const available = (await repoApi.listRecent()).filter(
        (repo) => !selectedIds.has(repo.id)
      );
      if (available.length === 0) {
        setError(t('createMode.repoPicker.noRecent'));
        return;
      }
      const result = (await SelectionDialog.show({
        initialPageId: 'selectRepo',
        pages: buildRepoSelectionPages(
          available.map((repo) => ({
            id: repo.id,
            display_name: repo.display_name || repo.name,
          }))
        ) as Record<string, SelectionPage>,
      })) as RepoSelectionResult | undefined;
      const repo = available.find((item) => item.id === result?.repoId);
      if (repo) await selectRepo(repo);
    });

  const handleBrowse = () =>
    run(async () => {
      const path = await FolderPickerDialog.show({
        title: t('dialogs.selectGitRepository'),
        description: t('dialogs.chooseExistingRepo'),
      });
      if (!path) return;
      const repo = await repoApi.register({ path });
      queryClient.invalidateQueries({ queryKey: ['repos'] });
      await selectRepo(repo);
    });

  // Until the selection is known, a change could overwrite it.
  const isDisabled = isBusy || isPending || isError;

  return (
    <div className="flex flex-col gap-half">
      <div className="flex flex-wrap items-center gap-base">
        <span
          className="flex-1 text-sm text-normal"
          title={t('createMode.repoPicker.projectHint')}
        >
          {t('createMode.repoPicker.label')}
        </span>
        <button
          type="button"
          onClick={handleChoose}
          disabled={isDisabled}
          className={buttonClassName}
        >
          <ClockCounterClockwiseIcon className="size-icon-xs" weight="bold" />
          {t('createMode.repoPicker.actions.recent')}
        </button>
        <button
          type="button"
          onClick={handleBrowse}
          disabled={isDisabled}
          className={buttonClassName}
        >
          <MagnifyingGlassIcon className="size-icon-xs" weight="bold" />
          {t('createMode.repoPicker.actions.browse')}
        </button>
      </div>

      {!isPending && !isError && selection.length === 0 && (
        <p className="text-sm text-low">{t('createMode.repoPicker.empty')}</p>
      )}

      {selection.map(({ repo, branch }) => {
        const name = repo.display_name || repo.name;
        return (
          <div key={repo.id} className="flex min-w-0 items-center gap-base">
            <div className="min-w-0 flex-1" title={repo.path}>
              <p className="truncate text-sm text-normal">{name}</p>
              <p className="truncate text-xs text-low">{repo.path}</p>
            </div>
            <button
              type="button"
              onClick={() => run(() => selectRepo(repo))}
              disabled={isDisabled}
              className={buttonClassName}
            >
              <GitBranchIcon className="size-icon-xs" weight="bold" />
              <span className="max-w-[120px] truncate">{branch}</span>
            </button>
            {/* With none saved, the last workspace's repos would come back. */}
            {selection.length > 1 && (
              <button
                type="button"
                onClick={() =>
                  run(() =>
                    save(selection.filter((item) => item.repo.id !== repo.id))
                  )
                }
                disabled={isDisabled}
                aria-label={t('createMode.repoPicker.remove', { name })}
                title={t('createMode.repoPicker.remove', { name })}
                className={buttonClassName}
              >
                <XIcon className="size-icon-xs" weight="bold" />
              </button>
            )}
          </div>
        );
      })}

      {(error || isError) && (
        <p className="text-xs text-error">
          {error ?? t('createMode.repoPicker.loadError')}
        </p>
      )}
    </div>
  );
}

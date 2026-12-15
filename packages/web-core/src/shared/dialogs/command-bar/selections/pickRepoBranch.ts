import type { Repo } from 'shared/types';
import { repoApi } from '@/shared/lib/api';
import {
  SelectionDialog,
  type SelectionPage,
} from '@/shared/dialogs/command-bar/SelectionDialog';
import {
  buildBranchSelectionPages,
  type BranchSelectionResult,
} from './branchSelection';

/** Asks for a branch of the repo. Returns null if the user cancels. */
export async function pickRepoBranch(repo: Repo): Promise<string | null> {
  const branches = await repoApi.getBranches(repo.id);
  const result = (await SelectionDialog.show({
    initialPageId: 'selectBranch',
    pages: buildBranchSelectionPages(
      branches.map((branch) => ({
        name: branch.name,
        isCurrent: branch.is_current,
      })),
      repo.display_name || repo.name
    ) as Record<string, SelectionPage>,
  })) as BranchSelectionResult | undefined;

  return result?.branch ?? null;
}

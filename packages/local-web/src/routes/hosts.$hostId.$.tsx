import { createFileRoute, redirect } from '@tanstack/react-router';

// Remote-host routes were removed with relay. Old deep links such as
// `/hosts/{id}/workspaces/...` land on the hostless equivalent.
export const Route = createFileRoute('/hosts/$hostId/$')({
  beforeLoad: ({ params }) => {
    const [section, workspaceId, view] = (params._splat ?? '')
      .split('/')
      .filter(Boolean);

    if (section !== 'workspaces' || !workspaceId) {
      throw redirect({ to: '/workspaces', replace: true });
    }

    if (workspaceId === 'create') {
      throw redirect({ to: '/workspaces/create', replace: true });
    }

    if (view === 'vscode') {
      throw redirect({
        to: '/workspaces/$workspaceId/vscode',
        params: { workspaceId },
        replace: true,
      });
    }

    throw redirect({
      to: '/workspaces/$workspaceId',
      params: { workspaceId },
      replace: true,
    });
  },
});

// Opening a result (AD-H18): the local workspace session when this machine
// has it, otherwise a read-only detail from the session store.

/** A 404 from the local server: this machine does not have the session. */
const isNotFound = (err: unknown) =>
  typeof err === 'object' &&
  err !== null &&
  (err as { status?: unknown }).status === 404;

export interface OpenTicketDeps {
  /** The local session, or a rejection when this machine does not have it. */
  localSession(id: string): Promise<{ workspace_id: string }>;
  goToWorkspace(workspaceId: string): void;
}

export type Opened = { kind: 'local' } | { kind: 'remote'; ticketId: string };

export async function openTicket(
  ticketId: string,
  deps: OpenTicketDeps
): Promise<Opened> {
  let workspaceId: string;
  try {
    workspaceId = (await deps.localSession(ticketId)).workspace_id;
  } catch (err) {
    // Any other failure is not an answer: the caller shows an error.
    if (!isNotFound(err)) throw err;
    return { kind: 'remote', ticketId };
  }
  deps.goToWorkspace(workspaceId);
  return { kind: 'local' };
}

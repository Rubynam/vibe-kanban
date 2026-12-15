/** Name of the status an issue may only enter once a workspace is linked. */
export const IN_PROGRESS_STATUS_NAME = 'In progress';

/** Matches the server's check: same name, ignoring case and outer spaces. */
export function isInProgressStatusName(name: string): boolean {
  return name.trim().toLowerCase() === IN_PROGRESS_STATUS_NAME.toLowerCase();
}

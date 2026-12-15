import { describe, expect, it } from 'vitest';
import { isInProgressStatusName } from './inProgressStatus';

describe('isInProgressStatusName', () => {
  it('matches the In progress status regardless of case and spaces', () => {
    expect(isInProgressStatusName('In progress')).toBe(true);
    expect(isInProgressStatusName(' in Progress ')).toBe(true);
  });

  it('does not match other statuses', () => {
    expect(isInProgressStatusName('In review')).toBe(false);
    expect(isInProgressStatusName('To do')).toBe(false);
  });
});

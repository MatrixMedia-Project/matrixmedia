import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return { ...actual, listTierRequests: vi.fn(), answerTierRequest: vi.fn() };
});

import * as api from '../api/CreatorApiClient';
import { CreatorApiError, type TierRequest } from '../api/CreatorApiClient';
import { PeopleWhoAsk } from './PeopleWhoAsk';

const m = vi.mocked(api);
const tom: TierRequest = {
  id: 'r1', user_id: '@tom:example.org', tier_id: 't1', tier_name: 'Family', tier_level: 3,
  note: 'Your brother', asked_at: 1_790_000_000,
};

beforeEach(() => vi.resetAllMocks());
afterEach(cleanup);

describe('PeopleWhoAsk', () => {
  it('lets somebody in, and then nobody is waiting', async () => {
    m.listTierRequests.mockResolvedValueOnce([tom]).mockResolvedValue([]);
    m.answerTierRequest.mockResolvedValue(undefined);
    render(<PeopleWhoAsk canBeAsked />);
    expect(await screen.findByText('Your brother')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Let @tom:example.org in' }));
    expect(await screen.findByText('Nobody is waiting for an answer.')).toBeTruthy();
    expect(screen.getByText('@tom:example.org is in “Family”.')).toBeTruthy();
    expect(m.answerTierRequest).toHaveBeenCalledWith('r1', true);
  });

  it('says no', async () => {
    m.listTierRequests.mockResolvedValueOnce([tom]).mockResolvedValue([]);
    m.answerTierRequest.mockResolvedValue(undefined);
    render(<PeopleWhoAsk canBeAsked />);
    fireEvent.click(await screen.findByRole('button', { name: 'Do not let @tom:example.org in' }));
    expect(await screen.findByText('Nobody is waiting for an answer.')).toBeTruthy();
    expect(m.answerTierRequest).toHaveBeenCalledWith('r1', false);
  });

  it('says why somebody could not be let in, and keeps them in the list', async () => {
    m.listTierRequests.mockResolvedValue([tom]);
    m.answerTierRequest.mockRejectedValue(
      new CreatorApiError(409, 'They pay for another tier of yours', 'MM_ALREADY_SUBSCRIBED', true),
    );
    render(<PeopleWhoAsk canBeAsked />);
    fireEvent.click(await screen.findByRole('button', { name: 'Let @tom:example.org in' }));
    expect((await screen.findByRole('alert')).textContent).toBe('They pay for another tier of yours');
    expect(screen.getByText('Your brother')).toBeTruthy();
  });

  it('is not there while nobody can ask, also with an older server', async () => {
    m.listTierRequests.mockRejectedValue(new CreatorApiError(404, 'HTTP 404'));
    const { container } = render(<PeopleWhoAsk canBeAsked={false} />);
    await waitFor(() => expect(m.listTierRequests).toHaveBeenCalled());
    expect(container.textContent).toBe('');
  });

  it("shows who asks for a room's own tier, which is not on that page", async () => {
    m.listTierRequests.mockResolvedValue([tom]);
    render(<PeopleWhoAsk canBeAsked={false} />);
    expect(await screen.findByText('Your brother')).toBeTruthy();
  });
});

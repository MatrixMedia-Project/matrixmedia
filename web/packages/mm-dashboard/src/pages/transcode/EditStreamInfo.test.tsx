import { describe, it, expect, vi, afterEach, beforeEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';

vi.mock('../../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../api/CreatorApiClient')>();
  return { ...actual, getStream: vi.fn(), updateStreamInfo: vi.fn(), listCategories: vi.fn() };
});

import * as api from '../../api/CreatorApiClient';
import { CreatorApiError, type StreamInfo } from '../../api/CreatorApiClient';
import { EditStreamInfo } from './EditStreamInfo';

const m = vi.mocked(api);
const STREAM = 'stream-1';
const GAMES = '11111111-1111-4111-8111-111111111111';
const MUSIC = '22222222-2222-4222-8222-222222222222';

function info(over: Partial<StreamInfo> = {}): StreamInfo {
  return { id: STREAM, title: 'Morning show', category_id: GAMES, tags: ['chill', 'live'], language: 'en', ...over };
}

beforeEach(() => {
  vi.resetAllMocks();
  m.getStream.mockResolvedValue(info());
  m.listCategories.mockResolvedValue([
    { id: GAMES, name: 'Games', display_order: 1 },
    { id: MUSIC, name: 'Music', display_order: 2 },
  ]);
  m.updateStreamInfo.mockImplementation(async (_id, c) => info(c as Partial<StreamInfo>));
});
afterEach(cleanup);

async function open(onSaved = vi.fn()) {
  render(<EditStreamInfo streamId={STREAM} onSaved={onSaved} />);
  await screen.findByDisplayValue('Morning show');
  return onSaved;
}
const title = () => screen.getByLabelText('Title') as HTMLInputElement;
const tags = () => screen.getByLabelText('Tags') as HTMLInputElement;
const category = () => screen.getByLabelText('Category') as HTMLSelectElement;
const language = () => screen.getByLabelText('Language') as HTMLSelectElement;
const save = () => fireEvent.click(screen.getByRole('button', { name: 'Save' }));

describe('EditStreamInfo', () => {
  it('prefills_from_the_stream_and_saves_a_new_title', async () => {
    const onSaved = await open();
    expect(title().value).toBe('Morning show');
    expect(category().value).toBe(GAMES);
    expect(tags().value).toBe('chill, live');
    expect(language().value).toBe('en');
    fireEvent.change(title(), { target: { value: '  Evening show ' } });
    save();
    await waitFor(() => expect(onSaved).toHaveBeenCalledWith('Evening show'));
    expect(m.getStream).toHaveBeenCalledWith(STREAM);
  });

  it('edit_sends_only_changed_fields', async () => {
    await open();
    fireEvent.change(title(), { target: { value: 'Evening show' } });
    save();
    await waitFor(() => expect(m.updateStreamInfo).toHaveBeenCalled());
    expect(m.updateStreamInfo).toHaveBeenCalledWith(STREAM, { title: 'Evening show' });
  });

  it('sends_only_the_tags_when_only_tags_changed', async () => {
    await open();
    fireEvent.change(tags(), { target: { value: '#Chill, Music' } });
    save();
    await waitFor(() => expect(m.updateStreamInfo).toHaveBeenCalled());
    expect(m.updateStreamInfo).toHaveBeenCalledWith(STREAM, { tags: ['chill', 'music'] });
  });

  it('none_category_sends_null', async () => {
    await open();
    fireEvent.change(category(), { target: { value: '' } });
    save();
    await waitFor(() => expect(m.updateStreamInfo).toHaveBeenCalled());
    expect(m.updateStreamInfo).toHaveBeenCalledWith(STREAM, { category_id: null });
  });

  it('none_language_sends_null', async () => {
    await open();
    fireEvent.change(language(), { target: { value: '' } });
    save();
    await waitFor(() => expect(m.updateStreamInfo).toHaveBeenCalled());
    expect(m.updateStreamInfo).toHaveBeenCalledWith(STREAM, { language: null });
  });

  it('rejects_six_tags_and_a_blank_title_before_sending', async () => {
    await open();
    fireEvent.change(tags(), { target: { value: 'a, b, c, d, e, f' } });
    save();
    expect((await screen.findByRole('alert')).textContent).toMatch(/at most 5 tags/);
    fireEvent.change(tags(), { target: { value: 'a' } });
    fireEvent.change(title(), { target: { value: '   ' } });
    save();
    expect((await screen.findByRole('alert')).textContent).toMatch(/1 to 140 characters/);
    expect(m.updateStreamInfo).not.toHaveBeenCalled();
  });

  it('shows_rate_limit_message', async () => {
    m.updateStreamInfo.mockRejectedValue(new CreatorApiError(429, 'too many changes to this stream; try again in a minute', 'MM_RATE_LIMITED'));
    const onSaved = await open();
    fireEvent.change(title(), { target: { value: 'Evening show' } });
    save();
    expect((await screen.findByRole('alert')).textContent).toBe('Too many changes — try again in a minute.');
    expect(onSaved).not.toHaveBeenCalled();
  });

  it('shows_the_server_message_for_other_errors', async () => {
    m.updateStreamInfo.mockRejectedValue(
      new CreatorApiError(400, 'title must be 1 to 140 characters', 'MM_INVALID_REQUEST', true),
    );
    await open();
    fireEvent.change(title(), { target: { value: 'x' } });
    save();
    expect((await screen.findByRole('alert')).textContent).toBe('title must be 1 to 140 characters');
  });

  describe('through the real request', () => {
    beforeEach(async () => {
      const actual = await vi.importActual<typeof import('../../api/CreatorApiClient')>(
        '../../api/CreatorApiClient',
      );
      m.updateStreamInfo.mockImplementation(actual.updateStreamInfo);
    });
    afterEach(() => vi.unstubAllGlobals());

    async function saveAnswered(answer: () => Promise<Response>) {
      vi.stubGlobal('fetch', vi.fn(answer));
      await open();
      fireEvent.change(title(), { target: { value: 'Evening show' } });
      save();
      return (await screen.findByRole('alert')).textContent;
    }

    it('a_transport_error_shows_the_generic_message', async () => {
      expect(await saveAnswered(() => Promise.reject(new TypeError('Failed to fetch')))).toBe(
        "Couldn't save changes",
      );
    });

    it('a_gateway_error_without_a_server_message_shows_the_generic_message', async () => {
      expect(
        await saveAnswered(async () => new Response('<html>Bad Gateway</html>', { status: 502 })),
      ).toBe("Couldn't save changes");
    });

    it('a_server_json_message_is_shown_as_it_is', async () => {
      expect(
        await saveAnswered(
          async () =>
            new Response(
              JSON.stringify({ error: 'MM_INVALID_REQUEST', message: 'title must be 1 to 140 characters' }),
              { status: 400, headers: { 'Content-Type': 'application/json' } },
            ),
        ),
      ).toBe('title must be 1 to 140 characters');
    });

    it('a_429_keeps_its_fixed_copy', async () => {
      expect(
        await saveAnswered(
          async () =>
            new Response(
              JSON.stringify({
                error: 'MM_RATE_LIMITED',
                message: 'too many changes to this stream; try again in a minute',
                retry_after_ms: 6000,
              }),
              { status: 429, headers: { 'Content-Type': 'application/json' } },
            ),
        ),
      ).toBe('Too many changes — try again in a minute.');
    });
  });

  it('falls_back_to_a_generic_message', async () => {
    m.updateStreamInfo.mockRejectedValue('boom');
    await open();
    fireEvent.change(title(), { target: { value: 'x' } });
    save();
    expect((await screen.findByRole('alert')).textContent).toBe("Couldn't save changes");
  });

  it('counts_a_140_emoji_title_as_valid', async () => {
    const onSaved = await open();
    const t = '😀'.repeat(140);
    fireEvent.change(title(), { target: { value: t } });
    save();
    await waitFor(() => expect(onSaved).toHaveBeenCalledWith(t));
  });

  it('categories_fetch_failure_disables_the_category_and_never_sends_it', async () => {
    m.listCategories.mockRejectedValue(new Error('down'));
    await open();
    expect(screen.getByText("Couldn't load categories")).toBeTruthy();
    expect(category().disabled).toBe(true);
    fireEvent.change(title(), { target: { value: 'Evening show' } });
    save();
    await waitFor(() => expect(m.updateStreamInfo).toHaveBeenCalled());
    expect(m.updateStreamInfo).toHaveBeenCalledWith(STREAM, { title: 'Evening show' });
  });

  it('untouched_blank_title_does_not_block_a_tags_edit', async () => {
    m.getStream.mockResolvedValue(info({ title: null }));
    render(<EditStreamInfo streamId={STREAM} onSaved={vi.fn()} />);
    await screen.findByDisplayValue('chill, live');
    fireEvent.change(tags(), { target: { value: 'chill' } });
    save();
    await waitFor(() => expect(m.updateStreamInfo).toHaveBeenCalled());
    expect(m.updateStreamInfo).toHaveBeenCalledWith(STREAM, { tags: ['chill'] });
  });

  it('untouched_tags_are_not_sent_even_if_not_normalised', async () => {
    m.getStream.mockResolvedValue(info({ tags: ['Chill', 'chill', '#Live'] }));
    await open();
    fireEvent.change(title(), { target: { value: 'Evening show' } });
    save();
    await waitFor(() => expect(m.updateStreamInfo).toHaveBeenCalled());
    expect(m.updateStreamInfo).toHaveBeenCalledWith(STREAM, { title: 'Evening show' });
  });
});

import { describe, it, expect, vi, afterEach, beforeEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/react';

vi.mock('../api/CreatorApiClient', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../api/CreatorApiClient')>();
  return { ...actual, getMyPage: vi.fn(), putMyPage: vi.fn() };
});

import * as api from '../api/CreatorApiClient';
import { CreatorApiError } from '../api/CreatorApiClient';
import { frameLine, MY_PAGE_COPY, MyPageCard } from './MyPageCard';

const m = vi.mocked(api);
const OFF = { shown: false, watch_links: false, about: '', address: 'https://mm.example/_mm/viewer/creator/nova' };

beforeEach(() => {
  vi.resetAllMocks();
  m.putMyPage.mockImplementation(async (change) => ({ ...(await m.getMyPage()), ...change }));
});
afterEach(cleanup);

const box = (name: string) => screen.getByRole('checkbox', { name }) as HTMLInputElement;
const words = () => screen.getByLabelText(MY_PAGE_COPY.about) as HTMLTextAreaElement;

async function loaded(page = OFF) {
  m.getMyPage.mockResolvedValue(page);
  render(<MyPageCard />);
  await waitFor(() => expect(box(MY_PAGE_COPY.shown)).toBeTruthy());
}

describe('MyPageCard', () => {
  it('shows the page only when its creator says so', async () => {
    await loaded();
    expect(box(MY_PAGE_COPY.shown).checked).toBe(false);
    expect(box(MY_PAGE_COPY.watch).disabled).toBe(true);
    expect(screen.getByText('mm.example/_mm/viewer/creator/nova')).toBeTruthy();
    expect(screen.queryByRole('link', { name: 'Open' })).toBeNull();

    fireEvent.click(box(MY_PAGE_COPY.shown));
    await waitFor(() => expect(screen.getByText('Everybody can open your page now.')).toBeTruthy());
    expect(m.putMyPage).toHaveBeenCalledWith({ shown: true });
    expect(screen.getByRole('link', { name: 'Open' }).getAttribute('href')).toBe(OFF.address);
    expect(box(MY_PAGE_COPY.watch).checked).toBe(false);
  });

  it('opens links to everybody only as a choice of its own', async () => {
    await loaded({ ...OFF, shown: true });
    fireEvent.click(box(MY_PAGE_COPY.watch));
    await waitFor(() => expect(box(MY_PAGE_COPY.watch).checked).toBe(true));
    expect(m.putMyPage).toHaveBeenCalledWith({ watch_links: true });
  });

  it('saves the words, and nothing else with them', async () => {
    await loaded({ ...OFF, shown: true, about: 'Old words' });
    expect((screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.change(words(), { target: { value: ' Northern lights. ' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(screen.getByText('Saved.')).toBeTruthy());
    expect(m.putMyPage).toHaveBeenCalledWith({ about: 'Northern lights.' });
    expect(words().value).toBe('Northern lights.');
  });

  it('keeps words that are not saved yet when a box is ticked', async () => {
    await loaded();
    fireEvent.change(words(), { target: { value: 'Not saved yet' } });
    fireEvent.click(box(MY_PAGE_COPY.shown));
    await waitFor(() => expect(box(MY_PAGE_COPY.shown).checked).toBe(true));
    expect(words().value).toBe('Not saved yet');
  });

  it('says what the server says, and leaves the box as it was', async () => {
    await loaded();
    m.putMyPage.mockRejectedValue(
      new CreatorApiError(403, 'only people with an account on this server can have a page here', 'MM_PERMISSION_DENIED', true),
    );
    fireEvent.click(box(MY_PAGE_COPY.shown));
    await waitFor(() => expect(screen.getByRole('alert').textContent).toMatch(/^Not saved: only people with an account/));
    expect(box(MY_PAGE_COPY.shown).checked).toBe(false);
  });

  it('says that an older server has no such pages', async () => {
    m.getMyPage.mockRejectedValue(new CreatorApiError(404, 'HTTP 404', 'HTTP_404'));
    render(<MyPageCard />);
    await waitFor(() => expect(screen.getByText(MY_PAGE_COPY.unavailable)).toBeTruthy());
  });

  it('offers to try again when it did not load', async () => {
    m.getMyPage.mockRejectedValueOnce(new TypeError('Failed to fetch')).mockResolvedValue(OFF);
    render(<MyPageCard />);
    await waitFor(() => expect(screen.getByRole('alert').textContent).toBe(MY_PAGE_COPY.loadFailed));
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
    await waitFor(() => expect(box(MY_PAGE_COPY.shown)).toBeTruthy());
  });

  it('gives the line for a website of one\'s own, dark or light, only while the page is on', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal('navigator', { ...navigator, clipboard: { writeText } });
    await loaded();
    expect(screen.queryByText(MY_PAGE_COPY.frame)).toBeNull();
    fireEvent.click(box(MY_PAGE_COPY.shown));
    await waitFor(() => expect(screen.getByText(MY_PAGE_COPY.frame)).toBeTruthy());

    const line = (src: string) =>
      `<iframe src="${src}" title="nova on MatrixMedia" loading="lazy" ` +
      'style="width:100%;height:640px;border:0;border-radius:12px"></iframe>';
    const dark = line('https://mm.example/_mm/viewer/frame/nova');
    expect(screen.getByText(dark)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Copy the line' }));
    await waitFor(() => expect(screen.getByText('Copied.')).toBeTruthy());
    expect(writeText).toHaveBeenLastCalledWith(dark);

    fireEvent.click(screen.getByRole('radio', { name: 'Light' }));
    fireEvent.click(screen.getByRole('button', { name: 'Copy the line' }));
    await waitFor(() => expect(writeText).toHaveBeenLastCalledWith(line('https://mm.example/_mm/viewer/frame/nova?light')));
    expect(m.putMyPage).toHaveBeenCalledTimes(1);
    vi.unstubAllGlobals();
  });

  it('gives no line for a name that the proxy does not open to other sites, and none that breaks out of it', () => {
    const at = (name: string) => frameLine(`https://mm.example/_mm/viewer/creator/${encodeURIComponent(name)}`, false);
    expect(at('a=b+c')).toContain('src="https://mm.example/_mm/viewer/frame/a=b+c" title="a=b+c on MatrixMedia"');
    for (const name of ['...', 'a/b', 'a"b', '<b>', 'a b', 'нова']) expect(at(name), name).toBeNull();
  });
});

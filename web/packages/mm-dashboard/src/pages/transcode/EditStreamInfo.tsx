import { useEffect, useState } from 'react';
import {
  CreatorApiError,
  getStream,
  listCategories,
  updateStreamInfo,
  type DiscoverCategory,
  type StreamInfo,
  type StreamInfoChanges,
} from '../../api/CreatorApiClient';
import {
  STREAM_LANGUAGES,
  languageLabel,
  parseTags,
  validateTags,
  validateTitle,
} from '../../lib/streamInfoRules';

const RATE_LIMITED = 'Too many changes — try again in a minute.';
const GENERIC_ERROR = "Couldn't save changes";

/** The server's own message is shown as it is; a transport failure ("Failed
 *  to fetch") or a bare status ("HTTP 502") gets the generic copy. */
function saveError(e: unknown): string {
  if (!(e instanceof CreatorApiError)) return GENERIC_ERROR;
  if (e.status === 429) return RATE_LIMITED;
  if (e.serverMessage && e.message) return e.message;
  return GENERIC_ERROR;
}

/**
 * Edit a live stream's title, category, tags and language. Only the fields
 * the creator changed are sent, so an untouched field is never overwritten.
 */
export function EditStreamInfo({
  streamId,
  onSaved,
}: {
  streamId: string;
  onSaved: (title: string) => void;
}) {
  const [initial, setInitial] = useState<StreamInfo | null>(null);
  const [categories, setCategories] = useState<DiscoverCategory[]>([]);
  const [categoriesFailed, setCategoriesFailed] = useState(false);
  const [title, setTitle] = useState('');
  const [categoryId, setCategoryId] = useState('');
  const [tagsText, setTagsText] = useState('');
  const [language, setLanguage] = useState('');
  const [error, setError] = useState('');
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    let live = true;
    void (async () => {
      try {
        const [s, cats] = await Promise.all([
          getStream(streamId),
          listCategories().catch(() => null),
        ]);
        if (!live) return;
        setInitial(s);
        setCategories(cats ?? []);
        setCategoriesFailed(cats === null);
        setTitle(s.title ?? '');
        setCategoryId(s.category_id ?? '');
        setTagsText(s.tags.join(', '));
        setLanguage(s.language ?? '');
      } catch (e) {
        if (live) setError(e instanceof Error && e.message ? e.message : "Couldn't load stream info");
      }
    })();
    return () => {
      live = false;
    };
  }, [streamId]);

  if (!initial) {
    return error ? (
      <div role="alert" className="mm-edit-stream-error">
        {error}
      </div>
    ) : (
      <div className="loading">Loading…</div>
    );
  }

  async function save() {
    if (!initial) return;
    const trimmed = title.trim();
    const tags = parseTags(tagsText);
    const initialTags = parseTags(initial.tags.join(','));
    const changes: StreamInfoChanges = {};
    if (trimmed !== (initial.title ?? '').trim()) changes.title = trimmed;
    if (!categoriesFailed && categoryId !== (initial.category_id ?? '')) {
      changes.category_id = categoryId || null;
    }
    if (tags.join(',') !== initialTags.join(',')) changes.tags = tags;
    if (language !== (initial.language ?? '')) changes.language = language || null;
    const problem =
      (changes.title !== undefined ? validateTitle(trimmed) : null) ??
      (changes.tags !== undefined ? validateTags(tags) : null);
    if (problem) {
      setError(problem);
      return;
    }
    if (Object.keys(changes).length === 0) {
      onSaved(initial.title ?? '');
      return;
    }
    setError('');
    setSaving(true);
    try {
      const saved = await updateStreamInfo(streamId, changes);
      onSaved(saved.title ?? trimmed);
    } catch (e) {
      setError(saveError(e));
    } finally {
      setSaving(false);
    }
  }

  const id = (name: string) => `edit-stream-${streamId}-${name}`;
  return (
    <form
      data-testid={`edit-stream-info-${streamId}`}
      className="mm-edit-stream"
      onSubmit={(e) => {
        e.preventDefault();
        void save();
      }}
    >
      <label htmlFor={id('title')}>Title</label>
      <input id={id('title')} value={title} onChange={(e) => setTitle(e.target.value)} />
      <label htmlFor={id('category')}>Category</label>
      <select
        id={id('category')}
        value={categoryId}
        disabled={categoriesFailed}
        onChange={(e) => setCategoryId(e.target.value)}
      >
        <option value="">None</option>
        {categories.map((c) => (
          <option key={c.id} value={c.id}>
            {c.name}
          </option>
        ))}
      </select>
      {categoriesFailed && <div className="mm-edit-stream-error">Couldn't load categories</div>}
      <label htmlFor={id('tags')}>Tags</label>
      <input
        id={id('tags')}
        value={tagsText}
        placeholder="Up to 5, separated by commas"
        onChange={(e) => setTagsText(e.target.value)}
      />
      <label htmlFor={id('language')}>Language</label>
      <select id={id('language')} value={language} onChange={(e) => setLanguage(e.target.value)}>
        <option value="">None</option>
        {STREAM_LANGUAGES.map((code) => (
          <option key={code} value={code}>
            {languageLabel(code)}
          </option>
        ))}
      </select>
      {error && (
        <div role="alert" className="mm-edit-stream-error">
          {error}
        </div>
      )}
      <div>
        <button type="submit" className="btn btn-primary" disabled={saving}>
          Save
        </button>
      </div>
    </form>
  );
}

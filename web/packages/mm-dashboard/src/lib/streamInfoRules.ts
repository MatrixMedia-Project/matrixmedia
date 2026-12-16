/** Rules for a live stream's title, tags and language, shared by every client. */

export const MAX_TITLE_CHARS = 140;
export const MAX_TAGS = 5;
export const MAX_TAG_CHARS = 24;

/** The languages the stream pickers offer, by code. */
export const STREAM_LANGUAGES: readonly string[] = [
  'en', 'es', 'fr', 'de', 'it', 'pt', 'ru', 'uk', 'tr', 'ar', 'zh', 'ja', 'ko', 'hi',
];

/** A language's own name (`es` becomes "Español"). */
export function languageLabel(code: string): string {
  try {
    const name = new Intl.DisplayNames([code], { type: 'language' }).of(code);
    if (name) return name.charAt(0).toLocaleUpperCase(code) + name.slice(1);
  } catch {
    /* fall through to the code */
  }
  return code;
}

/** Characters (Unicode scalar values), not UTF-16 units or bytes. */
function charCount(s: string): number {
  return Array.from(s).length;
}

/** The title is trimmed and must be 1 to 140 characters; returns an error or null. */
export function validateTitle(title: string): string | null {
  const n = charCount(title.trim());
  return n >= 1 && n <= MAX_TITLE_CHARS ? null : `Title must be 1 to ${MAX_TITLE_CHARS} characters`;
}

/** Split on commas; trim, lowercase, strip leading `#`; blank entries and repeats dropped. */
export function parseTags(text: string): string[] {
  const out: string[] = [];
  for (const part of text.split(',')) {
    const tag = part.trim().replace(/^#+/, '').trim().toLowerCase();
    if (tag && !out.includes(tag)) out.push(tag);
  }
  return out;
}

/** An error for a tag list that breaks the rules, or null. */
export function validateTags(tags: string[]): string | null {
  if (tags.length > MAX_TAGS) return `Use at most ${MAX_TAGS} tags`;
  if (tags.some((t) => charCount(t) > MAX_TAG_CHARS)) {
    return `Each tag must be 1 to ${MAX_TAG_CHARS} characters`;
  }
  return null;
}

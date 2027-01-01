/**
 * The frame of a creator, `/_mm/viewer/frame/nova`, is the only address that other websites may
 * show inside their own pages. The proxy allows it by this rule (`mm-creator-frame` in
 * deploy/templates/traefik-dynamic.tmpl.yaml): change both or none.
 */
export const FRAME = /^\/_mm\/viewer\/frame\/([.]*[A-Za-z0-9_=+-][A-Za-z0-9._=+-]*)$/;

/** The player that the share button gives a line of HTML for. */
const EMBED = /^\/_mm\/viewer\/embed\/[^/;]+$/;

/** Whose frame an address is, or `null`. The proxy decodes and tidies a path before it compares. */
export function whoseFrame(pathname: string): string | null {
  try {
    return FRAME.exec(decodeURIComponent(pathname).replace(/\/{2,}/g, '/'))?.[1] ?? null;
  } catch {
    return null;
  }
}

/**
 * Whether an address may be drawn at all. Inside the page of another site only the frame and the
 * player are: proxies read unusual spellings of a path in more ways than can be listed here, and
 * one that lets a spelling through must not put a page with a sign-in there.
 */
export function mayShow(pathname: string, isInside: boolean): boolean {
  return !isInside || whoseFrame(pathname) !== null || EMBED.test(pathname);
}

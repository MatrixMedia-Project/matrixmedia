import type { ShownItem, Tier } from '../../api/creatorPage';

/** `40 minutes`, `1 hour 12 minutes`. */
export function span(secs: number): string {
  const minutes = Math.max(1, Math.round(secs / 60));
  const part = (n: number, word: string) => (n ? [`${n} ${word}${n === 1 ? '' : 's'}`] : []);
  return [...part(Math.floor(minutes / 60), 'hour'), ...part(minutes % 60, 'minute')].join(' ');
}

/** For whom something is, in the words of the page. */
export function forWhom(item: ShownItem, tiers: Tier[]): string {
  if (item.tier_level) {
    const level = item.tier_level;
    const lowest = tiers.filter((t) => t.tier_level >= level).sort((a, b) => a.tier_level - b.tier_level)[0];
    return lowest ? `For “${lowest.name}”.` : 'For people with a tier.';
  }
  return item.channel ? `For everybody in “${item.channel}”.` : 'For everybody in the channel.';
}

/** `24 December`, with the year when it is another one. */
export function day(secs: number): string {
  const then = new Date(secs * 1000);
  const isThisYear = then.getFullYear() === new Date().getFullYear();
  return then.toLocaleDateString('en-GB', { day: 'numeric', month: 'long', ...(isThisYear ? {} : { year: 'numeric' }) });
}

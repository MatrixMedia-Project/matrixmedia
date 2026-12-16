import { describe, expect, it } from 'vitest';
import { parseTags } from './streamInfoRules';

describe('parseTags', () => {
  it('removes only leading hashes, so c# keeps its hash', () => {
    expect(parseTags(' #C#, ##Music, # jazz, lo#fi, #, c# ')).toEqual(['c#', 'music', 'jazz', 'lo#fi']);
  });
});

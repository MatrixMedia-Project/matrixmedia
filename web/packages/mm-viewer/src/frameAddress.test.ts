/// <reference types="vite/client" />
import { describe, expect, it } from 'vitest';
import proxy from '../../../../deploy/templates/traefik-dynamic.tmpl.yaml?raw';
import { FRAME, mayShow, whoseFrame } from './frameAddress';

describe('the address of a frame', () => {
  it('names one creator', () => {
    for (const name of ['nova', 'No.va', 'a=b', 'a+b', '.nova', 'x..y', '_nova', 'nova-2']) {
      expect(whoseFrame(`/_mm/viewer/frame/${name}`), name).toBe(name);
      expect(whoseFrame(`/_mm/viewer/frame/${encodeURIComponent(name)}`), name).toBe(name);
    }
  });

  // The proxy lets other sites show all of these, so none of them may be another page here.
  it('is read as the proxy reads it', () => {
    for (const path of [
      '/_mm/viewer/%66rame/nova',
      '/_mm/viewer/frame//nova',
      '/_mm/viewer//frame/nova',
      '/_mm//viewer/frame/nova',
      '/_mm/viewer/frame/n%6Fva',
    ]) {
      expect(whoseFrame(path), path).toBe('nova');
    }
  });

  it('is nothing else', () => {
    for (const path of [
      '/_mm/viewer/',
      '/_mm/viewer/frame',
      '/_mm/viewer/frame/',
      '/_mm/viewer/frame/nova/',
      '/_mm/viewer/frame/nova/x',
      '/_mm/viewer/frame/..%2fcreator%2fnova',
      '/_mm/viewer/frame/nova%0a',
      '/_mm/viewer/frame/nova%20',
      '/_mm/viewer/frame/...',
      '/_mm/viewer/frame/%',
      '/_mm/viewer/creator/nova',
      '/x/_mm/viewer/frame/nova',
    ]) {
      expect(whoseFrame(path), path).toBeNull();
    }
  });

  it('and the player are all that is drawn inside another site', () => {
    const inside = (path: string) => mayShow(path, true);
    expect(['/_mm/viewer/frame/nova', '/_mm/viewer/%66rame/nova', '/_mm/viewer/embed/s1'].map(inside)).toEqual([true, true, true]);
    for (const path of [
      '/_mm/viewer/creator/nova',
      '/_mm/viewer/watch/s1',
      '/_mm/viewer/recording/r1',
      '/_mm/viewer/',
      '/_mm/viewer/;/frame/nova',
      '/_mm/viewer/frame/nova/.;',
      '/_mm/viewer/creator/..;/frame/nova',
      '/_mm/viewer/embed/..;/frame/nova',
      '/_mm/viewer/embed/..;',
    ]) {
      expect(inside(path), path).toBe(false);
      expect(mayShow(path, false), path).toBe(true);
    }
  });

  it('has the same rule in the proxy', () => {
    const rules = [...proxy.matchAll(/PathRegexp\(`([^`]*frame[^`]*)`\)/g)].map((m) => m[1]);
    // The brackets that take the name out are only needed here.
    expect(rules).toEqual([FRAME.source.replace(/\\\//g, '/').replace(/\/\((.*)\)\$$/, '/$1$')]);
  });
});

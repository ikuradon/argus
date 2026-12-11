import { describe, expect, it } from 'vitest';
import {
  GRAMMAR,
  hashFor,
  makeSaved,
  MAX_SAVED,
  normalizeSaved,
  parseImport,
  Persist,
  readHash
} from '../src/lib/storage';
import { RateGate } from '../src/lib/ratelimit';

class Mem {
  m = new Map<string, string>();
  getItem(k: string) {
    return this.m.get(k) ?? null;
  }
  setItem(k: string, v: string) {
    this.m.set(k, v);
  }
  removeItem(k: string) {
    this.m.delete(k);
  }
}

describe('saved searches and prefs (T12)', () => {
  it('stores only what was saved, with the grammar version', () => {
    const mem = new Mem();
    const p = new Persist(mem);
    const s = makeSaved('名前', '猫 OR 犬');
    expect(p.saveSaved([s])).toBe(true);
    expect(p.loadSaved().items[0]).toMatchObject({ q: '猫 OR 犬', g: GRAMMAR });
    expect([...mem.m.keys()]).toEqual(['argus.v2.saved']);
  });
  it('drops broken entries, fixes duplicate ids and caps the count', () => {
    const items = [
      { id: 'a', name: 'x', q: 'ok', g: 2 },
      { id: 'a', name: 'dup', q: 'ok2', g: 2 },
      { q: 5 },
      null,
      { name: 'n', q: '' },
      { name: 'z'.repeat(81), q: 'a' }
    ];
    const r = normalizeSaved(items);
    expect(r.items.length).toBe(2);
    expect(new Set(r.items.map((i) => i.id)).size).toBe(2);
    expect(r.dropped).toBe(4);
    expect(normalizeSaved(Array.from({ length: 150 }, (_, i) => ({ name: 'n', q: `q${i}`, g: 2 }))).items.length).toBe(
      MAX_SAVED
    );
  });
  it('marks entries without a grammar version as v1 (confirmation needed)', () => {
    expect(normalizeSaved([{ name: 'old', q: 'live:true foo' }]).items[0]?.g).toBe(1);
  });
  it('survives corrupted JSON and an unavailable store', () => {
    const mem = new Mem();
    mem.setItem('argus.v2.saved', '{oops');
    mem.setItem('argus.v2.prefs', '[1');
    expect(new Persist(mem).loadSaved().items).toEqual([]);
    expect(new Persist(mem).loadPrefs().limit).toBe(20);
    const none = new Persist(null);
    expect(none.available).toBe(false);
    expect(none.saveSaved([makeSaved('a', 'b')])).toBe(false);
  });
  it('checks import size before parsing and validates entries', () => {
    expect('error' in parseImport('x'.repeat(300 * 1024))).toBe(true);
    expect('error' in parseImport('not json')).toBe(true);
    const ok = parseImport(JSON.stringify([{ name: 'a', q: '猫', g: 2 }, { q: 1 }]));
    expect('items' in ok && ok.items.length === 1 && ok.dropped === 1).toBe(true);
  });
  it('reads only well-formed hashes', () => {
    expect(readHash(hashFor('猫 OR 犬'))).toBe('猫 OR 犬');
    expect(readHash('#q=%E0%A4%A')).toBeNull();
    expect(readHash('#q=' + 'a'.repeat(3000))).toBeNull();
    expect(readHash('#other')).toBeNull();
  });
});

describe('RateGate (T39)', () => {
  it('spends tokens, refills one per second and pauses background work after a 429', () => {
    let now = 0;
    const gate = new RateGate(3, 1, { now: () => now }, null);
    expect([gate.take('user'), gate.take('user'), gate.take('user'), gate.take('user')]).toEqual([
      true,
      true,
      true,
      false
    ]);
    expect(gate.delay('user')).toBe(1000);
    now += 1000;
    expect(gate.take('user')).toBe(true);
    gate.pause(10_000);
    now += 5000;
    expect(gate.delay('background')).toBe(5000);
    expect(gate.delay('user')).toBe(5000); // an explicit action waits for the server's pause too
  });
});

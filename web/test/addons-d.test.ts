// Add-ons D in the page: marks for prefixes and proximity, `similar:` as a one-shot relevance
// search without a count, the new CLOSED reasons, and the recent-topics answer.
import { describe, expect, it } from 'vitest';
import { PREFIX_MARK, marks, positiveTerms } from '../src/lib/content';
import { closedError } from '../src/lib/controller.svelte';
import { hasSimilar, sortOf } from '../src/lib/queryops';
import { PageError, classifyClosed } from '../src/lib/timeline';
import { readTopics, topicQuery } from '../src/lib/topics';
import type { Expr, Predicate, Proximity } from '../src/lib/types';

const pred = (predicate: Predicate): Expr => ({ type: 'predicate', predicate });
const w = (value: string): Expr => pred({ type: 'word', value });
const and = (...children: Expr[]): Expr => ({ type: 'and', children });
const proximity = (relation: Proximity['relation']): Expr =>
  pred({
    type: 'proximity',
    value: {
      left: [{ type: 'word', value: '東京' }],
      right: [
        { type: 'quote', value: 'スカイ ツリー' },
        { type: 'word', value: 'タワー' }
      ],
      relation
    }
  });

describe('marks (add-ons D)', () => {
  it('marks a prefix with the rest of its word, at word starts only', () => {
    expect(marks('Nostrich と nostr、unnostr', [PREFIX_MARK + 'nost'])).toEqual([
      { kind: 'mark', text: 'Nostrich' },
      { kind: 'text', text: ' と ' },
      { kind: 'mark', text: 'nostr' },
      { kind: 'text', text: '、unnostr' }
    ]);
  });

  it('marks both sides of a proximity, only the left of -AROUND, and the stem of a prefix', () => {
    expect(positiveTerms(and(w('猫'), proximity({ type: 'around', value: 3 })))).toEqual([
      '猫',
      '東京',
      'スカイ',
      'ツリー',
      'タワー'
    ]);
    expect(positiveTerms(proximity({ type: 'not_near', value: 3 }))).toEqual(['東京']);
    expect(positiveTerms(proximity({ type: 'before', value: null }))).toHaveLength(4);
    expect(positiveTerms(pred({ type: 'prefix', value: 'nost' }))).toEqual([PREFIX_MARK + 'nost']);
    expect(positiveTerms({ type: 'not', child: pred({ type: 'prefix', value: 'nost' }) })).toEqual([]);
  });
});

describe('similar: (add-ons D)', () => {
  const similar = pred({ type: 'similar', value: 'ab'.repeat(32) });
  it('is a relevance search unless a sort: says otherwise', () => {
    expect(hasSimilar(and(similar, w('猫')))).toBe(true);
    expect(hasSimilar(w('猫'))).toBe(false);
    expect(sortOf(similar)).toBe('relevance');
    expect(sortOf(and(similar, pred({ type: 'sort', value: 'newest' })))).toBe('newest');
    expect(sortOf(w('猫'))).toBe('newest');
  });

  it('maps its CLOSED reasons to their codes', () => {
    const code = (reason: string) => closedError(new PageError(reason, { type: 'stop', reason: 'invalid' })).code;
    expect(code('invalid: the post of similar: is not indexed or has no text')).toBe('similar_not_found');
    expect(code('unsupported: similar: is answered by a search, not a count')).toBe('unsupported_similar');
    expect(
      closedError(
        new PageError('invalid: the post of similar: is not indexed or has no text', {
          type: 'stop',
          reason: 'invalid'
        })
      ).shown.title
    ).toContain('similar:');
  });

  it('completes like relevance order, and a prefix without a live slot is said so', () => {
    expect(classifyClosed('live updates only without similar:', { eose: true })).toEqual({ type: 'complete' });
    expect(classifyClosed('live updates unavailable: prefix limit', { eose: true })).toEqual({
      type: 'complete',
      unavailable: 'prefix'
    });
    expect(classifyClosed('live updates unavailable: subscription limit', { eose: true })).toEqual({
      type: 'complete',
      unavailable: 'limit'
    });
  });
});

describe('recent topics (add-ons D)', () => {
  it('reads the answer and refuses other shapes', () => {
    const ok = { range: '24h', at: 1, sampled: 200, topics: [{ text: 'ザップ', count: 9, background: 20 }] };
    expect(readTopics(ok)).toEqual({ range: '24h', sampled: 200, topics: [{ text: 'ザップ', count: 9 }] });
    expect(readTopics({ ...ok, range: '2h' })).toBeNull();
    // a bad entry is skipped, not the whole answer
    expect(
      readTopics({ ...ok, topics: [{ text: '', count: 1 }, { text: 'x'.repeat(65), count: 3 }, ...ok.topics] })
    ).toEqual({
      range: '24h',
      sampled: 200,
      topics: [{ text: 'ザップ', count: 9 }]
    });
    expect(readTopics({ ...ok, topics: 'x' })).toBeNull();
    expect(readTopics(null)).toBeNull();
  });

  it('searches a topic as a word, quoted when the grammar would read it otherwise', () => {
    expect(topicQuery('ザップ')).toBe('ザップ');
    expect(topicQuery('OR')).toBe('"OR"');
    expect(topicQuery('nostr:')).toBe('"nostr:"');
  });
});

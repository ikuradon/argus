import { describe, expect, it } from 'vitest';
import { relativeDay, resolveDates, resolveDatesMapped } from '../src/lib/dates';

// 2024-03-03 (a Sunday) 23:59:59 JST and the Monday second after it
const SUNDAY_END = Date.UTC(2024, 2, 3, 14, 59, 59);
const MONDAY = SUNDAY_END + 1000;

describe('relative date words become JST days', () => {
  it('names a day by JST, not by UTC', () => {
    expect(relativeDay('今日', 'since', SUNDAY_END)).toBe('2024-03-03');
    expect(relativeDay('今日', 'since', MONDAY)).toBe('2024-03-04');
    expect(relativeDay('昨日', 'until', MONDAY)).toBe('2024-03-03');
    expect(relativeDay('3日前', 'since', SUNDAY_END)).toBe('2024-02-29');
    expect(relativeDay('0日前', 'until', SUNDAY_END)).toBe('2024-03-03');
    expect(relativeDay('3650日前', 'since', MONDAY)).toBe('2014-03-07');
  });

  it('takes the first day of a week for since and the last for until (Monday to Sunday)', () => {
    expect(relativeDay('今週', 'since', SUNDAY_END)).toBe('2024-02-26');
    expect(relativeDay('今週', 'until', SUNDAY_END)).toBe('2024-03-03');
    expect(relativeDay('今週', 'since', MONDAY)).toBe('2024-03-04');
    expect(relativeDay('先週', 'since', MONDAY)).toBe('2024-02-26');
    expect(relativeDay('先週', 'until', MONDAY)).toBe('2024-03-03');
  });

  it('leaves anything else alone', () => {
    for (const word of ['3651日前', '日前', '-1日前', '３日前', '2024-03-03', '明日', '今日 ']) {
      expect(relativeDay(word, 'since', MONDAY), word).toBeUndefined();
    }
  });

  it('rewrites only since:/until: values outside quotes', () => {
    const cases: [string, string][] = [
      ['猫 since:今週', '猫 since:2024-03-04'],
      ['猫 since:先週 until:先週', '猫 since:2024-02-26 until:2024-03-03'],
      ['(猫 OR until:昨日) -since:3日前', '(猫 OR until:2024-03-03) -since:2024-03-01'],
      ['猫 since:"今日"', '猫 since:2024-03-04'],
      ['"since:今日" 猫', '"since:今日" 猫'],
      ['"a \\" since:今日" 猫', '"a \\" since:今日" 猫'],
      ['猫since:今日 x-until:今日', '猫since:今日 x-until:今日'],
      ['猫 since:今日だよ since:2024-01-01', '猫 since:今日だよ since:2024-01-01'],
      // add-ons C: keys in any case are keys (the server reads SINCE: as since:)
      ['猫 SINCE:今日', '猫 since:2024-03-04'],
      ['"unclosed since:今日', '"unclosed since:今日']
    ];
    for (const [input, output] of cases) expect(resolveDates(input, MONDAY), input).toBe(output);
  });

  it('maps a position in the resolved text back to what was typed', () => {
    const typed = '猫 since:今週 kind:abc';
    const { text, back } = resolveDatesMapped(typed, MONDAY);
    expect(text).toBe('猫 since:2024-03-04 kind:abc');
    // after the rewritten term: shifted by the difference in length
    const at = text.indexOf('abc');
    expect(typed.slice(back(at), back(at + 3, true))).toBe('abc');
    // inside the rewritten term: the whole typed term
    const s = text.indexOf('2024');
    expect(typed.slice(back(s), back(s + 10, true))).toBe('since:今週');
    // before it: unchanged
    expect(back(0)).toBe(0);
    // an end right at the start of the rewritten term stays before it
    const paren = resolveDatesMapped('(since:今日', MONDAY);
    expect(paren.back(1, true)).toBe(1);
    expect(paren.back(0)).toBe(0);
  });
});

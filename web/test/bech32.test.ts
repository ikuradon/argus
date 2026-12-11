import { describe, expect, it } from 'vitest';
import { hexToNevent, hexToNpub, neventToId, npubToHex } from '../src/lib/bech32';

// Test-only key: the x-only public key of the secp256k1 private scalar 1 (the generator point).
// The npub was computed with an independent BIP-173 Bech32 implementation.
const HEX = '79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798';
const NPUB = 'npub10xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqpkge6d';

describe('bech32 (NIP-19)', () => {
  it('matches the test npub vector in both directions', () => {
    expect(hexToNpub(HEX)).toBe(NPUB);
    expect(npubToHex(NPUB)).toBe(HEX);
  });
  it('rejects bad input', () => {
    expect(hexToNpub('xyz')).toBeNull();
    expect(hexToNpub(HEX.toUpperCase())).toBeNull();
    expect(hexToNpub(HEX.slice(2))).toBeNull();
    expect(npubToHex(NPUB.slice(0, -1) + 'q')).toBeNull();
    expect(npubToHex(NPUB.toUpperCase())).toBeNull();
    expect(npubToHex('nsec1' + NPUB.slice(5))).toBeNull();
    expect(npubToHex('')).toBeNull();
    expect(npubToHex('npub1')).toBeNull();
  });
  it('round-trips nevent', () => {
    const n = hexToNevent(HEX, HEX) as string;
    expect(n.startsWith('nevent1')).toBe(true);
    expect(neventToId(n)).toBe(HEX);
    expect(hexToNevent('zz')).toBeNull();
  });
});

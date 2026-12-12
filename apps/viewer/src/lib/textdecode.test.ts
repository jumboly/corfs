import { describe, expect, it } from 'vitest';
import { completeLength, decodeText, supportedEncodings } from './textdecode';

const hex = (s: string) => Uint8Array.from(s.match(/../g)!.map((h) => parseInt(h, 16)));
// "東京都のデータ ｶﾀｶﾅ" in Shift_JIS and EUC-JP (as in src-tauri/src/preview.rs).
const SJIS = hex('938c8b9e937382cc8366815b835e20b6c0b6c5');
const EUC = hex('c5ecb5fec5d4a4cea5c7a1bca5bf208eb68ec08eb68ec5');
const TEXT = '東京都のデータ ｶﾀｶﾅ';

describe('text decoding', () => {
  it('this engine decodes the three encodings', () => {
    expect(supportedEncodings()).toEqual({ 'utf-8': true, shift_jis: true, 'euc-jp': true });
    expect(decodeText(SJIS, 'shift_jis', false)).toBe(TEXT);
    expect(decodeText(EUC, 'euc-jp', false)).toBe(TEXT);
    expect(decodeText(new TextEncoder().encode(TEXT), 'utf-8', false)).toBe(TEXT);
  });

  it('a UTF-8 BOM is not shown', () => {
    expect(decodeText(hex('efbbbf41'), 'utf-8', false)).toBe('A');
  });

  it('drops a character cut at the end of a prefix, at every cut', () => {
    const cases: [Uint8Array, 'utf-8' | 'shift_jis' | 'euc-jp'][] = [
      [new TextEncoder().encode(TEXT + '😀'), 'utf-8'],
      [SJIS, 'shift_jis'],
      [EUC, 'euc-jp'],
    ];
    for (const [bytes, enc] of cases) {
      const full = decodeText(bytes, enc, false);
      for (let cut = 0; cut <= bytes.length; cut++) {
        const shown = decodeText(bytes.subarray(0, cut), enc, true);
        // Always a prefix of the real text: no U+FFFD, no wrong half-width character.
        expect(full.startsWith(shown), `${enc} cut at ${cut}: ${JSON.stringify(shown)}`).toBe(true);
        expect(shown).not.toContain('�');
      }
    }
  });

  it('cuts exactly at the incomplete character', () => {
    expect(completeLength(hex('41e381'), 'utf-8')).toBe(1); // 'A' + 2 of 3 bytes
    expect(completeLength(hex('41e38182'), 'utf-8')).toBe(4);
    expect(completeLength(hex('f09f98'), 'utf-8')).toBe(0);
    expect(completeLength(hex('4193'), 'shift_jis')).toBe(1);
    expect(completeLength(hex('41b6'), 'shift_jis'), 'half-width katakana is one byte').toBe(2);
    expect(completeLength(hex('41c5'), 'euc-jp')).toBe(1);
    expect(completeLength(hex('418e'), 'euc-jp')).toBe(1);
    expect(completeLength(hex('418fb0'), 'euc-jp'), 'JIS X 0212 is three bytes').toBe(1);
    expect(completeLength(new Uint8Array(), 'shift_jis')).toBe(0);
  });

  it('a complete file keeps a genuinely broken end visible', () => {
    expect(decodeText(hex('4193'), 'shift_jis', false)).toBe('A�');
  });
});

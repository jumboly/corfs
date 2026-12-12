// Text previews are decoded here, in the WebView, with `TextDecoder` (WHATWG labels
// `utf-8`, `shift_jis`, `euc-jp`), from bytes fetched as octet-stream. The backend only
// says which encoding to start with (src-tauri/src/preview.rs).
import type { TextEncoding } from './api';

export const ENCODINGS: TextEncoding[] = ['utf-8', 'shift_jis', 'euc-jp'];

/**
 * Length of `bytes` without a multi-byte character cut off at the end. A preview shows
 * a prefix of the file (64 KiB), and the cut usually falls inside a character; decoding
 * the stray lead bytes would show a replacement character (or, in Shift_JIS, a wrong
 * half-width one) that is not in the file.
 */
export function completeLength(bytes: Uint8Array, enc: TextEncoding): number {
  const n = bytes.length;
  if (enc === 'utf-8') {
    // Walk back over at most 3 continuation bytes to the lead byte of the last character.
    for (let back = 1; back <= Math.min(4, n); back++) {
      const b = bytes[n - back];
      if ((b & 0xc0) === 0x80) continue; // continuation
      const need = b >= 0xf0 ? 4 : b >= 0xe0 ? 3 : b >= 0xc0 ? 2 : 1;
      return need > back ? n - back : n;
    }
    return n;
  }
  // Shift_JIS and EUC-JP cannot be read backwards (a trail byte may look like a lead),
  // so walk forward; the preview is at most 64 KiB.
  let i = 0;
  while (i < n) {
    const len = charLength(bytes[i], enc);
    if (i + len > n) return i;
    i += len;
  }
  return n;
}

function charLength(b: number, enc: TextEncoding): number {
  if (enc === 'shift_jis') return (b >= 0x81 && b <= 0x9f) || (b >= 0xe0 && b <= 0xfc) ? 2 : 1;
  // EUC-JP: SS3 (JIS X 0212) is three bytes, SS2 (half-width katakana) and JIS X 0208 two.
  if (b === 0x8f) return 3;
  if (b === 0x8e || (b >= 0xa1 && b <= 0xfe)) return 2;
  return 1;
}

/** Decodes a preview. `truncated`: `bytes` is a prefix of a longer file. */
export function decodeText(bytes: Uint8Array, enc: TextEncoding, truncated: boolean): string {
  const end = truncated ? completeLength(bytes, enc) : bytes.length;
  // Not `fatal`: a stray byte shows as U+FFFD instead of losing the whole preview.
  return new TextDecoder(enc).decode(bytes.subarray(0, end));
}

/** Whether this engine decodes the encodings above (checked once; the self-test logs it). */
export function supportedEncodings(): Record<TextEncoding, boolean> {
  const out = {} as Record<TextEncoding, boolean>;
  for (const e of ENCODINGS) {
    try {
      new TextDecoder(e);
      out[e] = true;
    } catch {
      out[e] = false;
    }
  }
  return out;
}

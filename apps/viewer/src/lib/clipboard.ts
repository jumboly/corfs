// Copy text to the clipboard with the WebView's own API.
//
// `navigator.clipboard.writeText` needs no Tauri plugin and no capability: the app runs
// in a secure context, and a write that happens during a user gesture (a key press, a
// menu click) is allowed by WebKit and Chromium. The clipboard plugin would add a Rust
// dependency and a permission for the WebView to write the clipboard at any time, which
// nothing here needs. Callers must therefore call this synchronously from the event
// handler (no `await` before it), or the gesture is gone.
export function copyText(text: string): Promise<boolean> {
  const viaApi = navigator.clipboard?.writeText?.(text);
  if (viaApi) return viaApi.then(() => true, () => legacyCopy(text));
  return Promise.resolve(legacyCopy(text));
}

/** `execCommand('copy')` on a hidden textarea: deprecated, but works in engines where
 *  the async API is missing or refuses. */
function legacyCopy(text: string): boolean {
  const ta = document.createElement('textarea');
  ta.value = text;
  ta.setAttribute('readonly', '');
  ta.className = 'clipboard-proxy';
  document.body.append(ta);
  const focused = document.activeElement as HTMLElement | null;
  ta.select();
  let ok = false;
  try {
    ok = document.execCommand('copy');
  } catch {
    ok = false;
  }
  ta.remove();
  focused?.focus();
  return ok;
}

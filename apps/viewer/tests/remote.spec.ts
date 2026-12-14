// Stage 3a against the mock backend: an archive opened by URL is browsed like a local
// one, the whole-archive scans (verify, extract, search) are disabled with the reason,
// the request counters show in the archive information, and a URL with a query string
// is never remembered.
import { expect, test, type Page } from '@playwright/test';

const shots = (name: string) => `screenshots/${name}.png`;
const rows = (page: Page) => page.getByTestId('file-row');
const REMOTE = 'https://example.com/data/remote.corfs';
const NOT_FOR_REMOTE = 'リモートのアーカイブでは使えません';

async function openUrl(page: Page, url: string) {
  await page.getByTestId('open-url-button').click();
  await page.getByTestId('url-input').fill(url);
  await page.getByTestId('url-open').click();
  await expect(page.getByTestId('url-dialog')).toBeHidden();
  await expect(page.getByTestId('remote-badge')).toBeVisible();
}

const requests = async (page: Page) => Number((await page.getByTestId('remote-requests').textContent())!.replace(/,/g, ''));

test('open by URL: errors stay in the dialog, browse, scans disabled, counters', async ({ page }) => {
  await page.goto('/');
  await page.getByTestId('open-url-button').click();
  const dlg = page.getByTestId('url-dialog');
  await expect(dlg).toBeVisible();
  await expect(page.getByTestId('url-open')).toBeDisabled();
  const input = page.getByTestId('url-input');
  await input.fill('s3://bucket/a.corfs');
  await input.press('Enter');
  await expect(page.getByTestId('url-error')).toContainText('http:// または https:// の URL');
  await input.fill('https://example.com/data/missing.corfs');
  await page.getByTestId('url-open').click();
  await expect(page.getByTestId('url-error')).toContainText('404');
  await input.fill('https://unreachable.example/a.corfs');
  await page.getByTestId('url-open').click();
  await expect(page.getByTestId('url-error')).toContainText('接続できません');
  await input.fill(`${REMOTE}#ignored`);
  await page.screenshot({ path: shots('url-dialog-light') });
  await page.getByTestId('url-open').click();
  await expect(dlg).toBeHidden();
  await expect(page.getByTestId('remote-badge')).toBeVisible();

  // Browsing as with a local archive: tree, list, preview.
  await expect(page.locator('[data-testid="tree-node"]').first()).toHaveText(/remote\.corfs/);
  await page.locator('[data-testid="tree-node"][data-path="photos"]').click();
  await rows(page).filter({ hasText: /^img1\.png/ }).first().click();
  await expect(page.getByTestId('preview')).toHaveAttribute('data-kind', 'image');

  // The scans are disabled, with the reason.
  await page.getByTestId('tools').click();
  for (const id of ['tool-verify', 'tool-extract-all', 'tool-extract-here']) {
    await expect(page.getByTestId(id)).toBeDisabled();
    await expect(page.getByTestId(id)).toContainText(NOT_FOR_REMOTE);
  }
  await expect(page.getByTestId('tool-pack')).toBeEnabled();
  await page.keyboard.press('Escape');
  await rows(page).filter({ hasText: /^album2/ }).first().click({ button: 'right' });
  await expect(page.getByTestId('menu-extract')).toBeDisabled();
  await expect(page.getByTestId('menu-copy-gdal')).toBeEnabled();
  await page.keyboard.press('Escape');
  const search = page.getByTestId('search-input');
  await expect(search).toBeDisabled();
  await expect(search).toHaveAttribute('title', NOT_FOR_REMOTE);

  // Counters in the archive information, updated while it is open.
  await page.getByTestId('info-toggle').click();
  await expect(page.getByTestId('archive-info')).toContainText(REMOTE);
  await expect(page.getByTestId('remote-requests')).not.toHaveText('—');
  const before = await requests(page);
  expect(before).toBeGreaterThan(1);
  await rows(page).filter({ hasText: /^img2\.png/ }).first().click();
  await expect.poll(() => requests(page)).toBeGreaterThan(before);
  await expect(page.getByTestId('remote-bytes')).not.toHaveText('—');
  await page.screenshot({ path: shots('remote-light') });
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.screenshot({ path: shots('remote-dark') });
  await page.emulateMedia({ colorScheme: 'light' });

  // A plain URL is remembered and reopened at the next launch, with the place.
  await expect.poll(async () => (await page.evaluate(() => window.__mock!.saved()))?.session?.path).toBe(REMOTE);
  await page.reload();
  await expect(page.getByTestId('remote-badge')).toBeVisible();
  await expect(page.getByTestId('crumb').last()).toHaveText('photos');
});

test('the toolbar offers a file or a URL; a URL with a query is never remembered', async ({ page }) => {
  await page.goto('/');
  const signed = `${REMOTE}?X-Amz-Signature=secret`;
  await openUrl(page, signed);
  await page.getByTestId('toolbar-open').click();
  await expect(page.getByTestId('open-file')).toBeVisible();
  await expect(page.getByTestId('open-url')).toBeVisible();
  await page.keyboard.press('Escape');
  // GDAL needs braces around a URL with a query (bindings/gdal/README.md).
  await page.getByTestId('info-toggle').click();
  await expect(page.getByTestId('archive-info')).toContainText(signed);
  await page.waitForTimeout(800); // longer than the settings' write delay
  const saved = await page.evaluate(() => window.__mock!.saved());
  expect(JSON.stringify(saved ?? {})).not.toContain('secret');
  await page.getByRole('button', { name: '閉じる', exact: true }).first().click();
  await expect(page.getByTestId('welcome')).toBeVisible();
  await expect(page.getByTestId('recent-item').filter({ hasText: 'remote.corfs' })).toHaveCount(0);
  // The same URL without the query is listed once opened.
  await openUrl(page, REMOTE);
  await page.getByRole('button', { name: '閉じる', exact: true }).first().click();
  await expect(page.getByTestId('recent-item').first()).toContainText('remote.corfs');
  await expect(page.getByTestId('recent-item').first()).toContainText('https://example.com/data');
});

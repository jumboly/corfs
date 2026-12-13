// A CORFS collection (several archives read as one through a manifest) against the mock
// backend: it opens like an archive (here by a drop of its `.json` manifest), is browsed
// the same way, shows that it is a collection and its row count instead of the header
// facts, and disables the whole-archive scans as for a remote archive, with the reason.
import { expect, test, type Page } from '@playwright/test';

const shots = (name: string) => `screenshots/${name}.png`;
const rows = (page: Page) => page.getByTestId('file-row');
const MANIFEST = '/Users/you/data/world.corfs.json';
const NOT_FOR_COLLECTION = 'コレクションでは使えません（全アーカイブを読むため）';

test('a collection: open by drop, browse, information, scans disabled', async ({ page }) => {
  await page.goto('/');
  await page.evaluate((p) => window.__mock!.drop([p]), MANIFEST);
  await expect(page.getByTestId('collection-badge')).toBeVisible();
  await expect(page.getByTestId('remote-badge')).toBeHidden();

  // Browsing as with an archive: tree, list, preview.
  await expect(page.locator('[data-testid="tree-node"]').first()).toHaveText(/world\.corfs\.json/);
  await page.locator('[data-testid="tree-node"][data-path="photos"]').click();
  await rows(page).filter({ hasText: /^img1\.png/ }).first().click();
  await expect(page.getByTestId('preview')).toHaveAttribute('data-kind', 'image');

  // The information block: the manifest and its rows; no header facts.
  await page.getByTestId('info-toggle').click();
  const info = page.getByTestId('archive-info');
  await expect(info).toContainText('マニフェスト');
  await expect(page.getByTestId('collection-rows')).toHaveText('12');
  await expect(page.getByTestId('index-size')).toHaveCount(0);
  await expect(info).not.toContainText('ファイル数');

  // The scans are disabled, with the reason; saving a single file still works.
  await page.getByTestId('tools').click();
  for (const id of ['tool-verify', 'tool-extract-all', 'tool-extract-here']) {
    await expect(page.getByTestId(id)).toBeDisabled();
    await expect(page.getByTestId(id)).toContainText(NOT_FOR_COLLECTION);
  }
  await expect(page.getByTestId('tool-pack')).toBeEnabled();
  await page.keyboard.press('Escape');
  await rows(page).filter({ hasText: /^img1\.png/ }).first().click({ button: 'right' });
  await expect(page.getByTestId('menu-save')).toBeEnabled();
  // No GDAL path names a collection.
  await expect(page.getByTestId('menu-copy-gdal')).toBeDisabled();
  await page.keyboard.press('Escape');
  const search = page.getByTestId('search-input');
  await expect(search).toBeDisabled();
  await expect(search).toHaveAttribute('title', NOT_FOR_COLLECTION);
  await page.screenshot({ path: shots('collection-light') });

  // Folded, the information block summarises the collection.
  await page.getByTestId('info-toggle').click();
  await expect(page.getByTestId('archive-info')).toContainText('コレクション · 12 行');
});

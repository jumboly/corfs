import { expect, test, type Page } from '@playwright/test';

const shots = (name: string) => `screenshots/${name}.png`;
const rows = (page: Page) => page.getByTestId('file-row');
const count = (page: Page) => page.getByTestId('list-count');

/** Archive content must never execute: any dialog (alert from page.html / vector.svg) fails. */
function forbidDialogs(page: Page) {
  page.on('dialog', (d) => {
    throw new Error(`unexpected dialog: ${d.message()}`);
  });
}

async function openSample(page: Page) {
  await page.goto('/');
  await page.getByTestId('open-button').click();
  await expect(page.getByTestId('archive-info')).toBeVisible();
}

async function clickTree(page: Page, path: string) {
  await page.locator(`[data-testid="tree-node"][data-path="${path}"]`).click();
}

async function clickRow(page: Page, name: string) {
  await rows(page).filter({ hasText: name }).first().click();
}

async function jump(page: Page, path: string) {
  const input = page.getByTestId('path-input');
  await input.fill(path);
  await input.press('Enter');
}

test('welcome screen, recent list with a missing entry', async ({ page }) => {
  await page.goto('/');
  await expect(page.getByTestId('welcome')).toBeVisible();
  const items = page.getByTestId('recent-item');
  await expect(items).toHaveCount(2);
  await expect(items.nth(1)).toBeDisabled();
  await expect(items.nth(1)).toContainText('見つかりません');
  await page.screenshot({ path: shots('welcome-light') });
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.screenshot({ path: shots('welcome-dark') });
});

test('open, tree, and paging to the end of a 200,000-file directory', async ({ page }) => {
  await openSample(page);
  await expect(page.getByTestId('ci-badge')).toBeVisible();
  // Root listing: files first, then directories (key order).
  await expect(rows(page).first()).toContainText('data.bin');
  await expect(count(page)).toHaveText('12 件');

  await clickTree(page, 'tiles');
  await expect(rows(page).first()).toContainText('tile_000000.pbf');
  await expect(count(page)).toHaveText('500+ 件');

  const list = page.getByTestId('file-list');
  let maxRows = 0;
  let prev = '';
  while (prev !== '200,000 件') {
    // Scroll to the end until the count moves: each step reads one more page.
    await expect
      .poll(
        async () => {
          await list.evaluate((el) => (el.scrollTop = el.scrollHeight));
          maxRows = Math.max(maxRows, await rows(page).count());
          return count(page).textContent();
        },
        { timeout: 5000, intervals: [20] },
      )
      .not.toBe(prev);
    prev = (await count(page).textContent()) ?? '';
  }
  await expect(count(page)).toHaveText('200,000 件');
  await list.evaluate((el) => (el.scrollTop = el.scrollHeight));
  await expect(rows(page).last()).toContainText('tile_199999.pbf');
  // Only the visible window is in the DOM, however long the directory.
  expect(maxRows).toBeLessThan(60);
  expect(await rows(page).count()).toBeLessThan(60);
  await page.screenshot({ path: shots('list-200k-end-light') });

  // Back to the top: evicted pages are read again.
  await list.evaluate((el) => (el.scrollTop = 0));
  await expect(rows(page).first()).toContainText('tile_000000.pbf');
});

test('directory with 5,000 subdirectories pages in the tree', async ({ page }) => {
  await openSample(page);
  await clickTree(page, 'many');
  const kids = page.locator('[data-testid="tree-node"][data-path^="many/"]');
  await expect(kids).toHaveCount(200);
  await page.getByTestId('tree-more').click();
  await expect(kids).toHaveCount(400);
  await expect(count(page)).toHaveText('500+ 件');
});

test('preview variants', async ({ page }) => {
  forbidDialogs(page);
  await openSample(page);

  await clickRow(page, 'README.txt');
  const preview = page.getByTestId('preview');
  await expect(preview).toHaveAttribute('data-kind', 'text');
  await expect(page.getByTestId('preview-body')).toContainText('CORFS サンプルアーカイブ');
  await page.screenshot({ path: shots('preview-text-light') });

  await clickRow(page, 'logo.png');
  await expect(preview).toHaveAttribute('data-kind', 'image');
  await expect(page.getByTestId('dims')).toHaveText('96 × 64');
  await page.screenshot({ path: shots('preview-image-light') });
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.screenshot({ path: shots('preview-image-dark') });
  await page.emulateMedia({ colorScheme: 'light' });

  await clickRow(page, 'data.bin');
  await expect(preview).toHaveAttribute('data-kind', 'binary');
  await expect(page.getByTestId('preview-body')).toContainText('00000000  ');
  await expect(page.getByTestId('head-only')).toBeVisible();
  await page.screenshot({ path: shots('preview-hex-light') });

  // Markup is shown as source text, never rendered or run.
  for (const name of ['page.html', 'vector.svg']) {
    await clickRow(page, name);
    await expect(preview).toHaveAttribute('data-kind', 'text');
    await expect(page.getByTestId('preview-body')).toContainText('alert');
    await expect(page.locator('[data-testid="preview"] svg, [data-testid="preview"] iframe, script[src*="blob"]')).toHaveCount(0);
  }

  await clickRow(page, 'huge.png');
  await expect(page.getByTestId('load-image')).toBeVisible();
  await expect(page.locator('[data-testid="preview"] img')).toHaveCount(0);

  await clickRow(page, 'empty.txt');
  await expect(preview).toContainText('空のファイル');

  await clickRow(page, 'README.txt');
  await page.getByTestId('save').click();
  await expect(page.getByTestId('banner')).toContainText('保存しました');
});

test('path bar: hit, miss, invalid, any case, deep path', async ({ page }) => {
  await openSample(page);

  await jump(page, '日本語/東京都/地図.txt');
  await expect(page.getByTestId('detail-path')).toHaveText('日本語/東京都/地図.txt');
  await expect(rows(page).first()).toHaveAttribute('aria-selected', 'true');
  await expect(page.locator('[data-testid="tree-node"][data-path="日本語/東京都"]')).toBeVisible();
  await page.screenshot({ path: shots('japanese-light') });

  await jump(page, 'nope/missing.txt');
  await expect(page.getByTestId('path-status')).toHaveText('見つかりません');
  await expect(page.getByTestId('path-input')).toHaveAttribute('aria-invalid', 'true');
  await page.screenshot({ path: shots('path-not-found-light') });
  await page.getByTestId('path-input').press('Escape');
  await expect(page.getByTestId('path-status')).toHaveCount(0);

  await jump(page, 'a//b');
  await expect(page.getByTestId('path-status')).toHaveText('パスの形式が正しくありません');

  // Case-insensitive archive: any case finds the file; the list shows the stored spelling.
  await jump(page, 'mixedcase/README.txt');
  await expect(page.getByTestId('path-status')).toHaveCount(0);
  await expect(rows(page).filter({ hasText: 'ReadMe.TXT' })).toHaveAttribute('aria-selected', 'true');

  // A directory: the list switches to it.
  await jump(page, '/deep/L1/L2/L3/L4/L5/L6/L7/L8/L9/L10/L11/L12/');
  await expect(rows(page).first()).toContainText('leaf.txt');
  await expect(page.locator('[data-testid="tree-node"][data-path$="/L12"]')).toBeVisible();
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.screenshot({ path: shots('deep-tree-dark') });
});

test('keyboard navigation in the list', async ({ page }) => {
  await openSample(page);
  const list = page.getByTestId('file-list');
  await list.focus();
  await page.keyboard.press('ArrowDown');
  await expect(rows(page).nth(0)).toHaveAttribute('aria-selected', 'true');
  await page.keyboard.press('End');
  // Directories come after files; the last root entry is '日本語', 'tiles' before it.
  const last = rows(page).last();
  await expect(last).toHaveAttribute('aria-selected', 'true');
  await expect(last).toContainText('日本語');
  await page.keyboard.press('ArrowUp');
  await expect(rows(page).filter({ hasText: 'tiles' })).toHaveAttribute('aria-selected', 'true');
  await page.keyboard.press('Enter');
  await expect(rows(page).first()).toContainText('tile_000000.pbf');
  await page.keyboard.press('ArrowDown');
  await page.keyboard.press('ArrowDown');
  await expect(rows(page).nth(1)).toHaveAttribute('aria-selected', 'true');
  await expect(page.getByTestId('detail-path')).toHaveText('tiles/tile_000001.pbf');
  // PageDown far enough to scroll; the selection stays in view.
  for (let i = 0; i < 5; i++) await page.keyboard.press('PageDown');
  await expect(list.locator('[aria-selected="true"]')).toBeInViewport();
  await page.keyboard.press('Backspace');
  // Back at the root with the directory we came from selected.
  await expect(rows(page).filter({ hasText: 'tiles' })).toHaveAttribute('aria-selected', 'true');
  await page.screenshot({ path: shots('keyboard-light') });
});

test('drag and drop opens; a changed archive is closed with a warning', async ({ page }) => {
  await page.goto('/');
  await page.evaluate(() => window.__mock!.hover(true));
  await expect(page.getByText('ここにドロップして開く')).toBeVisible();
  await page.screenshot({ path: shots('drop-light') });
  await page.evaluate(() => window.__mock!.drop(['/Users/you/data/sample.corfs']));
  await expect(page.getByTestId('archive-info')).toBeVisible();

  await page.evaluate(() => window.__mock!.change());
  await expect(page.getByTestId('banner')).toContainText('変更された', { timeout: 10_000 });
  await expect(page.getByTestId('welcome')).toBeVisible();
});

test('open errors are shown, not thrown', async ({ page }) => {
  await page.goto('/');
  await page.evaluate(() => window.__mock!.drop(['/Users/you/data/broken.corfs']));
  await expect(page.getByTestId('banner')).toContainText('壊れています');
  await expect(page.getByTestId('welcome')).toBeVisible();
  await page.screenshot({ path: shots('open-error-light') });
});

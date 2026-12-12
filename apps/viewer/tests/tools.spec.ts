// Stage 2b against the mock backend: the tools (pack / verify / extract) with their
// dialogs, the progress bar, cancel and results, and the name search.
import { expect, test, type Page } from '@playwright/test';

const shots = (name: string) => `screenshots/${name}.png`;

async function openSample(page: Page, query = '') {
  await page.goto(`/${query}`);
  await page.getByTestId('open-button').click();
  await expect(page.getByTestId('archive-info')).toBeVisible();
}

async function sim(page: Page, o: Record<string, unknown>) {
  await page.evaluate((x) => window.__mock!.tasks(x), o);
}

async function tool(page: Page, id: string) {
  await page.getByTestId('tools').click();
  await page.getByTestId(id).click();
}

test('pack: dialog, progress, details, success and the open prompt', async ({ page }) => {
  await page.goto('/');
  await sim(page, { tick: 120 });
  // Packing needs no open archive.
  await tool(page, 'tool-pack');
  const dlg = page.getByTestId('pack-dialog');
  await expect(dlg).toBeVisible();
  await expect(page.getByTestId('pack-start')).toBeDisabled();
  await expect(page.getByTestId('dedup-none')).toBeChecked();
  await expect(page.getByTestId('pack-ci')).not.toBeChecked();
  await page.getByTestId('pack-choose-source').click();
  await expect(page.getByTestId('pack-source')).toHaveText('/Users/you/data/tiles-src');
  await page.getByTestId('pack-choose-dest').click();
  await expect(page.getByTestId('pack-dest')).toHaveText('/Users/you/data/tiles-src.corfs');
  await page.getByTestId('dedup-archive').check();
  await page.getByTestId('pack-ci').check();
  await page.screenshot({ path: shots('pack-dialog-light') });
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.screenshot({ path: shots('pack-dialog-dark') });
  await page.emulateMedia({ colorScheme: 'light' });
  await page.getByTestId('pack-start').click();
  await expect(dlg).toBeHidden();

  const task = page.getByTestId('task-pack');
  await expect(task).toHaveAttribute('data-state', 'running');
  await expect(page.getByTestId('task-files')).toHaveText(/^[1-9][\d,]* \/ 1,500 ファイル$/);
  await expect(task.getByRole('progressbar')).toHaveAttribute('aria-valuenow', /\d+/);
  await expect(page.getByTestId('task-path')).toContainText('tiles/14/');
  await page.screenshot({ path: shots('progress-bar-light') });
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.screenshot({ path: shots('progress-bar-dark') });
  await page.emulateMedia({ colorScheme: 'light' });

  // Details while it runs.
  await page.getByTestId('task-summary').click();
  await expect(page.getByTestId('task-details-state')).toHaveText('実行中');
  await page.getByTestId('task-summary').click();
  await expect(page.getByTestId('task-details')).toBeHidden();

  // Done: the prompt with the statistics, then opening the new archive.
  const done = page.getByTestId('pack-done');
  await expect(done).toBeVisible({ timeout: 10_000 });
  await expect(done).toContainText('/Users/you/data/tiles-src.corfs');
  await expect(done).toContainText('重複として省いたファイル');
  await expect(done).toContainText('37');
  await expect(task).toHaveAttribute('data-state', 'ok');
  await expect(page.getByTestId('task-result')).toContainText('アーカイブを作成しました（1,500 ファイル');
  await page.screenshot({ path: shots('pack-done-light') });
  await page.getByTestId('pack-done-open').click();
  await expect(page.getByTestId('archive-info')).toBeVisible();
  await expect(page.getByTestId('crumb').first()).toHaveText('tiles-src.corfs');
  // The result line stays until dismissed.
  await page.getByTestId('task-dismiss').click();
  await expect(page.getByTestId('taskbar')).toBeHidden();
});

test('pack: an existing destination and a failure are shown in full', async ({ page }) => {
  await page.goto('/');
  await sim(page, { tick: 40, pickSource: '/Users/you/data/exists' });
  await tool(page, 'tool-pack');
  await page.getByTestId('pack-choose-source').click();
  await page.getByTestId('pack-choose-dest').click();
  await page.getByTestId('pack-start').click();
  await expect(page.getByTestId('pack-error')).toContainText('同じ名前のファイルが既にあります');
  await expect(page.getByTestId('pack-error')).toContainText('/Users/you/data/exists.corfs: already exists');
  // Esc closes the dialog.
  await page.keyboard.press('Escape');
  await expect(page.getByTestId('pack-dialog')).toBeHidden();

  await sim(page, { failPack: true, pickSource: '/Users/you/data/tiles-src' });
  await tool(page, 'tool-pack');
  await page.getByTestId('pack-choose-source').click();
  await page.getByTestId('pack-choose-dest').click();
  await page.getByTestId('pack-start').click();
  const task = page.getByTestId('task-pack');
  await expect(task).toHaveAttribute('data-state', 'failed', { timeout: 10_000 });
  await expect(page.getByTestId('task-result')).toContainText('作成できませんでした');
  await page.getByTestId('task-summary').click();
  await expect(page.getByTestId('task-details-error')).toHaveText(
    '/Users/you/data/tiles-src/tiles/14/link.png: not a regular file or directory (symlinks and special files are not supported)',
  );
  await page.screenshot({ path: shots('pack-failed-light') });
  await expect(page.getByTestId('pack-done')).toBeHidden();
});

test('pack: cancel from the bar; dialogs trap focus', async ({ page }) => {
  await page.goto('/');
  await sim(page, { tick: 200 });
  await tool(page, 'tool-pack');
  // Tab stays inside the dialog.
  for (let i = 0; i < 12; i++) await page.keyboard.press('Tab');
  expect(await page.evaluate(() => !!document.activeElement?.closest('[data-testid="pack-dialog"]'))).toBe(true);
  await page.getByTestId('pack-choose-source').click();
  await page.getByTestId('pack-choose-dest').click();
  await page.getByTestId('pack-start').click();
  await expect(page.getByTestId('task-pack')).toHaveAttribute('data-state', 'running');
  // A second pack is refused while the first runs.
  await tool(page, 'tool-pack');
  await page.getByTestId('pack-choose-source').click();
  await page.getByTestId('pack-choose-dest').click();
  await page.getByTestId('pack-start').click();
  await expect(page.getByTestId('pack-error')).toContainText('同じ種類の処理を実行中です');
  await page.keyboard.press('Escape');
  await page.getByTestId('task-cancel').click();
  await expect(page.getByTestId('task-pack')).toHaveAttribute('data-state', 'cancelled');
  await expect(page.getByTestId('task-result')).toHaveText('作成を中止しました');
  await expect(page.getByTestId('pack-done')).toBeHidden();
});

test('a dropped folder offers to become an archive; a dropped .corfs still opens', async ({ page }) => {
  await page.goto('/');
  await page.evaluate(() => window.__mock!.drop(['/Users/you/data/photos-2024']));
  await expect(page.getByTestId('banner')).toContainText('「photos-2024」はフォルダーです');
  await page.getByTestId('banner-action').click();
  await expect(page.getByTestId('pack-source')).toHaveText('/Users/you/data/photos-2024');
  // While a dialog is open, drops are ignored.
  await page.evaluate(() => window.__mock!.drop(['/Users/you/data/sample.corfs']));
  await expect(page.getByTestId('welcome')).toBeVisible();
  await page.keyboard.press('Escape');
  await page.evaluate(() => window.__mock!.drop(['/Users/you/data/sample.corfs']));
  await expect(page.getByTestId('archive-info')).toBeVisible();
});

test('verify: OK, corrupt with the explanation, and cancel', async ({ page }) => {
  await openSample(page);
  await sim(page, { tick: 40 });
  await tool(page, 'tool-verify');
  const task = page.getByTestId('task-verify');
  await expect(task).toHaveAttribute('data-state', 'ok', { timeout: 10_000 });
  await expect(page.getByTestId('task-result')).toContainText('問題はありません');
  await page.screenshot({ path: shots('verify-ok-light') });

  await sim(page, { corrupt: true });
  await tool(page, 'tool-verify');
  await expect(task).toHaveAttribute('data-state', 'failed', { timeout: 10_000 });
  await expect(page.getByTestId('task-result')).toContainText('index block 1534: checksum mismatch');
  await page.getByTestId('task-summary').click();
  await expect(page.getByTestId('task-details-error')).toHaveText('index block 1534: checksum mismatch');
  await expect(page.getByTestId('verify-help')).toContainText('作り直して');
  await page.screenshot({ path: shots('verify-corrupt-light') });
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.screenshot({ path: shots('verify-corrupt-dark') });
  await page.emulateMedia({ colorScheme: 'light' });
  await page.keyboard.press('Escape');

  await sim(page, { corrupt: false, tick: 300 });
  await tool(page, 'tool-verify');
  await expect(task).toHaveAttribute('data-state', 'running');
  // Browsing goes on while it runs.
  await page.locator('[data-testid="tree-node"][data-path="photos"]').click();
  await expect(page.getByTestId('list-count')).toHaveText('127 件');
  await page.getByTestId('task-cancel').click();
  await expect(task).toHaveAttribute('data-state', 'cancelled');
  await expect(page.getByTestId('task-result')).toHaveText('検証を中止しました');
});

test('extract: whole archive, a folder from the context menu, cancel cleanup', async ({ page }) => {
  await openSample(page);
  await sim(page, { tick: 40 });
  await tool(page, 'tool-extract-all');
  const dlg = page.getByTestId('extract-dialog');
  await expect(dlg).toContainText('すべて取り出す');
  await expect(page.getByTestId('extract-name')).toHaveValue('sample');
  await expect(page.getByTestId('extract-start')).toBeDisabled();
  await page.getByTestId('extract-choose').click();
  await expect(page.getByTestId('extract-target')).toHaveText('/Users/you/Desktop/sample');
  await page.screenshot({ path: shots('extract-dialog-light') });
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.screenshot({ path: shots('extract-dialog-dark') });
  await page.emulateMedia({ colorScheme: 'light' });
  await page.getByTestId('extract-start').click();
  const task = page.getByTestId('task-extract');
  await expect(task).toHaveAttribute('data-state', 'ok', { timeout: 10_000 });
  await expect(page.getByTestId('task-result')).toContainText('ファイルを取り出しました');

  // A folder via the list's context menu; cancelled: the new folder is removed.
  await sim(page, { tick: 300 });
  await page.getByTestId('file-row').filter({ hasText: '日本語' }).click({ button: 'right' });
  await page.getByTestId('menu-extract').click();
  await expect(dlg).toContainText('「日本語」を取り出す');
  await expect(page.getByTestId('extract-name')).toHaveValue('日本語');
  await page.getByTestId('extract-choose').click();
  await page.getByTestId('extract-start').click();
  await expect(task).toHaveAttribute('data-state', 'running');
  // Unknown total for a subtree: indeterminate.
  await expect(task.getByRole('progressbar')).not.toHaveAttribute('aria-valuenow', /.*/);
  await page.getByTestId('task-cancel').click();
  await expect(task).toHaveAttribute('data-state', 'cancelled');
  await expect(page.getByTestId('task-result')).toContainText('作りかけのフォルダーは削除しました');

  // Into the chosen folder itself (it existed): partial files stay, and that is said.
  await page.locator('[data-testid="tree-node"][data-path="photos"]').click({ button: 'right' });
  await page.getByTestId('menu-extract').click();
  await page.getByTestId('extract-choose').click();
  await page.getByTestId('extract-name').fill('');
  await expect(page.getByTestId('extract-target')).toHaveText('/Users/you/Desktop');
  await page.getByTestId('extract-start').click();
  await page.getByTestId('task-cancel').click();
  await expect(page.getByTestId('task-result')).toContainText('途中までのファイルを残しています');
  await page.getByTestId('task-summary').click();
  await expect(page.getByTestId('task-details-out')).toHaveText('/Users/you/Desktop');
  await page.screenshot({ path: shots('extract-cancelled-light') });
});

test('extract: the tools menu acts on the current folder; failures keep the reason', async ({ page }) => {
  await openSample(page);
  await sim(page, { tick: 30, failExtract: true });
  await page.getByTestId('tools').click();
  await expect(page.getByTestId('tool-extract-here')).toBeDisabled();
  await page.keyboard.press('Escape');
  await expect(page.getByTestId('tools')).toBeFocused();
  await page.locator('[data-testid="tree-node"][data-path="text"]').click();
  await tool(page, 'tool-extract-here');
  await expect(page.getByTestId('extract-dialog')).toContainText('「text」を取り出す');
  await page.getByTestId('extract-choose').click();
  await page.getByTestId('extract-start').click();
  await expect(page.getByTestId('task-extract')).toHaveAttribute('data-state', 'failed', { timeout: 10_000 });
  await expect(page.getByTestId('task-result')).toContainText('No space left on device');
  await expect(page.getByTestId('task-result')).toContainText('作りかけのフォルダーは削除しました');
});

test('search: substring, wildcard, scope, navigate to a result, Esc restores', async ({ page }) => {
  await openSample(page);
  await page.locator('[data-testid="tree-node"][data-path="photos"]').click();
  await page.getByTestId('file-list').focus();
  await page.keyboard.type('notes');
  await expect(page.getByTestId('detail-path')).toHaveText('photos/notes.txt');

  // ⌘F focuses the field; the default scope is this folder.
  await page.getByTestId('file-list').focus();
  await page.keyboard.press('Meta+f');
  await expect(page.getByTestId('search-input')).toBeFocused();
  await page.keyboard.type('COVER');
  await expect(page.getByTestId('search-results')).toBeVisible();
  await expect(page.getByTestId('search-count')).toHaveText('3 件');
  await expect(page.getByTestId('scope-here')).toHaveAttribute('aria-checked', 'true');
  const folders = await page.getByTestId('search-row').locator('.c-folder').allTextContents();
  expect(folders.sort()).toEqual(['photos/Album1', 'photos/album10', 'photos/album2']);

  // Wildcards: a whole-name glob.
  await page.getByTestId('search-input').fill('img?.png');
  await expect(page.getByTestId('search-count')).toHaveText('9 件');
  await page.getByTestId('search-input').fill('*.TXT');
  await expect(page.getByTestId('search-count')).toHaveText('1 件');
  // The whole archive.
  await page.getByTestId('scope-all').click();
  await expect(page.getByTestId('search-count')).toHaveText(/5,0\d\d 件$/);
  await page.getByTestId('search-input').fill('地図');
  await expect(page.getByTestId('search-count')).toHaveText('1 件');
  await expect(page.getByTestId('search-row')).toHaveAttribute('data-path', '日本語/東京都/地図.txt');
  await page.screenshot({ path: shots('search-japanese-light') });

  // Selecting previews; Esc returns to the list as it was.
  await page.getByTestId('search-row').click();
  await expect(page.getByTestId('detail-path')).toHaveText('日本語/東京都/地図.txt');
  await page.keyboard.press('Escape');
  await expect(page.getByTestId('search-results')).toBeHidden();
  await expect(page.getByTestId('file-list')).toBeVisible();
  await expect(page.getByTestId('detail-path')).toHaveText('photos/notes.txt');
  await expect(page.getByTestId('search-input')).toHaveValue('');

  // Enter on a result goes to its folder and selects it.
  await page.getByTestId('search-input').fill('leaf');
  await page.getByTestId('scope-all').click();
  await expect(page.getByTestId('search-count')).toHaveText('1 件');
  await page.getByTestId('search-input').press('ArrowDown');
  await page.keyboard.press('Enter');
  await expect(page.getByTestId('search-results')).toBeHidden();
  await expect(page.locator('[data-testid="file-row"][aria-selected="true"]')).toContainText('leaf.txt');
  await expect(page.getByTestId('crumb').last()).toHaveText('L12');
});

test('search: the cap notice, navigating into a huge folder, stop', async ({ page }) => {
  await openSample(page);
  await page.getByTestId('search-input').fill('tile_');
  await expect(page.getByTestId('search-more')).toContainText('最初の 10,000 件');
  await expect(page.getByTestId('search-count')).toHaveText('10,000 件');
  // Scrolling stays virtual.
  const list = page.getByTestId('search-list');
  await list.evaluate((el) => (el.scrollTop = el.scrollHeight));
  await expect(page.getByTestId('search-row').last()).toHaveAttribute('data-path', 'tiles/tile_009999.pbf');
  expect(await page.getByTestId('search-row').count()).toBeLessThan(60);
  await page.screenshot({ path: shots('search-cap-light') });
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.screenshot({ path: shots('search-cap-dark') });
  await page.emulateMedia({ colorScheme: 'light' });
  // Double-click: deep inside a 200,000-file folder, found by the anchored jump.
  await page.getByTestId('search-row').last().dblclick();
  await expect(page.locator('[data-testid="file-row"][aria-selected="true"]')).toContainText('tile_009999.pbf');
  await expect(page.getByTestId('anchored')).toBeVisible();

  // Stop keeps what was found so far.
  // (At the root, this folder is the whole archive: ~210,000 entries, scanned over time.)
  await page.getByTestId('search-input').fill('zzz-no-such-name');
  await page.getByTestId('search-stop').click();
  await expect(page.getByTestId('search-count')).toHaveText(/^\s*0 件$/);
  await expect(page.getByTestId('search-none')).toHaveText('途中で止めました');
  await page.getByTestId('search-close').click();
  await expect(page.getByTestId('search-results')).toBeHidden();
});

test('a running search does not change what is restored at the next launch', async ({ page }) => {
  await openSample(page);
  await page.locator('[data-testid="tree-node"][data-path="photos"]').click();
  await page.getByTestId('file-list').focus();
  await page.keyboard.type('notes');
  await expect(page.getByTestId('detail-path')).toHaveText('photos/notes.txt');
  await page.getByTestId('search-input').fill('地図');
  await page.getByTestId('scope-all').click();
  await page.getByTestId('search-row').click();
  await expect(page.getByTestId('detail-path')).toHaveText('日本語/東京都/地図.txt');
  await page.waitForTimeout(600);
  const saved = await page.evaluate(() => window.__mock!.saved());
  expect(saved?.session).toMatchObject({ dir: 'photos', select: 'notes.txt' });
});

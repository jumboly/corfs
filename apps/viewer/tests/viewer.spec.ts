import { expect, test, type Locator, type Page } from '@playwright/test';

const shots = (name: string) => `screenshots/${name}.png`;
const rows = (page: Page) => page.getByTestId('file-row');
const count = (page: Page) => page.getByTestId('list-count');
const selectedRow = (page: Page) => page.locator('[data-testid="file-row"][aria-selected="true"]');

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
  await rows(page).filter({ hasText: new RegExp(`^${name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}`) }).first().click();
}

/** Path bar: click the empty part of the breadcrumbs to edit, type, Enter. */
async function jump(page: Page, path: string) {
  const crumbs = page.getByTestId('breadcrumbs');
  if (await crumbs.isVisible()) {
    const box = (await crumbs.boundingBox())!;
    await crumbs.click({ position: { x: box.width - 6, y: box.height / 2 } });
  }
  const input = page.getByTestId('path-input');
  await input.fill(path);
  await input.press('Enter');
}

async function box(l: Locator) {
  return (await l.boundingBox())!;
}

/** Drags a splitter by (dx, dy) with the mouse. */
async function drag(page: Page, splitter: Locator, dx: number, dy: number) {
  const b = await box(splitter);
  const x = b.x + b.width / 2;
  const y = b.y + b.height / 2;
  await page.mouse.move(x, y);
  await page.mouse.down();
  for (let i = 1; i <= 5; i++) await page.mouse.move(x + (dx * i) / 5, y + (dy * i) / 5);
  await page.mouse.up();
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

test('folders first, then files; a small directory is sorted naturally', async ({ page }) => {
  await openSample(page);
  await expect(page.getByTestId('ci-badge')).toBeVisible();
  await expect(page.getByTestId('file-list')).toHaveAttribute('data-mode', 'sorted');
  const names = await rows(page).locator('.name').allTextContents();
  expect(names.slice(0, 7)).toEqual(['deep', 'many', 'mixedcase', 'photos', 'text', 'tiles', '日本語']);
  expect(names[7]).toBe('data.bin');
  await expect(count(page)).toHaveText('14 件');
  // Folders appear in the tree too, in the same order.
  const tree = await page.locator('[data-testid="tree-node"]').allTextContents();
  expect(tree.map((s) => s.trim())).toEqual(['sample.corfs', 'deep', 'many', 'mixedcase', 'photos', 'text', 'tiles', '日本語']);
  // Natural order: img2 before img10, mixed case ignored, folders first.
  await clickTree(page, 'photos');
  await expect(count(page)).toHaveText('127 件');
  const photos = await rows(page).locator('.name').allTextContents();
  expect(photos.slice(0, 8)).toEqual(['album1', 'album2', 'album10', 'alpha.png', 'beta.png', 'img1.png', 'img2.png', 'img3.png']);
});

test('open, tree, and paging to the end of a 200,000-file directory (key order)', async ({ page }) => {
  await openSample(page);
  await clickTree(page, 'tiles');
  await expect(rows(page).first()).toContainText('tile_000000.pbf');
  await expect(count(page)).toHaveText('500+ 件');
  await expect(page.getByTestId('file-list')).toHaveAttribute('data-mode', 'key');
  // Too big to sort: headers disabled, the order is named, the reason is given.
  await expect(page.getByTestId('sort-name')).toBeDisabled();
  await expect(page.getByTestId('key-order')).toHaveText('アーカイブの順');
  await expect(page.getByTestId('list-head')).toHaveAttribute('title', /100,000 件を超える/);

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
  await expect(count(page)).toHaveText('5,000 件');
});

test('sorting by each column and direction', async ({ page }) => {
  await openSample(page);
  await clickTree(page, 'photos');
  const name = page.locator('[role="columnheader"]').nth(0);
  const kind = page.locator('[role="columnheader"]').nth(1);
  const sizeH = page.locator('[role="columnheader"]').nth(2);
  await expect(name).toHaveAttribute('aria-sort', 'ascending');
  await expect(kind).toHaveAttribute('aria-sort', 'none');
  const first = () => rows(page).nth(0).locator('.name').textContent();
  const firstFile = () => rows(page).nth(3).locator('.name').textContent();

  await page.getByTestId('sort-name').click();
  await expect(name).toHaveAttribute('aria-sort', 'descending');
  await expect.poll(first).toBe('album10');
  await expect.poll(firstFile).toBe('zeta.bin');

  await page.getByTestId('sort-size').click();
  await expect(sizeH).toHaveAttribute('aria-sort', 'ascending');
  await expect(name).toHaveAttribute('aria-sort', 'none');
  await expect.poll(firstFile).toBe('notes.txt');
  // Folders stay first in every order.
  await expect(rows(page).nth(0)).toHaveAttribute('data-kind', 'dir');
  await page.getByTestId('sort-size').click();
  await expect(sizeH).toHaveAttribute('aria-sort', 'descending');
  await expect.poll(firstFile).toBe('zeta.bin');
  await page.screenshot({ path: shots('sorted-size-desc-light') });

  await page.getByTestId('sort-kind').click();
  await expect(kind).toHaveAttribute('aria-sort', 'ascending');
  await expect.poll(firstFile).toBe('zeta.bin'); // BIN < PNG < TXT
  await page.getByTestId('sort-kind').click();
  await expect.poll(firstFile).toBe('notes.txt');

  // The selection follows its entry through a re-sort.
  await page.getByTestId('sort-name').click();
  await clickRow(page, 'img7.png');
  await page.getByTestId('sort-name').click();
  await expect(selectedRow(page)).toContainText('img7.png');
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.screenshot({ path: shots('sorted-name-desc-dark') });
});

test('type-ahead in a sorted directory and in a key-order one', async ({ page }) => {
  await openSample(page);
  await clickTree(page, 'photos');
  const list = page.getByTestId('file-list');
  await list.focus();
  await page.keyboard.type('img1');
  await expect(selectedRow(page)).toContainText('img1.png');
  await page.keyboard.type('0');
  await expect(selectedRow(page)).toContainText('img10.png');
  await expect(page.getByTestId('detail-path')).toHaveText('photos/img10.png');
  // After a pause, a new prefix; case does not matter.
  await page.waitForTimeout(1100);
  await page.keyboard.type('ZE');
  await expect(selectedRow(page)).toContainText('zeta.bin');
  // No match: a quiet note, the selection stays.
  await page.waitForTimeout(1100);
  await page.keyboard.type('qq');
  await expect(page.getByTestId('typeahead-miss')).toContainText('qq');
  await expect(selectedRow(page)).toContainText('zeta.bin');

  // 200,000 files in key order: the list re-anchors at the hit instead of scanning.
  await clickTree(page, 'tiles');
  await expect(rows(page).first()).toContainText('tile_000000.pbf');
  await list.focus();
  await page.keyboard.type('tile_15');
  await expect(selectedRow(page)).toContainText('tile_150000.pbf');
  await expect(page.getByTestId('anchored')).toBeVisible();
  await expect(count(page)).toHaveText('途中から 500+ 件');
  await page.screenshot({ path: shots('typeahead-anchored-light') });
  // A hit among the loaded rows just moves there.
  await page.waitForTimeout(1100);
  await page.keyboard.type('tile_1501');
  await expect(selectedRow(page)).toContainText('tile_150100.pbf');
  await page.keyboard.press('ArrowDown');
  await expect(selectedRow(page)).toContainText('tile_150101.pbf');
  // Back to the start.
  await page.getByTestId('from-start').click();
  await expect(page.getByTestId('anchored')).toHaveCount(0);
  await expect(rows(page).first()).toContainText('tile_000000.pbf');
  await list.focus();
  await page.keyboard.type('tile_0000');
  await expect(selectedRow(page)).toContainText('tile_000000.pbf');
  await expect(page.getByTestId('anchored')).toHaveCount(0);
});

test('splitters: drag, keyboard, collapse, restore, reset', async ({ page }) => {
  await openSample(page);
  const tree = page.getByTestId('pane-tree');
  const preview = page.getByTestId('pane-preview');
  const details = page.getByTestId('pane-details');
  const sTree = page.getByTestId('splitter-tree');
  const sBottom = page.getByTestId('splitter-bottom');
  const sDetails = page.getByTestId('splitter-details');
  expect(Math.round((await box(tree)).width)).toBe(264);

  await drag(page, sTree, 100, 0);
  expect(Math.round((await box(tree)).width)).toBe(364);
  await expect(sTree).toHaveAttribute('aria-valuenow', '364');
  const prevH = (await box(preview)).height;
  await drag(page, sBottom, 0, -80);
  expect(Math.round((await box(preview)).height)).toBe(Math.round(prevH + 80));
  await drag(page, sDetails, -60, 0);
  expect(Math.round((await box(details)).width)).toBe(332);

  // Keyboard: arrows resize, Enter collapses and restores, Home collapses.
  await sTree.focus();
  await page.keyboard.press('ArrowLeft');
  await expect(sTree).toHaveAttribute('aria-valuenow', '348');
  await page.keyboard.press('Shift+ArrowRight');
  await expect(sTree).toHaveAttribute('aria-valuenow', '412');
  await page.keyboard.press('Enter');
  await expect(tree).toBeHidden();
  await expect(sTree).toHaveAttribute('aria-valuenow', '0');
  await page.keyboard.press('Enter');
  await expect(tree).toBeVisible();
  expect(Math.round((await box(tree)).width)).toBe(412);

  // Dragging to the edge collapses (snap); the toolbar button brings it back.
  await drag(page, sTree, -400, 0);
  await expect(tree).toBeHidden();
  await expect(page.getByTestId('toggle-tree')).toHaveAttribute('aria-pressed', 'false');
  await page.screenshot({ path: shots('tree-collapsed-light') });
  await page.getByTestId('toggle-tree').click();
  await expect(tree).toBeVisible();
  expect(Math.round((await box(tree)).width)).toBe(412);
  // Dragging below the minimum but above the snap threshold stops at the minimum.
  await drag(page, sTree, -(412 - 120), 0);
  expect(Math.round((await box(tree)).width)).toBe(160);

  // Double-click resets to the default.
  await sTree.dblclick();
  expect(Math.round((await box(tree)).width)).toBe(264);

  // The bottom row collapses to the window edge, and comes back by dragging.
  await drag(page, sBottom, 0, 600);
  await expect(preview).toBeHidden();
  await expect(details).toBeHidden();
  await page.screenshot({ path: shots('bottom-collapsed-light') });
  await drag(page, sBottom, 0, -200);
  await expect(preview).toBeVisible();
  await expect(details).toBeVisible();

  // Shortcuts toggle each pane.
  await page.getByTestId('file-list').focus();
  await page.keyboard.press('Meta+Shift+KeyP');
  await expect(preview).toBeHidden();
  await expect(details).toBeVisible();
  await page.keyboard.press('Meta+Alt+KeyI');
  await expect(details).toBeHidden();
  await page.keyboard.press('Meta+Control+KeyS');
  await expect(tree).toBeHidden();
  await page.screenshot({ path: shots('all-collapsed-light') });
  await page.keyboard.press('Meta+Control+KeyS');
  await page.keyboard.press('Meta+Shift+KeyP');
  await page.keyboard.press('Meta+Alt+KeyI');
  await expect(tree).toBeVisible();
  await expect(preview).toBeVisible();
  await expect(details).toBeVisible();

  // The list keeps priority when the window shrinks; the others come back after.
  await page.setViewportSize({ width: 620, height: 420 });
  const list = await box(page.getByTestId('file-list'));
  expect(list.width).toBeGreaterThanOrEqual(300);
  expect(list.height).toBeGreaterThanOrEqual(80);
  await page.setViewportSize({ width: 1200, height: 780 });
  expect(Math.round((await box(tree)).width)).toBe(264);
});

test('layout, info block and the last place persist across a reload', async ({ page }) => {
  await openSample(page);
  const tree = page.getByTestId('pane-tree');
  await drag(page, page.getByTestId('splitter-tree'), 50, 0);
  await page.getByTestId('toggle-details').click();
  // Archive information: collapsed to its header by default; opening it shows the index size.
  await expect(page.getByTestId('index-size')).toHaveCount(0);
  await page.getByTestId('info-toggle').click();
  await expect(page.getByTestId('index-size')).toHaveText('94.2 MB');
  await clickTree(page, 'photos');
  await clickRow(page, 'img3.png');
  await expect(page.getByTestId('pane-details')).toBeHidden();
  await page.waitForTimeout(700); // writes are debounced

  // No `?open`: the app reopens the last archive and place by itself.
  await page.goto('/');
  await expect(page.getByTestId('archive-info')).toBeVisible();
  expect(Math.round((await box(tree)).width)).toBe(314);
  await expect(page.getByTestId('pane-details')).toBeHidden();
  await expect(page.getByTestId('index-size')).toBeVisible();
  await expect(selectedRow(page)).toContainText('img3.png');
  await expect(page.locator('[data-testid="crumb"]').last()).toHaveText('photos');

  // The archive was replaced meanwhile: start empty, with a notice that does not block.
  await page.evaluate(() => window.__mock!.replace());
  await page.goto('/');
  await expect(page.getByTestId('banner')).toContainText('開きませんでした');
  await expect(page.getByTestId('welcome')).toBeVisible();
  await expect(page.getByTestId('open-button')).toBeEnabled();
  // The layout survived; only the place was forgotten.
  await page.getByTestId('open-button').click();
  expect(Math.round((await box(tree)).width)).toBe(314);
});

test('a command-line path wins over the last session; a missing archive is a notice', async ({ page }) => {
  await openSample(page);
  await clickTree(page, 'text');
  await page.waitForTimeout(700);
  await page.goto('/?open');
  await expect(page.locator('[data-testid="crumb"]')).toHaveCount(1); // the root
  await page.evaluate(() => window.__mock!.remove());
  await page.goto('/');
  await expect(page.getByTestId('banner')).toContainText('開きませんでした');
});

test('breadcrumbs, path editing and history', async ({ page }) => {
  await page.setViewportSize({ width: 860, height: 700 });
  await openSample(page);
  await jump(page, 'deep/L1/L2/L3/L4/L5/L6/L7/L8/L9/L10/L11/L12');
  await expect(rows(page).first()).toContainText('leaf.txt');
  // Long paths collapse in the middle.
  const more = page.getByTestId('crumb-more');
  await expect(more).toBeVisible();
  await expect(page.locator('[data-testid="crumb"]').first()).toHaveText('sample.corfs');
  await expect(page.locator('[data-testid="crumb"]').last()).toHaveText('l12');
  await page.screenshot({ path: shots('breadcrumbs-light') });
  await more.click();
  const hidden = page.getByTestId('crumb-hidden');
  await expect(hidden.first()).toHaveText('deep');
  await page.screenshot({ path: shots('breadcrumbs-menu-light') });
  await hidden.first().click();
  await expect(rows(page).first()).toContainText('l1');
  // Segments navigate.
  await page.locator('[data-testid="crumb"]').first().click();
  await expect(rows(page).first()).toContainText('deep');

  // History: back and forward with buttons and shortcuts, remembering selections.
  await clickTree(page, 'photos');
  await clickRow(page, 'img5.png');
  await clickTree(page, 'text');
  await clickRow(page, 'sjis.txt');
  await page.getByTestId('back').click();
  await expect(selectedRow(page)).toContainText('img5.png');
  await page.keyboard.press('Meta+BracketLeft');
  await expect(page.locator('[data-testid="crumb"]').last()).toHaveText('sample.corfs');
  await page.keyboard.press('Meta+BracketRight');
  await expect(selectedRow(page)).toContainText('img5.png');
  await page.getByTestId('forward').click();
  await expect(selectedRow(page)).toContainText('sjis.txt');
  await expect(page.getByTestId('forward')).toBeDisabled();

  // ⌘L edits the path; Esc cancels; Enter jumps (any case: the stored, folded path shown).
  await page.keyboard.press('Meta+KeyL');
  const input = page.getByTestId('path-input');
  await expect(input).toBeFocused();
  await expect(input).toHaveValue('text/sjis.txt');
  await input.press('Escape');
  await expect(page.getByTestId('breadcrumbs')).toBeVisible();
  await jump(page, 'MixedCase/HELLO.txt');
  await expect(page.getByTestId('detail-path')).toHaveText('mixedcase/hello.txt');
  await expect(page.locator('[data-testid="crumb"]').last()).toHaveText('mixedcase');
  await expect(selectedRow(page)).toContainText('hello.txt');
  await expect(page.locator('[data-testid="tree-node"][data-path="mixedcase"]')).toBeVisible();
});

test('path bar: miss, invalid, Japanese, deep path', async ({ page }) => {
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
  await page.getByTestId('path-input').press('Escape');

  await jump(page, '/deep/L1/L2/L3/L4/L5/L6/L7/L8/L9/L10/L11/L12/');
  await expect(rows(page).first()).toContainText('leaf.txt');
  await expect(page.locator('[data-testid="tree-node"][data-path$="/l12"]')).toBeVisible();
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.screenshot({ path: shots('deep-tree-dark') });

  // A file deep inside a 200,000-entry directory: the list is anchored at it.
  await jump(page, 'tiles/tile_123456.pbf');
  await expect(selectedRow(page)).toContainText('tile_123456.pbf');
  await expect(page.getByTestId('anchored')).toBeVisible();
});

test('copy paths from the context menu and with shortcuts', async ({ page, browserName }) => {
  await page.context().grantPermissions(['clipboard-read', 'clipboard-write']);
  await openSample(page);
  await clickTree(page, 'photos');
  const row = rows(page).filter({ hasText: 'img1.png' }).first();
  await row.click({ button: 'right' });
  await expect(page.getByTestId('menu')).toBeVisible();
  await page.screenshot({ path: shots('context-menu-light') });
  await page.getByTestId('menu-copy-path').click();
  await expect(page.getByTestId('toast')).toContainText('photos/img1.png');
  const clip = () => page.evaluate(() => navigator.clipboard.readText());
  expect(browserName).toBe('chromium');
  expect(await clip()).toBe('photos/img1.png');

  await row.click({ button: 'right' });
  await page.getByTestId('menu-copy-gdal').click();
  expect(await clip()).toBe('/vsicorfs//Users/you/data/sample.corfs/photos/img1.png');

  // Keyboard: the menu key, then arrows and Enter; Esc closes and returns focus.
  await page.getByTestId('file-list').focus();
  await page.keyboard.press('Shift+F10');
  await expect(page.getByTestId('menu')).toBeVisible();
  await page.keyboard.press('Escape');
  await expect(page.getByTestId('menu')).toHaveCount(0);
  await expect(page.getByTestId('file-list')).toBeFocused();

  await clickRow(page, 'img2.png');
  await page.keyboard.press('Meta+Alt+KeyC');
  await expect.poll(clip).toBe('photos/img2.png');
  await page.keyboard.press('Meta+Alt+Shift+KeyC');
  await expect.poll(clip).toBe('/vsicorfs//Users/you/data/sample.corfs/photos/img2.png');
  // A folder, and nothing selected (the directory shown).
  await clickTree(page, 'mixedcase');
  await page.keyboard.press('Meta+Alt+KeyC');
  await expect.poll(clip).toBe('mixedcase');
});

test('Quick Look: Space opens, arrows move through files, Esc closes', async ({ page }) => {
  forbidDialogs(page);
  await openSample(page);
  await clickTree(page, 'photos');
  await clickRow(page, 'img1.png');
  await page.keyboard.press('Space');
  const ql = page.getByTestId('quicklook');
  await expect(ql).toBeVisible();
  await expect(ql.locator('header .name')).toHaveText('img1.png');
  await expect(ql.locator('img')).toBeVisible();
  await page.screenshot({ path: shots('quicklook-light') });
  await page.keyboard.press('ArrowRight');
  await expect(ql.locator('header .name')).toHaveText('img2.png');
  await page.keyboard.press('ArrowDown');
  await expect(ql.locator('header .name')).toHaveText('img3.png');
  for (let i = 0; i < 4; i++) await page.keyboard.press('ArrowLeft');
  // Stops at the first file: folders are not stepped into.
  await expect(ql.locator('header .name')).toHaveText('alpha.png');
  await page.keyboard.press('ArrowUp');
  await expect(ql.locator('header .name')).toHaveText('alpha.png');
  await page.keyboard.press('Escape');
  await expect(ql).toHaveCount(0);
  await expect(page.getByTestId('file-list')).toBeFocused();
  await expect(selectedRow(page)).toContainText('alpha.png');
  // Text in Quick Look, closed with Space. (Reached by type-ahead: the row is off-screen;
  // Space right after typing would belong to the typed prefix.)
  await page.keyboard.type('notes');
  await expect(selectedRow(page)).toContainText('notes.txt');
  await page.waitForTimeout(1100);
  await page.keyboard.press('Space');
  await expect(ql.getByTestId('preview-body')).toBeVisible();
  await expect(ql).toBeVisible();
  await page.keyboard.press('Space');
  await expect(ql).toHaveCount(0);
  // Space on a folder does nothing.
  await page.keyboard.press('Home');
  await page.keyboard.press('ArrowDown');
  await expect(selectedRow(page)).toContainText('album2');
  await page.keyboard.press('Space');
  await expect(ql).toHaveCount(0);
});

test('text encodings: Shift_JIS detected, EUC-JP by hand, a cut character dropped', async ({ page }) => {
  await openSample(page);
  await clickTree(page, 'text');
  const body = page.getByTestId('preview-body');
  const enc = page.getByTestId('encoding');

  await clickRow(page, 'sjis.txt');
  await expect(body).toContainText('東京都の地図データ（ダミー）');
  await expect(body).toContainText('ｶﾀｶﾅ');
  await expect(enc.locator('option').first()).toHaveText('自動（Shift_JIS）');
  await page.screenshot({ path: shots('preview-sjis-light') });

  // EUC-JP is never chosen automatically; the user switches by hand.
  await clickRow(page, 'euc-jp.txt');
  await expect(body).not.toContainText('東京都');
  await enc.selectOption('euc-jp');
  await expect(body).toContainText('東京都の地図データ（ダミー）');
  await expect(body).toContainText('ｶﾀｶﾅ');
  // The choice stays for this session, for the next file too...
  await clickRow(page, 'sjis.txt');
  await expect(enc).toHaveValue('euc-jp');
  await expect(body).not.toContainText('東京都');
  // ...until set back to automatic.
  await enc.selectOption('auto');
  await expect(body).toContainText('東京都');

  // Over 64 KiB, cut right after a lead byte: no replacement character at the end.
  await clickRow(page, 'long-sjis.txt');
  await expect(page.getByTestId('head-only')).toBeVisible();
  const text = (await body.textContent()) ?? '';
  expect(text.startsWith('x東京都')).toBe(true);
  expect(text).not.toContain('�');
  // The 64 KiB prefix ends with the lead byte of 'ー'; the text stops just before it.
  expect(text.endsWith('東京都の地図デ')).toBe(true);

  await clickRow(page, 'utf8-bom.txt');
  await expect(body).toContainText('BOM 付きの UTF-8 です。');
  expect(((await body.textContent()) ?? '').startsWith('BOM')).toBe(true);
});

test('preview variants and details', async ({ page }) => {
  forbidDialogs(page);
  await openSample(page);

  await clickRow(page, 'readme.txt');
  const preview = page.getByTestId('preview');
  await expect(preview).toHaveAttribute('data-kind', 'text');
  await expect(page.getByTestId('preview-body')).toContainText('CORFS サンプルアーカイブ');
  await expect(page.getByTestId('detail-offset')).toContainText('0x');
  await expect(page.getByTestId('detail-crc')).toHaveText(/^[0-9A-F]{8}$/);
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

  await clickRow(page, 'readme.txt');
  await page.getByTestId('save').click();
  await expect(page.getByTestId('banner')).toContainText('保存しました');
});

test('keyboard navigation in the list', async ({ page }) => {
  await openSample(page);
  const list = page.getByTestId('file-list');
  // The archive info shows before the listing has loaded, and an arrow key on an
  // empty list moves nothing; wait for the rows so the key is not lost.
  await expect(rows(page).first()).toBeVisible();
  await list.focus();
  await page.keyboard.press('ArrowDown');
  await expect(rows(page).nth(0)).toHaveAttribute('aria-selected', 'true');
  await expect(rows(page).nth(0)).toContainText('deep');
  await page.keyboard.press('End');
  const last = rows(page).last();
  await expect(last).toHaveAttribute('aria-selected', 'true');
  await expect(last).toContainText('vector.svg');
  await page.keyboard.press('Home');
  await page.keyboard.type('til');
  await expect(selectedRow(page)).toContainText('tiles');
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

test('arrow keys pressed while the list loads act once it has', async ({ page }) => {
  await page.goto('/');
  await page.evaluate(() => window.__mock!.holdListing(true));
  await page.getByTestId('open-button').click();
  await expect(page.getByTestId('loading-row')).toBeVisible();
  await page.getByTestId('file-list').focus();
  // Each press counts, in order, as typed characters do for type-ahead.
  await page.keyboard.press('ArrowDown');
  await page.keyboard.press('ArrowDown');
  await expect(selectedRow(page)).toHaveCount(0);
  await page.evaluate(() => window.__mock!.holdListing(false));
  await expect(rows(page).nth(1)).toHaveAttribute('aria-selected', 'true');
  await expect(rows(page).nth(1)).toContainText('many');
  await expect(page.getByTestId('detail-path')).toHaveText('many');
  await expect(selectedRow(page)).toHaveCount(1);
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

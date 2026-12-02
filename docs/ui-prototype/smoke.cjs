const assert = require('node:assert/strict');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { chromium } = require('playwright');

(async () => {
  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH });
  try {
    const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
    page.setDefaultTimeout(3000);
    const errors = [];
    page.on('pageerror', (error) => errors.push(error.message));
    page.on('console', (message) => { if (message.type() === 'error') errors.push(message.text()); });
    await page.route(/^https?:/, (route) => {
      errors.push(`Unexpected network request: ${route.request().url()}`);
      return route.abort();
    });
    await page.goto(pathToFileURL(path.join(__dirname, 'index.html')).href);
    assert.deepEqual(await page.locator('[data-lane]').evaluateAll((lanes) => lanes.map((lane) => lane.dataset.lane)),
      ['needs-you', 'in-review', 'working', 'ready']);
    const board = page.getByRole('region', { name: 'Ticket table' });
    const drawer = page.getByRole('complementary', { name: 'Inspection drawer' });
    const terminal = page.getByRole('region', { name: 'Terminal output' });
    const diff = page.getByRole('region', { name: 'Git diff' });
    const boxes = await Promise.all([board.boundingBox(), drawer.boundingBox(), terminal.boundingBox(), diff.boundingBox()]);
    assert.ok(Math.abs(boxes[0].width / (boxes[0].width + boxes[1].width) - 0.45) < 0.01);
    assert.ok(Math.abs(boxes[2].height / (boxes[2].height + boxes[3].height) - 0.55) < 0.01);
    assert.equal(await page.locator('header').first().evaluate((node) => node.offsetHeight), 48);
    assert.equal(await page.locator('#status-footer').evaluate((node) => node.offsetHeight), 28);
    assert.equal(await page.locator('body').evaluate((node) => getComputedStyle(node).backgroundColor), 'rgb(9, 9, 11)');
    assert.equal(await terminal.evaluate((node) => getComputedStyle(node).backgroundColor), 'rgb(5, 5, 7)');
    assert.match(await terminal.innerText(), /Allow running/);
    const usage = page.getByRole('complementary', { name: 'Agent usage' });
    assert.equal(await usage.isVisible(), true);
    assert.ok((await usage.boundingBox()).x >= boxes[1].x + boxes[1].width - 1);
    assert.match(await usage.innerText(), /238,000/);
    assert.match(await usage.innerText(), /\$1\.4800/);
    const codex = usage.getByRole('button', { name: /T-104/ });
    assert.match(await codex.innerText(), /20,000 input · 4,000 output/);
    assert.match(await codex.innerText(), /\$0\.0800/);
    assert.match(await codex.innerText(), /Subagent of T-101/);
    assert.match(await codex.innerText(), /Context usage\s+14\.4%\s+18,400 \/ 128,000 tokens/);
    const lead = usage.getByRole('button', { name: /T-101.*Claude Code/ });
    assert.match(await lead.innerText(), /Context usage\s+86%\s+86,000 \/ 100,000 tokens\s+Near limit/);
    assert.equal(await codex.getAttribute('aria-current'), 'true');

    const boardDivider = page.getByRole('separator', { name: 'Ticket table width' });
    const usageDivider = page.getByRole('separator', { name: 'Agent usage width' });
    const originalBoard = (await board.boundingBox()).width;
    const originalUsage = (await usage.boundingBox()).width;
    await boardDivider.focus();
    await page.keyboard.press('ArrowRight');
    assert.ok((await board.boundingBox()).width > originalBoard + 10);
    const divider = await usageDivider.boundingBox();
    await page.mouse.move(divider.x + divider.width / 2, divider.y + 25);
    await page.mouse.down();
    await page.mouse.move(divider.x - 80, divider.y + 25, { steps: 5 });
    await page.mouse.up();
    const resizedUsage = (await usage.boundingBox()).width;
    const resizedBoard = (await board.boundingBox()).width;
    assert.ok(resizedUsage > originalUsage + 50);
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), 1440);
    await page.reload();
    assert.ok(Math.abs((await usage.boundingBox()).width - resizedUsage) < 2);
    assert.ok(Math.abs((await board.boundingBox()).width - resizedBoard) < 2);
    await usageDivider.dblclick();
    await boardDivider.dblclick();
    assert.ok(Math.abs((await usage.boundingBox()).width - originalUsage) < 2);
    assert.ok(Math.abs((await board.boundingBox()).width - originalBoard) < 2);

    await usage.getByRole('button', { name: /T-101.*Claude Code/ }).click();
    assert.match(await terminal.innerText(), /tenant-aware/);
    await codex.click();
    await diff.getByRole('button', { name: /win_job\.rs/ }).click();
    assert.match(await diff.innerText(), /job\.close/);
    if (process.env.SCREENSHOT_PATH) await page.screenshot({ path: process.env.SCREENSHOT_PATH });

    await page.getByRole('button', { name: 'Terminal', exact: true }).click();
    assert.equal(await diff.isVisible(), false);
    await page.getByRole('button', { name: 'Git Diff', exact: true }).click();
    assert.equal(await terminal.isVisible(), false);
    await page.getByRole('button', { name: 'Split View', exact: true }).click();
    await board.getByRole('button', { name: /^T-103/ }).click();
    assert.match(await terminal.innerText(), /14\/18/);
    assert.match(await diff.innerText(), /forward_auth/);
    await page.getByRole('button', { name: 'Close inspection drawer' }).click();
    assert.equal(await drawer.isVisible(), false);
    assert.equal(await boardDivider.isVisible(), false);
    assert.ok(Math.abs((await usage.boundingBox()).width - originalUsage) < 2);
    await page.keyboard.press('Enter');
    assert.equal(await drawer.isVisible(), true);
    await page.keyboard.press('i');
    assert.match(await drawer.innerText(), /PASSTHROUGH PTY/);
    await page.keyboard.press('Escape');
    assert.equal(await drawer.isVisible(), true);
    await page.keyboard.press('Control+Space');
    assert.match(await drawer.innerText(), /NORMAL MODE/);
    await page.keyboard.press('k');
    assert.match(await drawer.innerText(), /T-104/);
    const needsYou = page.locator('[data-lane="needs-you"]');
    await needsYou.getByRole('button', { name: /Reject/ }).click();
    assert.match(await terminal.innerText(), /Permission denied/);
    await needsYou.getByRole('button', { name: 'Reply' }).click();
    const reply = page.getByRole('dialog', { name: 'Reply to T-104' });
    await reply.getByRole('textbox').fill('Please retry with the smaller test suite.');
    await reply.getByRole('button', { name: 'Save mock message' }).click();
    assert.match(await terminal.innerText(), /Please retry with the smaller test suite/);
    await needsYou.getByRole('button', { name: /Approve/ }).click();
    assert.equal(await page.locator('[data-lane="needs-you"] [data-ticket]').count(), 0);
    assert.equal(await page.locator('[data-lane="in-review"] [data-ticket]').count(), 2);
    assert.match(await terminal.innerText(), /Approval sent/);
    const reviewSummary = page.locator('[data-lane="in-review"] > summary');
    await reviewSummary.click();
    assert.equal(await board.getByRole('button', { name: /^T-104/ }).isVisible(), false);
    await reviewSummary.click();

    await page.getByRole('button', { name: /New Ticket/ }).click();
    const modal = page.getByRole('dialog', { name: 'New ticket' });
    assert.equal(await modal.isVisible(), true);
    assert.equal(await modal.getByLabel('Harness').locator('option').count(), 4);
    assert.equal(await modal.getByLabel('Mode').locator('option').count(), 2);
    await modal.getByLabel('Parent ticket').selectOption('T-101');
    await modal.getByLabel('Task prompt').fill('Example task <b>not markup</b>');
    await modal.getByRole('button', { name: 'Create demo ticket' }).click();
    assert.equal(await modal.isVisible(), false);
    assert.match(await page.getByRole('status').innerText(), /No agent was launched/);
    assert.match(await board.locator('[data-lane="working"] [data-ticket="T-105"]').innerText(), /Example task <b>not markup<\/b>/);
    assert.match(await usage.getByRole('button', { name: /T-105/ }).innerText(), /Subagent of T-101/);
    await drawer.getByRole('button', { name: 'Run Verify' }).click();
    assert.equal(await board.locator('[data-lane="in-review"] [data-ticket="T-105"]').count(), 1);
    await drawer.getByRole('button', { name: 'Mark verified' }).click();
    assert.equal(await board.locator('[data-lane="ready"] [data-ticket="T-105"]').count(), 1);
    await drawer.getByRole('button', { name: 'Merge & Prune' }).click();
    assert.equal(await board.locator('[data-ticket="T-105"]').count(), 0);
    assert.match(await page.getByRole('status').innerText(), /No Git operation ran/);
    await page.getByRole('button', { name: 'Demo guide' }).click();
    const guide = page.getByRole('dialog', { name: 'Demo guide' });
    assert.match(await guide.innerText(), /Switch workspace/);
    await guide.getByRole('button', { name: 'Close' }).click();
    await page.keyboard.press('Control+k');
    const palette = page.getByRole('dialog', { name: 'Jump to ticket' });
    await palette.getByRole('searchbox').fill('T-102');
    await palette.getByRole('button', { name: /T-102/ }).click();
    assert.match(await drawer.innerText(), /T-102/);

    const workspace = board.getByRole('combobox', { name: 'Workspace' });
    assert.equal(await workspace.inputValue(), 'sports-feed');
    await workspace.selectOption('control-plane');
    assert.match(await page.locator('header').first().innerText(), /control-plane/);
    assert.match(await page.locator('header').first().innerText(), /develop/);
    assert.equal(await board.getByRole('button', { name: /^T-104/ }).count(), 0);
    assert.match(await drawer.innerText(), /T-201/);
    assert.match(await terminal.innerText(), /deploy history/);
    assert.match(await usage.innerText(), /T-202/);
    assert.doesNotMatch(await usage.innerText(), /T-104/);
    await page.keyboard.press('Control+k');
    await palette.getByRole('searchbox').fill('T-104');
    assert.match(await palette.innerText(), /No matching tickets/);
    await page.keyboard.press('Escape');
    await usage.getByRole('button', { name: /T-202/ }).click();
    await workspace.selectOption('sports-feed');
    assert.match(await drawer.innerText(), /T-102/);
    assert.equal(await board.locator('[data-lane="in-review"] [data-ticket="T-104"]').count(), 1);
    await workspace.selectOption('control-plane');
    assert.match(await drawer.innerText(), /T-202/);
    await workspace.selectOption('sports-feed');

    for (const width of [1440, 768, 375]) {
      await page.setViewportSize({ width, height: 900 });
      assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), width);
    }
    assert.equal(await usage.isVisible(), false);
    assert.equal(await boardDivider.isVisible(), false);
    assert.equal(await usageDivider.isVisible(), false);
    await page.getByRole('button', { name: 'Agent usage' }).click();
    assert.equal(await usage.isVisible(), true);
    await page.getByRole('button', { name: 'Close agent usage' }).click();
    assert.equal(await usage.isVisible(), false);
    assert.deepEqual(errors, []);
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.addScriptTag({ path: require.resolve('axe-core/axe.min.js') });
    for (const state of ['board and drawer', 'new ticket dialog']) {
      if (state === 'new ticket dialog') await page.getByRole('button', { name: /New Ticket/ }).click();
      const { violations } = await page.evaluate(() => window.axe.run());
      assert.deepEqual(violations.map(({ id, nodes }) => [id, nodes.map((node) => node.target)]), [], state);
    }
    assert.deepEqual(errors, []);
    await modal.getByRole('button', { name: 'Cancel' }).click();
    await page.getByRole('button', { name: 'Demo guide' }).click();
    await Promise.all([
      page.waitForEvent('load'),
      guide.getByRole('button', { name: 'Reset demo data' }).click(),
    ]);
    assert.equal(await workspace.inputValue(), 'sports-feed');
    assert.equal(await needsYou.locator('[data-ticket="T-104"]').count(), 1);
    console.log('AFM-7 browser smoke passed');
  } finally {
    await browser.close();
  }
})().catch((error) => { console.error(error); process.exitCode = 1; });

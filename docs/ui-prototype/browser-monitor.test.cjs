const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { pathToFileURL } = require('node:url');
const { chromium } = require('playwright');
const { installContextMonitoring } = require('./browser-monitor.cjs');

async function waitFor(finding, message) {
  const deadline = Date.now() + 3000;
  while (!finding() && Date.now() < deadline) await new Promise((resolve) => setTimeout(resolve, 25));
  assert.ok(finding(), message);
}

(async () => {
  const fixtureDir = fs.mkdtempSync(path.join(os.tmpdir(), 'afm-97-browser-monitor-'));
  const fixturePath = path.join(fixtureDir, 'fixture.html');
  fs.writeFileSync(fixturePath, `<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width"><script>
    if (innerWidth === 768) console.error('benign tablet fixture error');
    if (innerWidth === 375) fetch('https://example.invalid/afm-97-benign-fixture').catch(() => {});
  </script>`);

  const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH });
  try {
    const findings = [];
    const tabletContext = await browser.newContext({ viewport: { width: 768, height: 900 } });
    await installContextMonitoring(tabletContext, findings, 'tablet fixture');
    const tablet = await tabletContext.newPage();
    await tablet.goto(pathToFileURL(fixturePath).href);
    await waitFor(
      () => findings.some((finding) => finding.includes('tablet fixture') && finding.includes('benign tablet fixture error')),
      `tablet console error was not collected:\n${findings.join('\n')}`,
    );
    await tabletContext.close();

    const mobileContext = await browser.newContext({
      viewport: { width: 375, height: 812 },
      isMobile: true,
      hasTouch: true,
    });
    await installContextMonitoring(mobileContext, findings, 'mobile fixture');
    const mobile = await mobileContext.newPage();
    await mobile.goto(pathToFileURL(fixturePath).href);
    await waitFor(
      () => findings.some((finding) => finding.includes('mobile fixture') && finding.includes('https://example.invalid/afm-97-benign-fixture')),
      `mobile network request was not collected:\n${findings.join('\n')}`,
    );
    await mobileContext.close();
  } finally {
    await browser.close();
    fs.rmSync(fixtureDir, { recursive: true, force: true });
  }
  console.log('AFM-97 browser monitoring regression passed');
})().catch((error) => { console.error(error); process.exitCode = 1; });

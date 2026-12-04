function describePage(page) {
  if (!page) return 'no page';
  const viewport = page.viewportSize();
  const size = viewport ? `${viewport.width}x${viewport.height}` : 'unknown viewport';
  return `${size} ${page.url() || 'about:blank'}`;
}

async function installContextMonitoring(context, findings, contextLabel) {
  const monitoredPages = new WeakSet();
  const record = (page, kind, detail) => {
    findings.push(`[${contextLabel}; ${describePage(page)}] ${kind}: ${detail}`);
  };
  const monitorPage = (page) => {
    if (monitoredPages.has(page)) return;
    monitoredPages.add(page);
    page.on('pageerror', (error) => record(page, 'page error', error.message));
    page.on('console', (message) => {
      if (message.type() === 'error') record(page, 'console error', message.text());
    });
  };

  for (const page of context.pages()) monitorPage(page);
  context.on('page', monitorPage);
  await context.route(/^https?:/, async (route) => {
    const request = route.request();
    let page;
    try {
      page = request.frame().page();
    } catch {
      page = undefined;
    }
    record(page, 'unexpected network request', request.url());
    await route.abort();
  });
}

module.exports = { installContextMonitoring };

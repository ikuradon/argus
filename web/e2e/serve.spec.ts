import { expect, searchBox, test } from './fixtures';

// Delivery of the embedded UI through the proxy that stands in for Traefik (T20-T24).
test.describe('embedded delivery (T20 T21 T22 T23 T24)', () => {
  test('index: security headers, revalidation, and the assets it references', async ({ app, request }) => {
    const r = await request.get(`${app.origin}/`, { headers: { accept: 'text/html', 'accept-encoding': 'identity' } });
    expect(r.status()).toBe(200);
    const h = r.headers();
    expect(h['content-type']).toBe('text/html; charset=utf-8');
    expect(h['cache-control']).toBe('no-cache');
    expect(h['vary']).toBe('Accept, Accept-Encoding');
    expect(h['x-content-type-options']).toBe('nosniff');
    expect(h['content-security-policy']).toContain("script-src 'self'");
    expect(h['content-security-policy']).toMatch(/connect-src 'self' ws:\/\/localhost:\d+;/);
    expect(h['content-security-policy']).not.toContain('unsafe');
    expect(h['referrer-policy']).toBe('no-referrer');
    const html = await r.text();
    const assets = [...html.matchAll(/(?:src|href)="(\/assets\/[^"]+)"/g)].map((m) => m[1]);
    expect(assets.length).toBe(2);
    for (const a of assets) {
      const x = await request.get(`${app.origin}${a}`, { headers: { 'accept-encoding': 'identity' } });
      expect(x.status()).toBe(200);
      expect(x.headers()['cache-control']).toBe('public, max-age=31536000, immutable');
      expect(x.headers()['content-type']).toMatch(/^(text\/javascript|text\/css); charset=utf-8$/);
      expect(x.headers()['vary']).toBe('Accept-Encoding');
    }
    const again = await request.get(`${app.origin}/`, {
      headers: { accept: 'text/html', 'if-none-match': h['etag'] as string, 'accept-encoding': 'identity' }
    });
    expect(again.status()).toBe(304);
  });

  test('compression is negotiated per representation and ETags differ', async ({ app, stack }) => {
    const get = (enc: string, extra: Record<string, string> = {}, path = '/favicon.svg') =>
      fetch(`${stack.direct}${path}`, {
        headers: { accept: 'text/html', 'accept-encoding': enc, 'x-forwarded-for': '10.1.1.1', ...extra }
      });
    const identity = await get('identity');
    const br = await get('br, gzip');
    const gz = await get('gzip;q=1, br;q=0.1');
    expect(br.headers.get('content-encoding')).toBe('br');
    expect(gz.headers.get('content-encoding')).toBe('gzip');
    expect(identity.headers.get('content-encoding')).toBeNull();
    const tags = new Set([identity.headers.get('etag'), br.headers.get('etag'), gz.headers.get('etag')]);
    expect(tags.size).toBe(3);
    expect(Buffer.from(await identity.arrayBuffer()).toString()).toContain('<svg');
    // another representation's ETag does not validate this one
    const mixed = await get('br', { 'if-none-match': gz.headers.get('etag') as string });
    expect(mixed.status).toBe(200);
    const none = await get('identity;q=0, br;q=0, gzip;q=0');
    expect(none.status).toBe(406);
    expect(none.headers.get('cache-control')).toBe('no-store');
    // with a public origin the page carries absolute link-preview tags and is its one
    // uncompressed representation
    const page = await get('br, gzip', {}, '/');
    expect(page.headers.get('content-encoding')).toBeNull();
    const html = Buffer.from(await page.arrayBuffer()).toString();
    expect(html).toContain('<div id="app">');
    // the configured public origin (the stack sets http://localhost:<proxy port>), not the request Host
    expect(html).toContain(`<meta property="og:image" content="http://localhost:${stack.proxyPort}/og.jpg" />`);
    expect((await get('identity;q=0', {}, '/')).status).toBe(406);
    for (const [path, mime, corp] of [
      ['/og.jpg', 'image/jpeg', 'cross-origin'],
      ['/apple-touch-icon.png', 'image/png', 'same-origin']
    ] as const) {
      const r = await fetch(`${app.origin}${path}`);
      expect(r.status, path).toBe(200);
      expect(r.headers.get('content-type')).toBe(mime);
      expect(r.headers.get('cross-origin-resource-policy'), path).toBe(corp);
    }
  });

  test('unknown paths are 404 (never the HTML), NIP-11 and API keep no-store, HEAD is 405', async ({ app, stack }) => {
    for (const path of [
      '/nope',
      '/index.html',
      '/stats.html',
      '/stats/',
      '/assets/missing.js',
      '/api/unknown',
      '/assets/',
      '/app.js'
    ]) {
      const r = await fetch(`${app.origin}${path}`, { headers: { accept: 'text/html' } });
      expect(r.status, path).toBe(404);
      expect(r.headers.get('cache-control')).toBe('no-store');
      expect(await r.text()).not.toContain('<html');
    }
    const nip11 = await fetch(`${app.origin}/`, { headers: { accept: 'application/nostr+json' } });
    expect(nip11.status).toBe(200);
    expect(nip11.headers.get('cache-control')).toBe('no-store');
    expect(
      ((await nip11.json()) as { limitation: { search_live_opt_in: boolean } }).limitation.search_live_opt_in
    ).toBe(false);
    const search = await fetch(`${app.origin}/api/search`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ q: '猫', limit: 1 })
    });
    expect(search.status).toBe(200);
    expect(search.headers.get('cache-control')).toBe('no-store');
    expect(
      (await fetch(`${stack.direct}/`, { method: 'HEAD', headers: { 'x-forwarded-for': '10.1.1.2' } })).status
    ).toBe(405);
    expect(
      (await fetch(`${stack.direct}/`, { method: 'POST', headers: { 'x-forwarded-for': '10.1.1.2' } })).status
    ).toBe(405);
  });

  test('a full session makes no external request and no CSP violation', async ({ page, app }) => {
    const origins = new Set<string>();
    const wsOrigins = new Set<string>();
    page.on('request', (r) => origins.add(new URL(r.url()).origin));
    page.on('websocket', (w) => wsOrigins.add(new URL(w.url()).origin));
    await page.addInitScript(() => {
      (window as unknown as { __csp: string[] }).__csp = [];
      document.addEventListener('securitypolicyviolation', (e) =>
        (window as unknown as { __csp: string[] }).__csp.push(`${e.violatedDirective} ${e.blockedURI}`)
      );
    });
    const errors: string[] = [];
    page.on('pageerror', (e) => errors.push(e.message));
    await app.goto(page, '', { names: true }); // the author-name socket is part of the session
    await searchBox(page).fill('猫 OR 犬');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    await page.getByTestId('live-switch').check();
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
    await page.getByTestId('result-item').first().click();
    await expect(page.getByTestId('detail')).toBeVisible();
    await page.keyboard.press('Escape');
    // exact origins: HTTP only to the page's own origin, WebSocket only to the same host and port
    expect([...origins]).toEqual([app.origin]);
    expect([...wsOrigins]).toEqual([app.origin.replace(/^http:/, 'ws:')]);
    expect(await page.evaluate(() => (window as unknown as { __csp: string[] }).__csp)).toEqual([]);
    expect(errors).toEqual([]);
  });

  test('the explicit public origin reaches the WebSocket under connect-src (not only via self)', async ({
    page,
    stack
  }) => {
    await page.goto(`${stack.origin}/`);
    // newest order is a REQ: the search itself opens the socket
    const ws = page.waitForEvent('websocket');
    await searchBox(page).fill('猫');
    await searchBox(page).press('Enter');
    await expect(page.getByTestId('results')).toBeVisible();
    expect((await ws).url()).toBe(`ws://localhost:${stack.proxyPort}/`);
    await expect(page.getByTestId('live-state')).toHaveAttribute('data-state', 'live');
  });

  test('THIRD_PARTY.txt lists the bundled library with its license', async ({ app }) => {
    const r = await fetch(`${app.origin}/THIRD_PARTY.txt`);
    expect(r.status).toBe(200);
    expect(await r.text()).toMatch(/svelte@[\d.]+ \(MIT\)/);
  });
});

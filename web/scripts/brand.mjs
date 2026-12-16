// Renders the PNG brand files from brand/logo.svg with the dev-time Playwright Chromium:
// public/apple-touch-icon.png (180 px, full bleed: iOS rounds the corners itself) and
// public/og.jpg (1200x630 link preview). Run by hand after a logo change (`npm run brand`) and
// commit the output; the build never renders anything, so it stays reproducible and offline.
import { chromium } from '@playwright/test';
import { copyFileSync, readFileSync } from 'node:fs';

const web = new URL('../', import.meta.url).pathname;
const logo = readFileSync(`${web}brand/logo.svg`, 'utf8');
// the same mark without the rounded corners, for the touch icon
const square = logo.replace(/<rect([^>]*?) rx="[^"]*"/, '<rect$1');
const page = (body, css) =>
  `<!doctype html><html lang="ja"><meta charset="utf-8"><style>html,body{margin:0}${css}</style>${body}</html>`;

const browser = await chromium.launch();
try {
  const p = await browser.newPage({ viewport: { width: 180, height: 180 } });
  await p.setContent(page(square.replace('<svg ', '<svg width="180" height="180" '), 'svg{display:block}'));
  await p.screenshot({ path: `${web}public/apple-touch-icon.png`, omitBackground: false });

  await p.setViewportSize({ width: 1200, height: 630 });
  await p.setContent(
    page(
      `<main><div class="mark">${logo.replace('<svg ', '<svg width="200" height="200" ')}</div>
       <h1>Argus</h1><p>Nostr を、日本語で検索。</p>
       <ul><li>語・フレーズ</li><li>投稿者</li><li>期間</li><li>ハッシュタグ</li><li>リアルタイム</li></ul></main>`,
      `main{width:1200px;height:630px;box-sizing:border-box;padding:96px 110px;color:#fff;
        font-family:system-ui,'Noto Sans JP','Noto Sans CJK JP',sans-serif;position:relative;overflow:hidden;
        background:radial-gradient(900px 600px at 95% 0%,#f5a83a66,transparent 60%),
          radial-gradient(700px 500px at 0% 100%,#139c99,transparent 70%),linear-gradient(135deg,#0b4f51,#062628)}
       .mark{position:absolute;right:110px;top:150px;filter:drop-shadow(0 24px 48px #0008)}
       h1{font-size:120px;line-height:1;margin:40px 0 18px;letter-spacing:-2px}
       p{font-size:46px;margin:0;opacity:.92;font-weight:600}
       ul{list-style:none;padding:0;margin:56px 0 0;display:flex;gap:14px}
       li{font-size:26px;padding:8px 22px;border-radius:999px;background:#ffffff1f;border:1px solid #ffffff33}`
    )
  );
  await p.screenshot({ path: `${web}public/og.jpg`, type: 'jpeg', quality: 84 });
} finally {
  await browser.close();
}
// tabs show the favicon at 16 CSS px, where B's thin ring and small dots blur: brand/logo-16.svg is
// the same composition (central eye ringed by six) with larger dots and a thicker ring
copyFileSync(`${web}brand/logo-16.svg`, `${web}public/favicon.svg`);
console.log('wrote public/favicon.svg, public/apple-touch-icon.png, public/og.jpg');

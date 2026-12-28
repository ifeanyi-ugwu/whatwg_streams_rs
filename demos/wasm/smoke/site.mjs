// Runs every demo of a served gallery once, to the end: `node site.mjs <url>`.
// BROWSER is `chrome` (the installed one, the default), `firefox` or `webkit`. The other two have to
// be installed first: `npx playwright-core install firefox webkit`.
//
// `run.mjs` covers failures and cancels, which it injects with its own server, and compares the
// output with the input. This one checks that each demo's output is there.

import assert from 'node:assert/strict';
import { chromium, firefox, webkit } from 'playwright-core';

const site = new URL(process.argv[2] ?? 'http://localhost:8080/gallery/www/');
if (!site.pathname.endsWith('/')) site.pathname += '/';

const name = process.env.BROWSER ?? 'chrome';
const engines = {
  chrome: () => chromium.launch(process.env.CHROME_PATH
    ? { executablePath: process.env.CHROME_PATH } : { channel: 'chrome' }),
  firefox: () => firefox.launch(),
  webkit: () => webkit.launch(),
};
if (!engines[name]) throw new Error(`BROWSER is ${name}, not one of ${Object.keys(engines)}`);

const response = await fetch(new URL('demos.json', site));
if (!response.ok) throw new Error(`demos.json: HTTP ${response.status}`);
const demos = await response.json();

const count = (page, selector) => page.locator(selector).count();

/** Each picture of the output has loaded, and there are `least` of them or more. */
const pictures = least => async page => {
  const widths = await page.locator('#output img')
    .evaluateAll(images => images.map(image => image.naturalWidth));
  assert.ok(widths.length >= least && widths.every(width => width > 0), `picture widths ${widths}`);
};
const atLeast = (selector, least) => async page => {
  const found = await count(page, selector);
  assert.ok(found >= least, `${found} of ${selector}`);
};
const exactly = (selector, expected) => async page =>
  assert.equal(await count(page, selector), expected, selector);

// What a finished demo has to show.
const shows = {
  'append-child': exactly('#output tr td:first-child', 696),
  'streaming-element': exactly('#output tr', 697),
  'streaming-element-backpressure': exactly('#output tr', 697),
  'strings-transform-stream': atLeast('#output p:not(:empty)', 1000),
  'simple-pump': pictures(2),
  'simple-random-stream': atLeast('#output li', 4),
  'simple-tee-example': atLeast('#output li', 6),
  'simple-writer': exactly('#output li', 14),
  'png-transform-stream': async page => {
    await pictures(1)(page);
    await atLeast('#output td:text-is("Closed")', 2)(page);
  },
  'grayscale-png': pictures(2),
  'fetch-progress': pictures(1),
  'service-worker': async page => assert.equal(
    await page.frameLocator('#output iframe').locator('#end').textContent({ timeout: 5000 }),
    '696 commits'),
  'tee-modes': async page => {
    const most = await page.locator('#output tr:last-child td').nth(2).textContent();
    assert.ok(Number(most) > 8, `SpecCompliant buffered ${most}`);
  },
  'queue-gauge': async page => {
    const [, counts, sink] = await page.locator('#output p').allTextContents();
    assert.match(counts, /^40 accepted, [1-9]\d* waits for room, least room 0$/);
    assert.match(sink, /^40 written/);
  },
};

const browser = await engines[name]();
let failed = 0;

/** A page of its own for `body`, which fails on a page error or a file that does not arrive. */
async function check(what, body) {
  const page = await browser.newPage();
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  // The site has no icon, and a browser asks the host for one by itself.
  const ours = url => url.startsWith(site.origin) && !url.endsWith('/favicon.ico');
  page.on('response', response => {
    if (response.status() >= 400 && ours(response.url())) {
      errors.push(`HTTP ${response.status()} ${response.url()}`);
    }
  });
  try {
    await body(page);
    assert.deepEqual(errors, [], 'errors on the page');
    console.log(`ok   ${what}`);
  } catch (error) {
    failed += 1;
    console.log(`FAIL ${what}\n${[error.message, ...errors].join('\n')}`);
  } finally {
    await page.close();
  }
}

await check('index', async page => {
  await page.goto(site.href, { waitUntil: 'networkidle' });
  for (const demo of demos) {
    assert.equal(await count(page, `a[href="${demo.id}/"]`), 1, `the link to ${demo.id}`);
  }
});

for (const demo of demos) {
  await check(demo.id, async page => {
    assert.ok(shows[demo.id], `${demo.id} is in demos.json and has no check`);
    const status = page.locator('#status');
    const reaches = async (states, timeout) => {
      await page.locator(states.map(state => `#status[data-state="${state}"]`).join(', '))
        .waitFor({ timeout });
      return status.getAttribute('data-state');
    };
    await page.goto(new URL(`${demo.id}/`, site).href);
    if (await reaches(['ready', 'failed'], 30_000) !== 'ready') {
      throw new Error(await status.textContent());
    }
    await page.click('#start');
    // The random string demos run until they are told to stop.
    const stop = page.getByRole('button', { name: 'Stop string generation' });
    if (demo.id.startsWith('simple-random') || demo.id.startsWith('simple-tee')) {
      await page.locator('#output li').nth(1).waitFor();
      await stop.click();
    }
    if (await reaches(['done', 'failed', 'crashed'], 90_000) !== 'done') {
      throw new Error(await status.textContent());
    }
    await shows[demo.id](page);
    // The page fetches its source on the side, and a short demo can finish first.
    await page.locator('details pre', { hasText: demo.run }).waitFor({ state: 'attached' });
  });
}

await browser.close();
const checks = demos.length + 1;
console.log(`${checks - failed} of ${checks} checks passed in ${name} at ${site.href}`);
process.exitCode = failed || !demos.length ? 1 : 0;

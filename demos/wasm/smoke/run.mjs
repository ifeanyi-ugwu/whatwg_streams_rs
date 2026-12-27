// Drives every demo of the gallery in Chrome. Build first with ../build.sh, then `npm test`.
// Set CHROME_PATH to use a browser other than the installed Google Chrome.

import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { extname, join, normalize } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright-core';

const root = fileURLToPath(new URL('../gallery/www', import.meta.url));
const types = {
  '.html': 'text/html; charset=utf-8', '.js': 'text/javascript', '.css': 'text/css',
  '.wasm': 'application/wasm', '.json': 'application/json', '.rs': 'text/plain; charset=utf-8',
};

// A check replaces how one path is served, to fail or slow it on purpose.
const overrides = new Map();

const server = createServer(async (request, response) => {
  let path = normalize(decodeURIComponent(new URL(request.url, 'http://localhost').pathname));
  if (path.endsWith('/')) path += 'index.html';
  try {
    const body = await readFile(join(root, path));
    const override = overrides.get(path);
    const type = { 'content-type': types[extname(path)] ?? 'application/octet-stream' };
    if (override) return override(response, body, type);
    response.writeHead(200, type).end(body);
  } catch {
    response.writeHead(404).end();
  }
});
await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
const origin = `http://127.0.0.1:${server.address().port}`;

/** Sends `body` in pieces of `size` bytes, `delay` ms apart. `state.closedEarly` counts hang-ups. */
const inPieces = (size, delay, state = {}) => (response, body, type) => {
  response.writeHead(200, type);
  let sent = 0;
  const timer = setInterval(() => {
    if (sent >= body.length) return response.end();
    response.write(body.subarray(sent, sent += size));
  }, delay);
  response.on('close', () => {
    clearInterval(timer);
    if (sent < body.length) state.closedEarly = (state.closedEarly ?? 0) + 1;
  });
};

const status = async (page, state) => {
  await page.locator(`#status[data-state="${state}"]`).waitFor({ timeout: 20_000 });
  return page.locator('#status').textContent();
};
const wait = ms => new Promise(resolve => setTimeout(resolve, ms));

const checks = {
  async 'append-child'(page, open) {
    const data = '/assets/commits.json';
    const file = await readFile(join(root, data), 'utf8');
    const expected = file.split('\n').filter(Boolean).map(line => {
      const { hash, date, author, subject } = JSON.parse(line);
      return [hash, date, author, subject];
    });
    const table = () => page.locator('#output tr').evaluateAll(rows =>
      rows.slice(1).map(row => [...row.cells].map(cell => cell.textContent)));
    const rows = () => page.locator('#output tr td:first-child').count();
    const run = async state => {
      await open();
      await page.click('#start');
      return status(page, state);
    };

    await run('done');
    assert.equal(expected.length, 696);
    assert.deepEqual(await table(), expected);
    assert.equal(await page.isDisabled('#start'), true, 'Start stays off until Reset');
    await page.click('#reset');
    await status(page, 'ready');
    assert.equal(await page.locator('#output > *').count(), 0, 'Reset empties the output');
    await page.click('#start');
    await status(page, 'done');
    assert.equal(await rows(), 696);

    const server = {};
    overrides.set(data, inPieces(2000, 50, server));
    await open();
    await page.click('#start');
    await page.locator('#output td').first().waitFor();
    await page.click('#cancel');
    await status(page, 'cancelled');
    const shown = await rows();
    assert.ok(shown > 0 && shown < 696, `cancelled with ${shown} rows`);
    await wait(300);
    assert.equal(await rows(), shown, 'no row arrives after a cancel');
    assert.equal(server.closedEarly, 1, 'the download is closed');

    await page.click('#reset');
    await status(page, 'ready');
    await page.click('#start');
    await page.locator('#output td').first().waitFor();
    await page.click('#reset');
    await status(page, 'ready');
    await wait(300);
    assert.equal(await page.locator('#output > *').count(), 0, 'Reset empties a run');
    assert.equal(server.closedEarly, 2, 'Reset closes the download');

    // Writes of 3 bytes, so that the two and four byte characters arrive in parts.
    const wide = { hash: 'é', date: '🎉', author: 'ü@', subject: 'split — characters' };
    overrides.set(data, (response, _, type) =>
      inPieces(3, 5)(response, Buffer.from(JSON.stringify(wide)), type));
    await run('done');
    assert.deepEqual(await table(), [Object.values(wide)]);

    overrides.set(data, response => response.writeHead(404).end('not here'));
    assert.match(await run('failed'), /HTTP 404/);

    overrides.set(data, (response, body, type) =>
      response.writeHead(200, type).end(`${body.subarray(0, body.indexOf('\n') + 1)}{oops\n`));
    assert.match(await run('failed'), /^Failed: .*line 1 column/);

    overrides.set(data, (response, body, type) => {
      response.writeHead(200, { ...type, 'content-length': body.length });
      // Cut after a whole line, so that only the lost connection can fail the run.
      response.write(body.subarray(0, body.indexOf('\n', 5000) + 1));
      setTimeout(() => response.destroy(), 200);
    });
    assert.match(await run('failed'), /^Failed: /);
    assert.ok(await rows() > 0, 'rows that arrived are kept');
  },
};

const browser = await chromium.launch(
  process.env.CHROME_PATH ? { executablePath: process.env.CHROME_PATH } : { channel: 'chrome' });
const demos = JSON.parse(await readFile(join(root, 'demos.json'), 'utf8'));
let failed = 0;

const test = async (name, body) => {
  overrides.clear();
  const page = await browser.newPage();
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  try {
    await body(page);
    assert.deepEqual(errors, [], 'errors on the page');
    console.log(`ok   ${name}`);
  } catch (error) {
    failed += 1;
    console.log(`FAIL ${name}\n${error.stack}`);
  } finally {
    await page.close();
  }
};

await test('index', async page => {
  await page.goto(`${origin}/`);
  for (const demo of demos) {
    await page.locator(`a[href="${demo.id}/"]`).waitFor({ timeout: 5000 });
  }
});

for (const demo of demos) {
  await test(demo.id, async page => {
    const check = checks[demo.id];
    assert.ok(check, `${demo.id} is in demos.json and has no check`);
    const open = async () => {
      await page.goto(`${origin}/${demo.id}/`);
      await status(page, 'ready');
    };
    await open();
    assert.equal(await page.getAttribute('nav a:nth-child(2)', 'href'), demo.upstream);
    await page.locator('details pre', { hasText: demo.run }).waitFor({ state: 'attached' });
    await check(page, open);
  });
}

await test('a panic is shown as a crash', async page => {
  await page.goto(`${origin}/${demos[0].id}/`);
  await status(page, 'ready');
  await page.evaluate(async () => {
    const wasm = await import('../pkg/gallery.js');
    try { wasm.crash(); } catch { /* the trap that ends the call */ }
  });
  assert.match(await status(page, 'crashed'), /reload the page: panicked at .*asked for/s);
  assert.equal(await page.isDisabled('#start'), true);
});

await browser.close();
server.close();
server.closeAllConnections();
process.exitCode = failed ? 1 : 0;

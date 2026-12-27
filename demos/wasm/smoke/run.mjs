// Drives every demo of the gallery in Chrome. Build first with ../build.sh, then `npm test`.
// Set CHROME_PATH to use a browser other than the installed Google Chrome.

import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { extname, join, normalize } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright-core';

// Served from demos/wasm, as the README says to, so that a path which climbs out of the
// gallery's folder fails here too.
const served = fileURLToPath(new URL('..', import.meta.url));
const base = '/gallery/www';
const root = join(served, base);
const types = {
  '.html': 'text/html; charset=utf-8', '.js': 'text/javascript', '.css': 'text/css',
  '.wasm': 'application/wasm', '.json': 'application/json', '.rs': 'text/plain; charset=utf-8',
  '.txt': 'text/plain; charset=utf-8', '.png': 'image/png', '.md': 'text/plain; charset=utf-8',
};

// A check replaces how one path is served, to fail or slow it on purpose.
const overrides = new Map();

const server = createServer(async (request, response) => {
  let path = normalize(decodeURIComponent(new URL(request.url, 'http://localhost').pathname));
  if (path.endsWith('/')) path += 'index.html';
  try {
    const body = await readFile(join(served, path));
    const override = overrides.get(path.replace(base, ''));
    const type = { 'content-type': types[extname(path)] ?? 'application/octet-stream' };
    if (override) return override(response, body, type);
    response.writeHead(200, type).end(body);
  } catch {
    response.writeHead(404).end();
  }
});
await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
const origin = `http://127.0.0.1:${server.address().port}${base}`;

/** Sends `body` in pieces of `size` bytes, `delay` ms apart. `state.closedEarly` counts hang-ups. */
const inPieces = (size, delay, state = {}) => (response, body, type) => {
  response.writeHead(200, type);
  let sent = 0;
  const timer = setInterval(() => {
    if (sent >= body.length) return response.end();
    response.write(body.subarray(sent, sent += size));
  }, delay);
  response.on('finish', () => { state.finished = true; });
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
const count = (page, selector) => page.locator(selector).count();

/** Starts, cancels once something shows, and checks that nothing more arrives. */
async function cancelPartway(page, open, data, selector, total) {
  const server = {};
  overrides.set(data, inPieces(2000, 50, server));
  await open();
  await page.click('#start');
  await page.locator(selector).first().waitFor();
  await page.click('#cancel');
  await status(page, 'cancelled');
  const shown = await count(page, selector);
  assert.ok(shown > 0 && shown < total, `cancelled with ${shown} of ${total}`);
  await wait(300);
  assert.equal(await count(page, selector), shown, 'nothing arrives after a cancel');
  assert.equal(server.closedEarly, 1, 'the download is closed');
  assert.equal(await count(page, 'iframe'), 0, 'no parser is left behind');

  // Reset during a run ends it, and the next run is whole.
  await page.click('#reset');
  await status(page, 'ready');
  await page.click('#start');
  await page.locator(selector).first().waitFor();
  await page.click('#reset');
  await status(page, 'ready');
  await wait(300);
  assert.equal(await page.locator('#output > *').count(), 0, 'Reset empties a run');
  assert.equal(server.closedEarly, 2, 'Reset closes the download');
  assert.equal(await count(page, 'iframe'), 0, 'Reset leaves no parser behind');
  overrides.clear();
  await page.click('#start');
  await status(page, 'done');
  assert.equal(await count(page, selector), total);
}

async function failsOn404(page, open, data) {
  overrides.set(data, response => response.writeHead(404).end('not here'));
  await open();
  await page.click('#start');
  assert.match(await status(page, 'failed'), /HTTP 404/);
  overrides.clear();
}

const commits = '/assets/commits.include';
const cells = rows => rows.map(row => [...row.cells].map(cell => cell.textContent.trim()));

/** The table the file holds, parsed in one go, to compare the streamed one with. */
const expectedCells = async page => page.evaluate(async cellsOf => {
  const html = await (await fetch('../assets/commits.include')).text();
  const parsed = new DOMParser().parseFromString(html, 'text/html');
  return [...parsed.querySelectorAll('tr')].map(row =>
    [...row.cells].map(cell => cell.textContent.trim()));
});

async function wholeTable(page) {
  const expected = await expectedCells(page);
  assert.equal(expected.length, 697);
  assert.deepEqual(await page.locator('#output tr').evaluateAll(cells), expected);
  assert.equal(await count(page, 'iframe'), 0, 'the parser is removed');
}

// Frames that come only when the test asks for them, or freely once `frames.free` is set.
const holdFrames = () => {
  const real = window.requestAnimationFrame.bind(window);
  // Records how much each `document.write` of a parser's iframe is given.
  const writes = [];
  const property = Object.getOwnPropertyDescriptor(HTMLIFrameElement.prototype, 'contentDocument');
  Object.defineProperty(HTMLIFrameElement.prototype, 'contentDocument', {
    ...property,
    get() {
      const document = property.get.call(this);
      if (document && !document.recorded) {
        document.recorded = true;
        const write = document.write;
        document.write = text => { writes.push(text.length); write.call(document, text); };
      }
      return document;
    },
  });
  window.frames_ = {
    writes,
    free: false,
    held: [],
    release() { for (const callback of this.held.splice(0)) real(callback); },
  };
  window.requestAnimationFrame = callback =>
    window.frames_.free ? real(callback) : window.frames_.held.push(callback);
};

/** The pixels of a picture, as a data URL drawn from it. */
const pixels = image => {
  const canvas = document.createElement('canvas');
  canvas.width = image.naturalWidth;
  canvas.height = image.naturalHeight;
  canvas.getContext('2d').drawImage(image, 0, 0);
  return [image.naturalWidth, image.naturalHeight, canvas.toDataURL()];
};

/** Starts a random strings demo and waits until `count` strings have been made. */
async function generate(page, open, count) {
  await open();
  await page.click('#start');
  await page.locator('#output ul').first().locator('li').nth(count - 1).waitFor();
}

const texts = list => list.locator('li').allTextContents();

/** The lines a reader of `chunks` lists. */
const readLines = chunks => chunks.map((chunk, index) =>
  `Read ${8 * (index + 1)} characters so far. Current chunk = ${chunk}`);

async function cancelledRandom(page, open, afterwards) {
  await generate(page, open, 1);
  await page.click('#cancel');
  await status(page, 'cancelled');
  const lists = () => page.locator('#output li').count();
  const shown = await lists();
  await wait(1500);
  assert.equal(await lists(), shown, `no string is made after ${afterwards}`);
}

/** Reset during a run, a Cancel in the same task as Start, and a second whole run. */
async function restartsRandom(page, open) {
  await generate(page, open, 1);
  await page.click('#reset');
  await status(page, 'ready');
  assert.equal(await page.locator('#output > *').count(), 0);

  await page.evaluate(() => {
    document.getElementById('start').click();
    document.getElementById('cancel').click();
  });
  await status(page, 'cancelled');
  await page.click('#reset');
  await status(page, 'ready');

  const began = Date.now();
  await page.click('#start');
  await page.locator('#output ul').first().locator('li').nth(1).waitFor();
  assert.ok(Date.now() - began >= 1800, 'a string a second');
  await page.getByRole('button', { name: 'Stop string generation' }).click();
  await status(page, 'done');
}

const checks = {
  async 'simple-pump'(page, open) {
    const data = '/assets/tortoise.png';
    const copy = page.locator('#output img[alt="Tortoise copy"]');
    await open();
    await page.click('#start');
    await status(page, 'done');
    const first = page.locator('#output img').first();
    await first.evaluate(image => image.decode());
    const original = await first.evaluate(pixels);
    assert.ok(original[0] > 0, 'the original loaded');
    assert.deepEqual(await copy.evaluate(pixels), original);
    assert.equal(await copy.evaluate(image => fetch(image.src).then(() => 'kept', () => 'revoked')),
      'revoked');

    // Only the `fetch` that is pumped, not the request for the original picture.
    const onFetch = override => overrides.set(data, (response, body, type) =>
      response.req.headers['sec-fetch-dest'] === 'empty'
        ? override(response, body, type)
        : response.writeHead(200, type).end(body));
    const fails = async (override, message) => {
      onFetch(override);
      await open();
      await page.click('#start');
      assert.match(await status(page, 'failed'), message);
      assert.equal(await copy.count(), 0);
    };
    await fails(response => response.writeHead(404).end('not here'), /HTTP 404/);
    await fails((response, body, type) => {
      response.writeHead(200, { ...type, 'content-length': body.length });
      response.write(body.subarray(0, 5000));
      setTimeout(() => response.destroy(), 200);
    }, /^Failed: /);
    await fails((response, body, type) =>
      response.writeHead(200, type).end(body.subarray(0, 20)), /not a picture/);

    const server = {};
    onFetch(inPieces(500, 100, server));
    await open();
    await page.click('#start');
    await wait(500);
    await page.click('#cancel');
    await status(page, 'cancelled');
    await wait(300);
    assert.equal(server.closedEarly, 1, 'the download is closed');
    assert.equal(await copy.count(), 0);
  },

  async 'simple-random-stream'(page, open) {
    const input = page.locator('#output ul').nth(0);
    const read = page.locator('#output ul').nth(1);
    await generate(page, open, 2);
    assert.equal(await read.locator('li').count(), 0, 'nothing is read before Stop');
    await page.getByRole('button', { name: 'Stop string generation' }).click();
    await status(page, 'done');
    const made = await texts(input);
    assert.ok(made.every(string => string.length === 8), `${made}`);
    assert.ok(new Set(made).size > 1, 'the strings differ');
    assert.deepEqual(await texts(read), readLines(made));
    assert.equal(await page.locator('#output > p').textContent(), made.join(''));
    await wait(1500);
    assert.deepEqual(await texts(input), made, 'no string is made after Stop');
    await page.click('#reset');
    await status(page, 'ready');

    await cancelledRandom(page, open, 'Cancel');
    assert.equal(await read.locator('li').count(), 0);
    await restartsRandom(page, open);
  },

  async 'simple-tee-example'(page, open) {
    const list = index => page.locator('#output ul').nth(index);
    await generate(page, open, 2);
    // Which branch each line went to, in the order the lines were added.
    await page.evaluate(() => {
      window.order = [];
      const [, ...branches] = document.querySelectorAll('#output ul');
      branches.forEach((branch, index) => new MutationObserver(records =>
        records.forEach(() => window.order.push(index)))
        .observe(branch, { childList: true }));
    });
    await page.getByRole('button', { name: 'Stop string generation' }).click();
    await status(page, 'done');
    const order = await page.evaluate(() => window.order);
    assert.ok(order.indexOf(1) < order.lastIndexOf(0) && order.indexOf(0) < order.lastIndexOf(1),
      `the branches were read one after the other: ${order}`);
    const made = await texts(list(0));
    assert.deepEqual(await texts(list(1)), readLines(made));
    assert.deepEqual(await texts(list(2)), readLines(made));

    await cancelledRandom(page, open, 'Cancel');
    await restartsRandom(page, open);
  },

  async 'simple-writer'(page, open) {
    await open();
    await page.click('#start');
    await status(page, 'done');
    assert.deepEqual(await texts(page.locator('#output ul')), [
      ...[...'Hello, world.'].map(letter => `Chunk decoded: ${letter}`),
      '[MESSAGE RECEIVED] Hello, world.',
    ]);
  },

  async 'streaming-element'(page, open) {
    await open();
    await page.click('#start');
    await status(page, 'done');
    await wholeTable(page);

    const server = {};
    overrides.set(commits, inPieces(2000, 100, server));
    await open();
    await page.click('#start');
    await page.locator('#output td').first().waitFor();
    const early = await count(page, '#output tr');
    assert.ok(early < 697 && !server.finished, `${early} rows showed during the download`);

    await cancelPartway(page, open, commits, '#output tr', 697);
    await failsOn404(page, open, commits);
  },

  async 'streaming-element-backpressure'(page, open) {
    await page.addInitScript(holdFrames);
    const release = () => page.evaluate(() => window.frames_.release());
    const rows = () => count(page, '#output tr');

    await open();
    await page.click('#start');
    await wait(500);
    assert.equal(await rows(), 0, 'nothing is written before a frame');
    await release();
    await page.locator('#output td').first().waitFor();
    const first = await rows();
    await wait(300);
    assert.equal(await rows(), first, 'the sink waits for the next frame');
    assert.ok(first < 200, `one budget wrote ${first} rows`);
    // The frame came 300 ms after it was asked for, so the next budget has to be far smaller.
    await release();
    await wait(300);
    assert.ok(await rows() > first, 'a frame lets the sink continue');
    const [, budget, next] = await page.evaluate(() => window.frames_.writes);
    assert.ok(budget >= 4096 && next < budget / 4, `budgets of ${budget}, then ${next}`);

    // No frame comes, so only the abort signal can end the write.
    await page.click('#cancel');
    await status(page, 'cancelled');
    assert.ok(await rows() < 697);
    assert.equal(await count(page, 'iframe'), 0, 'no parser is left behind');

    await page.click('#reset');
    await status(page, 'ready');
    await page.evaluate(() => { window.frames_.free = true; });
    await page.click('#start');
    await status(page, 'done');
    await wholeTable(page);

    await failsOn404(page, () => page.click('#reset').then(() => status(page, 'ready')), commits);

    // Far more than the screen takes while no frame comes: the server must be made to stop.
    const server = { sent: 0 };
    const total = 100 * 1024 * 1024;
    const piece = Buffer.from(`${'<p>held back</p>'.repeat(4095)}\n`);
    overrides.set(commits, (response, _, type) => {
      response.writeHead(200, { ...type, 'cache-control': 'no-store' });
      const send = () => {
        while (server.sent < total) {
          server.sent += piece.length;
          if (!response.write(piece)) return response.once('drain', send);
        }
        response.end();
      };
      send();
    });
    await open();
    await page.click('#start');
    let before;
    do {
      before = server.sent;
      await wait(1000);
    } while (server.sent !== before);
    assert.ok(server.sent < total, `the page took ${server.sent} bytes with no frame`);
    await page.click('#cancel');
    await status(page, 'cancelled');
  },

  async 'strings-transform-stream'(page, open) {
    const data = '/assets/goethe-faust-1.txt';
    const file = await readFile(join(root, data), 'utf8');
    const expected = file.split(/\r\n|[\r\n]/);
    if (expected.at(-1) === '') expected.pop();
    const paragraphs = () => page.locator('#output p').allTextContents();

    await open();
    await page.click('#start');
    await status(page, 'done');
    assert.deepEqual(await paragraphs(), expected);

    // Line ends of each kind, and two byte characters, arriving a few bytes at a time.
    for (const size of [1, 2, 3]) {
      overrides.set(data, (response, _, type) =>
        inPieces(size, 5)(response, Buffer.from('ü\r\nß\r\n\r\nö\rä\nlast\r'), type));
      await open();
      await page.click('#start');
      await status(page, 'done');
      assert.deepEqual(await paragraphs(), ['ü', 'ß', '', 'ö', 'ä', 'last'], `pieces of ${size}`);
    }

    await cancelPartway(page, open, data, '#output p', expected.length);
    await failsOn404(page, open, data);
  },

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

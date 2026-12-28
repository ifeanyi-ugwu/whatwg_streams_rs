// Drives every demo of the gallery in Chrome. Build first with ../build.sh, then `npm test`.
// Set CHROME_PATH to use a browser other than the installed Google Chrome.

import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { extname, join, normalize } from 'node:path';
import { fileURLToPath } from 'node:url';
import { constants, deflateSync, inflateSync } from 'node:zlib';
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
    // With its length, as a real server sends a file.
    response.writeHead(200, { ...type, 'content-length': body.length }).end(body);
  } catch {
    response.writeHead(404).end();
  }
});
await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
const origin = `http://127.0.0.1:${server.address().port}${base}`;

/** Sends `body` in pieces of `size` bytes, `delay` ms apart. `state.closedEarly` counts hang-ups. */
const inPieces = (size, delay, state = {}) => (response, body, type) => {
  response.writeHead(200, { ...type, 'content-length': body.length });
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

/** Serves `data` with `override` to the page's `fetch` alone, not to an `<img>` of it. */
const onFetch = (data, override) => overrides.set(data, (response, body, type) =>
  response.req.headers['sec-fetch-dest'] === 'empty'
    ? override(response, body, type)
    : response.writeHead(200, type).end(body));

/** Answers with what `change` makes of the file. */
const changed = change => (response, body, type) => response.writeHead(200, type).end(change(body));

const SIGNATURE = Buffer.from('89504e470d0a1a0a', 'hex');

// PNG as the specification gives it, written again here so that the demos are not checked
// against their own code.
const crc32 = bytes => {
  let crc = ~0;
  for (const byte of bytes) {
    crc ^= byte;
    for (let bit = 0; bit < 8; bit += 1) crc = (crc >>> 1) ^ (0xedb88320 & -(crc & 1));
  }
  return ~crc >>> 0;
};

const pngChunk = (name, data = Buffer.alloc(0)) => {
  const bytes = Buffer.alloc(data.length + 12);
  bytes.writeUInt32BE(data.length, 0);
  bytes.write(name, 4, 'latin1');
  data.copy(bytes, 8);
  bytes.writeUInt32BE(crc32(bytes.subarray(4, data.length + 8)), data.length + 8);
  return bytes;
};

const pngChunks = png => {
  assert.deepEqual(png.subarray(0, 8), SIGNATURE);
  const chunks = [];
  for (let at = 8; at < png.length;) {
    const length = png.readUInt32BE(at);
    const name = png.toString('latin1', at + 4, at + 8);
    const data = png.subarray(at + 8, at + 8 + length);
    assert.equal(png.readUInt32BE(at + 8 + length), crc32(png.subarray(at + 4, at + 8 + length)),
      `the CRC of ${name}`);
    chunks.push({ name, data });
    at += length + 12;
  }
  return chunks;
};

const paeth = (a, b, c) => {
  const [pa, pb, pc] = [a, b, c].map(value => Math.abs(a + b - c - value));
  return pa <= pb && pa <= pc ? a : pb <= pc ? b : c;
};

/** What filter `filter` predicts for byte `i` of a row. */
const predicted = (filter, row, above, i, pixel) => {
  const a = i < pixel ? 0 : row[i - pixel];
  const c = i < pixel ? 0 : above[i - pixel];
  return [0, a, above[i], (a + above[i]) >> 1, paeth(a, above[i], c)][filter];
};

const header = (width, height, colour, depth = 8, interlace = 0) => {
  const data = Buffer.alloc(13);
  data.writeUInt32BE(width, 0);
  data.writeUInt32BE(height, 4);
  data.set([depth, colour, 0, 0, interlace], 8);
  return pngChunk('IHDR', data);
};

/** A PNG of random pixels whose rows use each filter in turn, with its pixels. */
function makePng(width, height, pixel, { idat = 8192, extra = [] } = {}) {
  let seed = 1;
  const random = () => (seed = (seed * 48271) % 2147483647) % 256;
  const rows = Array.from({ length: height }, () =>
    Buffer.from(Uint8Array.from({ length: width * pixel }, random)));
  const none = Buffer.alloc(width * pixel);
  const filtered = Buffer.concat(rows.map((row, y) => {
    const filter = y % 5;
    const above = rows[y - 1] ?? none;
    return Buffer.from([filter,
      ...row.map((value, i) => (value - predicted(filter, row, above, i, pixel)) & 255)]);
  }));
  const data = deflateSync(filtered);
  const pieces = [];
  for (let at = 0; at < data.length; at += idat) {
    pieces.push(pngChunk('IDAT', data.subarray(at, at + idat)));
  }
  const png = Buffer.concat([SIGNATURE, header(width, height, pixel === 3 ? 2 : 6), ...extra,
    ...pieces, pngChunk('IEND')]);
  return { png, rows };
}

/** The header and rows of an 8 bit RGB or RGBA PNG. */
function decodePng(png) {
  const chunks = pngChunks(png);
  const { data } = chunks[0];
  const [width, height, pixel] = [data.readUInt32BE(0), data.readUInt32BE(4), data[9] === 2 ? 3 : 4];
  const inflated = inflateSync(Buffer.concat(
    chunks.filter(chunk => chunk.name === 'IDAT').map(chunk => chunk.data)));
  const stride = width * pixel;
  assert.equal(inflated.length, height * (stride + 1));
  const rows = [];
  for (let y = 0; y < height; y += 1) {
    const at = y * (stride + 1);
    const row = Buffer.from(inflated.subarray(at + 1, at + 1 + stride));
    const above = rows[y - 1] ?? Buffer.alloc(stride);
    for (let i = 0; i < stride; i += 1) {
      row[i] = (row[i] + predicted(inflated[at], row, above, i, pixel)) & 255;
    }
    rows.push(row);
  }
  return { chunks, header: data, pixel, rows };
}

const grayed = (rows, pixel) => rows.map(row => {
  const gray = Buffer.from(row);
  for (let i = 0; i < gray.length; i += pixel) {
    gray.fill(Math.floor((row[i] + row[i + 1] + row[i + 2]) / 3), i, i + 3);
  }
  return gray;
});

// Keeps the bytes of every picture the page makes a URL for.
const keepBlobs = () => {
  const make = URL.createObjectURL.bind(URL);
  window.blobs = [];
  URL.createObjectURL = blob => (window.blobs.push(blob), make(blob));
};

/** A PNG with the length field of its first `IDAT` chunk replaced. */
const lengthOfIdat = (png, length) => {
  const copy = Buffer.from(png);
  copy.writeUInt32BE(length, copy.indexOf('IDAT') - 4);
  return copy;
};

/** Each way the file can be bad, with what the page has to say about it. */
const badPngs = [
  ['cut inside a chunk', png => png.subarray(0, png.length - 20), /cut short/],
  ['cut after a whole chunk', png => png.subarray(0, png.length - 12), /cut short/],
  ['cut inside the signature', png => png.subarray(0, 5), /cut short/],
  ['a length past the limit', png => lengthOfIdat(png, 0xffffffff), /claims 4294967295 bytes/],
  ['the longest length allowed', png => lengthOfIdat(png, 0x7fffffff), /cut short/],
  ['not a PNG', () => Buffer.from('<!doctype html>'), /not a PNG/],
  ['a damaged chunk', png => {
    const copy = Buffer.from(png);
    copy[copy.indexOf('IDAT') + 10] ^= 1;
    return copy;
  }, /IDAT chunk is damaged/],
  ['bytes after the end', png => Buffer.concat([png, Buffer.from('more')]), /after the end/],
];

/** A body of `total` bytes, sent as fast as it is taken. `state.sent` counts what has left. */
const endless = (total, state) => (response, _, type) => {
  const piece = Buffer.alloc(64 * 1024);
  response.writeHead(200, { ...type, 'content-length': total, 'cache-control': 'no-store' });
  const send = () => {
    while (state.sent < total) {
      state.sent += piece.length;
      if (!response.write(piece)) return response.once('drain', send);
    }
    response.end();
  };
  send();
  response.on('close', () => { state.closed = true; });
};

/** Waits until the server has stopped sending, and gives how much left it. */
const settled = async state => {
  let before;
  do {
    before = state.sent;
    await wait(1000);
  } while (state.sent !== before);
  return state.sent;
};

const slide = (page, id, value) =>
  page.locator(id).evaluate((input, to) => { input.value = to; }, value);

const checks = {
  async 'tee-modes'(page, open) {
    const table = () => page.locator('#output tr').evaluateAll(rows => rows.slice(1).map(row =>
      [...row.querySelectorAll('td')].slice(0, 3).map(cell => Number(cell.textContent))));
    const run = async (mode, mark) => {
      await open();
      await page.selectOption('#mode', mode);
      await slide(page, '#mark', mark);
      await page.click('#start');
      await status(page, 'done');
      const [fast, slow] = await table();
      assert.deepEqual([fast[0], fast[1], slow[0], slow[1]], [40, 0, 40, 0], mode);
      assert.equal(fast[2], mark, `${mode}: the fast branch`);
      return slow[2];
    };
    const spec = await run('SpecCompliant', 4);
    assert.ok(spec >= 25, `SpecCompliant buffered ${spec}`);
    assert.equal(await run('SlowestConsumer', 4), 4);
    assert.equal(await run('Aggregate', 4), 8);
    assert.equal(await run('SlowestConsumer', 1), 1);

    for (const mode of ['SpecCompliant', 'SlowestConsumer', 'Aggregate']) {
      await open();
      await page.selectOption('#mode', mode);
      await page.click('#start');
      await page.locator('#output tr:last-child td', { hasText: '3' }).first().waitFor();
      await page.click('#cancel');
      await status(page, 'cancelled');
      const shown = await page.locator('#output').innerText();
      assert.ok((await table())[1][0] < 40);
      assert.match(await page.locator('#output p').textContent(), /^The source was cancelled/);
      await wait(400);
      assert.equal(await page.locator('#output').innerText(), shown, 'nothing moves after a cancel');
      await page.click('#reset');
      await status(page, 'ready');
      assert.equal(await count(page, '#output > *'), 0);
    }
  },

  async 'queue-gauge'(page, open) {
    const counts = page.locator('#output p').nth(1);
    const sink = page.locator('#output p').nth(2);
    const room = () => page.locator('#output progress').evaluate(bar => bar.value);
    const start = async (mark, delay) => {
      await open();
      await slide(page, '#mark', mark);
      await slide(page, '#delay', delay);
      await page.click('#start');
    };
    const run = async (mark, delay) => {
      await start(mark, delay);
      await status(page, 'done');
      const [accepted, waits, least] = (await counts.textContent()).match(/\d+/g).map(Number);
      const written = Number.parseInt(await sink.textContent(), 10);
      assert.deepEqual([accepted, written, await room()], [40, 40, mark]);
      return { waits, least };
    };
    const quick = await run(8, 0);
    assert.deepEqual(quick, { waits: 0, least: 7 });
    const slow = await run(8, 100);
    const single = await run(1, 100);
    assert.equal(slow.least, 0);
    assert.ok(slow.waits > 0 && slow.waits < single.waits, `${slow.waits} and ${single.waits} waits`);

    // The sink's delay can be changed during a run.
    await start(8, 200);
    await page.waitForFunction(() => document.querySelector('#output progress')?.value === 0);
    await slide(page, '#delay', 0);
    await page.waitForFunction(() => document.querySelector('#output progress').value >= 7, null,
      { timeout: 1000 });
    assert.ok(Number.parseInt(await counts.textContent(), 10) < 40, 'during the run');

    // Once the producer is done, only the reading of each frame shows the queue emptying.
    await start(8, 100);
    await page.waitForFunction(() => {
      const text = document.querySelectorAll('#output p')[1]?.textContent;
      const room = document.querySelector('#output progress')?.value;
      return text?.startsWith('40 accepted') && room >= 3 && room <= 6;
    }, null, { polling: 20 });
    await status(page, 'done');

    await start(8, 200);
    await page.waitForFunction(() => document.querySelector('#output progress')?.value === 0);
    await page.click('#cancel');
    await status(page, 'cancelled');
    const shown = await sink.textContent();
    await wait(500);
    assert.equal(await sink.textContent(), shown, 'nothing is written after a cancel');
    await page.click('#reset');
    await status(page, 'ready');
    assert.equal(await count(page, '#output > *'), 0);
  },

  async 'fetch-progress'(page, open) {
    const data = '/assets/png-logo.png';
    const { length } = await readFile(join(root, data));
    const picture = page.locator('#output img');
    const bar = () => page.locator('#output progress').evaluate(bar =>
      ({ known: bar.hasAttribute('value'), value: bar.value, max: bar.max }));
    const full = async () => {
      assert.deepEqual(await bar(), { known: true, value: length, max: length });
      assert.equal(await page.locator('#output p').textContent(), `${length} of ${length} bytes`);
      assert.equal(await picture.evaluate(image => image.naturalWidth), 1280);
    };
    // Polled on a timer: frames do not come often enough in a headless page.
    const partway = () => page.waitForFunction(() =>
      document.querySelector('#output progress')?.value > 0, undefined, { polling: 50 });
    const run = async (state, slow = false) => {
      await open();
      if (!slow) await page.uncheck('#slow');
      await page.click('#start');
      return status(page, state);
    };

    await open();
    assert.ok(await page.isChecked('#slow'));
    await page.click('#start');
    await partway();
    const early = await bar();
    assert.ok(early.value < early.max && early.max === length, JSON.stringify(early));
    await status(page, 'done');
    await full();
    await run('done');
    await full();

    // Without a length, the bar says that the end is not known.
    overrides.set(data, (response, body, type) => {
      response.writeHead(200, type);
      response.write(body.subarray(0, 5000));
      setTimeout(() => response.end(body.subarray(5000)), 1000);
    });
    await open();
    await page.uncheck('#slow');
    await page.click('#start');
    await page.locator('#output p', { hasText: 'bytes' }).waitFor();
    assert.equal((await bar()).known, false);
    await status(page, 'done');
    await full();

    const fails = async (override, message) => {
      overrides.set(data, override);
      assert.match(await run('failed'), message);
      const { value, max } = await bar();
      assert.ok(value < max, `the bar of a failed download shows ${value} of ${max}`);
      assert.equal(await picture.count(), 0);
    };
    await fails((response, body, type) => {
      response.writeHead(200, { ...type, 'content-length': body.length });
      response.write(body.subarray(0, 100_000));
      setTimeout(() => response.destroy(), 200);
    }, /^Failed: /);
    // Every byte arrives, and they are not a picture.
    await fails((response, body, type) => response
      .writeHead(200, { ...type, 'content-length': 5000 }).end(Buffer.alloc(5000)),
      /not a picture/);

    overrides.set(data, response => response.writeHead(404).end('not here'));
    assert.match(await run('failed'), /HTTP 404/);
    assert.equal(await page.locator('#output progress').count(), 0);

    const cancelled = async () => {
      await open();
      await page.click('#start');
      await partway();
      await page.click('#cancel');
      await status(page, 'cancelled');
      const stopped = await bar();
      await wait(500);
      assert.deepEqual(await bar(), stopped, 'the bar stays after a cancel');
      assert.ok(stopped.value < stopped.max);
      assert.equal(await picture.count(), 0);
    };
    // The whole file has left the server, and the slow network is still passing it on.
    overrides.clear();
    await cancelled();
    const server = {};
    overrides.set(data, inPieces(4000, 50, server));
    await cancelled();
    assert.equal(server.closedEarly, 1, 'the download is closed');

    // The slow network must hold the server back.
    const held = { sent: 0 };
    const total = 100 * 1024 * 1024;
    overrides.set(data, endless(total, held));
    await open();
    await page.click('#start');
    assert.ok(await settled({ get sent() { return Math.floor(held.sent / (8 << 20)); } }) * (8 << 20)
      < total / 2, `the page took ${held.sent} bytes`);
    await page.click('#cancel');
    await status(page, 'cancelled');
    await wait(300);
    assert.ok(held.closed, 'the download is closed');
  },

  async 'service-worker'(page, open) {
    const data = '/assets/commits.json';
    const file = await readFile(join(root, data), 'utf8');
    const expected = file.split('\n').filter(Boolean).map(line => {
      const { hash, date, author, subject } = JSON.parse(line);
      return [hash, date, author, subject];
    });
    const frame = page.frameLocator('#output iframe');
    const rows = () => frame.locator('tr td:first-child').count();
    const table = () => frame.locator('tr').evaluateAll(rows =>
      rows.slice(1).map(row => [...row.cells].map(cell => cell.textContent)));
    const run = async (state, slow = false) => {
      await open();
      if (!slow) await page.uncheck('#slow');
      await page.click('#start');
      return status(page, state);
    };
    const whole = async () => {
      assert.deepEqual(await table(), expected);
      assert.equal(await frame.locator('#end').textContent(), `${expected.length} commits`);
    };

    // A worker that cannot load its wasm fails the run, and the next run tries again.
    const WASM = '/pkg/gallery_bg.wasm';
    overrides.set(WASM, (response, body, type) => response.req.headers.referer?.endsWith('/sw.js')
      ? response.writeHead(503).end()
      : response.writeHead(200, type).end(body));
    assert.match(await run('failed'), /did not install/);
    overrides.clear();

    await run('done');
    await whole();
    assert.ok(await page.evaluate(() => !!navigator.serviceWorker.controller));
    const again = async () => {
      await page.click('#reset');
      await status(page, 'ready');
      await page.click('#start');
      await status(page, 'done');
      await whole();
    };

    // The browser stops an idle worker. It starts again with the wasm it was installed with,
    // also when the server has another build's by then.
    const workers = await page.context().newCDPSession(page);
    await workers.send('ServiceWorker.enable');
    await workers.send('ServiceWorker.stopAllWorkers');
    overrides.set(WASM, response => response.writeHead(503).end());
    await again();

    // A kept copy that the browser has thrown away is fetched again, and again after that fails.
    await page.evaluate(async () =>
      Promise.all((await caches.keys()).map(name => caches.delete(name))));
    await workers.send('ServiceWorker.stopAllWorkers');
    await page.click('#reset');
    await status(page, 'ready');
    await page.click('#start');
    assert.match(await status(page, 'failed'), /did not load|ended early/);
    overrides.clear();
    await again();

    // The stamp that tells the browser of a rebuild.
    const built = createHash('sha256')
      .update(await readFile(join(root, '/pkg/gallery.js')))
      .update(await readFile(join(root, '/pkg/gallery_bg.wasm')))
      .digest('hex');
    assert.equal(await readFile(join(root, '/pkg/build.js'), 'utf8'),
      `export const BUILD = '${built.slice(0, 16)}';\n`);

    // Nothing is kept now, until a worker is installed again.
    await page.evaluate(async () => (await navigator.serviceWorker.getRegistration()).unregister());
    await open();
    await page.click('#start');
    await status(page, 'done');

    // A rebuild: the page's next run waits for the new worker, which drops the old one's wasm.
    overrides.clear();
    const kept = () => page.evaluate(() => caches.keys());
    const first = await kept();
    assert.equal(first.length, 1);
    overrides.set('/pkg/build.js', changed(() => "export const BUILD = 'next';"));
    await again();
    assert.deepEqual(await kept(), ['service-worker-demo-next']);
    overrides.clear();

    // Cancel does not wait for a slow registration.
    await page.evaluate(async () => (await navigator.serviceWorker.getRegistration()).unregister());
    overrides.set('/service-worker/sw.js', (response, body, type) =>
      setTimeout(() => response.writeHead(200, type).end(body), 6000));
    await open();
    await page.click('#start');
    await wait(500);
    const began = Date.now();
    await page.click('#cancel');
    await status(page, 'cancelled');
    assert.ok(Date.now() - began < 2000, 'Cancel waited for the registration');
    assert.equal(await page.locator('#output > *').count(), 0);
    overrides.clear();

    // A hard reload leaves the page without a worker, and the frame still has one.
    const session = await page.context().newCDPSession(page);
    const loaded = page.waitForEvent('load');
    await session.send('Page.reload', { ignoreCache: true });
    await loaded;
    await status(page, 'ready');
    assert.ok(await page.evaluate(() => !navigator.serviceWorker.controller), 'reloaded hard');
    await page.click('#start');
    await status(page, 'done');
    await whole();

    await open();
    await page.click('#start');
    await frame.locator('td').first().waitFor();
    const early = await rows();
    assert.ok(early < expected.length, `${early} rows showed at first`);
    await status(page, 'done');
    await whole();

    const slowly = async () => {
      const server = {};
      overrides.set(data, inPieces(2000, 50, server));
      await open();
      await page.click('#start');
      await frame.locator('td').first().waitFor();
      return server;
    };
    let server = await slowly();
    await page.click('#cancel');
    await status(page, 'cancelled');
    const shown = await rows();
    assert.ok(shown > 0 && shown < expected.length, `cancelled with ${shown} rows`);
    await wait(500);
    assert.equal(await rows(), shown, 'no row arrives after a cancel');
    assert.equal(server.closedEarly, 1, 'Cancel closes the download');

    server = await slowly();
    await page.click('#reset');
    await status(page, 'ready');
    await wait(500);
    assert.equal(await page.locator('#output > *').count(), 0, 'Reset empties a run');
    assert.equal(server.closedEarly, 1, 'Reset closes the download');

    server = await slowly();
    await page.goto('about:blank');
    await wait(1000);
    assert.equal(server.closedEarly, 1, 'leaving the page closes the download');

    const fails = async (override, message) => {
      overrides.set(data, override);
      const said = await run('failed');
      assert.match(said, message, said);
      assert.equal(await frame.locator('#end').count(), 0);
    };
    await fails(response => response.writeHead(404).end('not here'), /HTTP 404/);
    await fails((response, body, type) => response.writeHead(200, type)
      .end(`${body.subarray(0, body.indexOf('\n') + 1)}{oops\n`), /line 1 column/);
    assert.equal(await rows(), 1, 'rows that arrived are kept');
    await fails((response, body, type) => {
      response.writeHead(200, { ...type, 'content-length': body.length });
      response.write(body.subarray(0, body.indexOf('\n', 5000) + 1));
      setTimeout(() => response.destroy(), 200);
    }, /^Failed: /);
    assert.ok(await rows() > 0);

    const sly = { hash: '<img src=x onerror=alert(1)>', date: '&lt;', author: '</table>', subject: 'é' };
    overrides.set(data, changed(() => Buffer.from(JSON.stringify(sly))));
    await run('done');
    assert.deepEqual(await table(), [Object.values(sly)]);
    assert.equal(await frame.locator('img').count(), 0);
  },

  async 'png-transform-stream'(page, open) {
    const data = '/assets/png-logo.png';
    const file = await readFile(join(root, data));
    const rowsOf = async name => page.locator('#output tbody tr').evaluateAll((rows, name) => rows
      .map(row => [...row.cells].map(cell => cell.textContent))
      .filter(cells => cells[0] === name)
      .map(cells => cells.slice(1)), name);
    const described = ({ name, data }) => `${name}, ${data.length} bytes${name === 'IHDR'
      ? `: ${data.readUInt32BE(0)} × ${data.readUInt32BE(4)}` : ''}`;
    const logged = chunks => [
      ...chunks.map((chunk, index) => [`${index + 1}`, described(chunk)]),
      [`${chunks.length}`, 'Closed'],
    ];
    const run = async state => {
      await open();
      await page.click('#start');
      return status(page, state);
    };
    const wholeBytes = async length => {
      const rows = await rowsOf('Fetch response stream');
      assert.equal(rows.pop()?.[1], 'Closed');
      assert.deepEqual(rows.map(row => row[0]), rows.map((_, index) => `${index + 1}`));
      assert.equal(rows.reduce((sum, row) => sum + Number.parseInt(row[1], 10), 0), length);
    };

    await run('done');
    assert.deepEqual(await rowsOf('PNG chunk stream'), logged(pngChunks(file)));
    await wholeBytes(file.length);

    // Every boundary falls inside some chunk's header, data or CRC.
    const small = makePng(5, 7, 4, { idat: 20 }).png;
    for (const size of [1, 3, 11]) {
      onFetch(data, (response, _, type) => inPieces(size, 1)(response, small, type));
      await run('done');
      assert.deepEqual(await rowsOf('PNG chunk stream'), logged(pngChunks(small)), `${size}`);
      await wholeBytes(small.length);
    }

    for (const [what, change, message] of badPngs) {
      onFetch(data, changed(change));
      assert.match(await run('failed'), message, what);
      const chunks = await rowsOf('PNG chunk stream');
      assert.ok(chunks.every(row => row[1] !== 'Closed'), `${what}: the chunks do not close`);
      // The other branch of the tee reads the download to its end.
      await wholeBytes(change(file).length);
    }

    onFetch(data, response => response.writeHead(404).end('not here'));
    assert.match(await run('failed'), /HTTP 404/);

    const server = {};
    onFetch(data, inPieces(4000, 50, server));
    await open();
    await page.click('#start');
    await page.locator('#output tbody tr', { hasText: 'IHDR' }).waitFor();
    await page.click('#cancel');
    await status(page, 'cancelled');
    const shown = await count(page, '#output tr');
    await wait(300);
    assert.equal(await count(page, '#output tr'), shown, 'nothing arrives after a cancel');
    assert.equal(server.closedEarly, 1, 'the download is closed');
  },

  async 'grayscale-png'(page, open) {
    await page.addInitScript(keepBlobs);
    const data = '/assets/tortoise.png';
    const copy = page.locator('#output img[alt="Tortoise in gray"]');
    const run = async state => {
      await open();
      await page.click('#start');
      return status(page, state);
    };
    const made = async () => Buffer.from(await page.evaluate(async () =>
      [...new Uint8Array(await window.blobs.at(-1).arrayBuffer())]));

    const turnsGray = async (source, what) => {
      await run('done');
      const [input, output] = [decodePng(source), decodePng(await made())];
      assert.deepEqual(output.header, input.header, what);
      assert.deepEqual(output.rows, grayed(input.rows, input.pixel), what);
      assert.ok(await copy.evaluate(image => image.complete && image.naturalWidth > 0), what);
      return output;
    };
    const tortoise = await readFile(join(root, data));
    await turnsGray(tortoise, 'the tortoise');

    for (const pixel of [3, 4]) {
      for (const [size, idat] of [[1, 5], [13, 8192]]) {
        const { png } = makePng(9, 11, pixel, { idat });
        onFetch(data, (response, _, type) => inPieces(size, 1)(response, png, type));
        await turnsGray(png, `${pixel} bytes a pixel, pieces of ${size}`);
      }
      // Large enough for the gray picture to leave in several chunks.
      const { png } = makePng(200, 150, pixel, { idat: 1 << 20 });
      onFetch(data, changed(() => png));
      const output = await turnsGray(png, `a large picture of ${pixel} bytes a pixel`);
      assert.ok(output.chunks.filter(chunk => chunk.name === 'IDAT').length > 1);
    }

    const extra = [pngChunk('gAMA', Buffer.from([0, 0, 0xb1, 0x8f])),
      pngChunk('tEXt', Buffer.from('a\0b'))];
    const { png: labelled } = makePng(3, 3, 3, { extra });
    onFetch(data, changed(() => labelled));
    const kept = await turnsGray(labelled, 'a picture with more chunks');
    assert.deepEqual(kept.chunks.map(chunk => chunk.name), ['IHDR', 'gAMA', 'IDAT', 'IEND']);

    const fails = async (what, change, message) => {
      onFetch(data, changed(change));
      const said = await run('failed');
      assert.match(said, message, `${what}: ${said}`);
      assert.equal(await copy.count(), 0, what);
    };
    for (const [what, change, message] of badPngs) await fails(what, change, message);
    const rows = Buffer.from([0, 1, 2, 3, 0, 1, 2, 3]);
    const of = (head, pixels = rows, ...more) => () => Buffer.concat(
      [SIGNATURE, head, ...more, pngChunk('IDAT', deflateSync(pixels)), pngChunk('IEND')]);
    // Every row is there, and the zlib stream around them is not ended.
    for (const [what, data] of [
      ['no checksum', deflateSync(rows).subarray(0, -4)],
      ['no last block', deflateSync(rows, { finishFlush: constants.Z_SYNC_FLUSH })],
    ]) {
      await fails(what, () => Buffer.concat([SIGNATURE, header(1, 2, 2),
        pngChunk('IDAT', data), pngChunk('IEND')]), /data is cut short/);
    }
    await fails('too few rows', of(header(1, 3, 2)), /fewer rows/);
    await fails('too many rows', of(header(1, 1, 2)), /more rows/);
    await fails('an unknown filter', of(header(1, 2, 2), Buffer.from([5, 1, 2, 3, 0, 1, 2, 3])),
      /no row filter 5/);
    await fails('a palette', of(header(1, 2, 3)), /only RGB and RGBA/);
    await fails('16 bits', of(header(1, 2, 2, 16)), /only 8 bits/);
    await fails('interlaced', of(header(1, 2, 2, 8, 1)), /interlaced/);
    await fails('a huge picture', of(header(0x7fffffff, 2, 6)), /2147483647 × 2 is not supported/);
    await fails('too many pixels', of(header(16384, 16384, 6)), /16384 × 16384 is not supported/);
    await fails('a transparent colour',
      of(header(1, 2, 2), rows, pngChunk('tRNS', Buffer.alloc(6))), /transparent colour/);
    await fails('no header', () => Buffer.concat([SIGNATURE, pngChunk('IEND')]), /header/);

    // 64 MiB of pixels from a file of 64 KiB, in one chunk: it must not all be inflated at once.
    const flat = Buffer.concat([SIGNATURE, header(4096, 4096, 6),
      pngChunk('IDAT', deflateSync(Buffer.alloc(4096 * (4096 * 4 + 1)))), pngChunk('IEND')]);
    onFetch(data, changed(() => flat));
    await open();
    const memory = () => page.evaluate(async () => {
      const { BUILD } = await import('../pkg/build.js');
      return (await (await import(`../pkg/gallery.js?${BUILD}`)).default()).memory.buffer.byteLength;
    });
    const before = await memory();
    await page.click('#start');
    await status(page, 'done');
    const grown = await memory() - before;
    assert.ok(grown < 16 * 1024 * 1024, `wasm memory grew by ${grown} bytes`);

    onFetch(data, response => response.writeHead(404).end('not here'));
    assert.match(await run('failed'), /HTTP 404/);

    const server = {};
    onFetch(data, inPieces(500, 100, server));
    await open();
    await page.click('#start');
    await wait(500);
    await page.click('#cancel');
    await status(page, 'cancelled');
    await wait(300);
    assert.equal(server.closedEarly, 1, 'the download is closed');
    assert.equal(await copy.count(), 0);
  },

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

    const fails = async (override, message) => {
      onFetch(data, override);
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
    onFetch(data, inPieces(500, 100, server));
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
    const original = page.locator('nav a:nth-child(2)');
    if (demo.upstream) assert.equal(await original.getAttribute('href'), demo.upstream);
    else assert.equal(await original.count(), 0, 'a demo of ours has no original');
    await page.locator('details pre', { hasText: demo.run }).waitFor({ state: 'attached' });
    await check(page, open);
  });
}

await test('a panic is shown as a crash', async page => {
  await page.goto(`${origin}/${demos[0].id}/`);
  await status(page, 'ready');
  await page.evaluate(async () => {
    const { BUILD } = await import('../pkg/build.js');
    const wasm = await import(`../pkg/gallery.js?${BUILD}`);
    try { wasm.crash(); } catch { /* the trap that ends the call */ }
  });
  assert.match(await status(page, 'crashed'), /reload the page: panicked at .*asked for/s);
  assert.equal(await page.isDisabled('#start'), true);
});

await browser.close();
server.close();
server.closeAllConnections();
process.exitCode = failed ? 1 : 0;

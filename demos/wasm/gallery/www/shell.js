// The page around a demo: heading, links, Start, Cancel, Reset, a status line and the Rust source.
// A demo page holds `<body data-demo="<id>">` and an element with id `output`.

const id = document.body.dataset.demo;
const output = document.getElementById('output');

const element = (tag, properties = {}, ...children) => {
  const node = Object.assign(document.createElement(tag), properties);
  node.append(...children);
  return node;
};

const start = element('button', { id: 'start', textContent: 'Start', disabled: true });
const cancel = element('button', { id: 'cancel', textContent: 'Cancel', disabled: true });
const reset = element('button', { id: 'reset', textContent: 'Reset', disabled: true });
const status = element('p', { id: 'status', textContent: 'Loading' });
status.setAttribute('role', 'status');
output.before(element('div', { className: 'controls' }, start, cancel, reset), status);

let controller = null;
let running = null;
let crashed = false;

function show(state, text = state) {
  if (crashed) return;
  status.dataset.state = state.toLowerCase();
  status.textContent = text;
}

addEventListener('gallery-panic', event => {
  show('Crashed', `Crashed, reload the page: ${event.detail}`);
  crashed = true;
  start.disabled = cancel.disabled = reset.disabled = true;
});

const message = error => (error instanceof Error ? error.message : String(error));

async function load() {
  const response = await fetch('../demos.json');
  if (!response.ok) throw new Error(`demos.json: HTTP ${response.status}`);
  const demo = (await response.json()).find(entry => entry.id === id);
  if (!demo) throw new Error(`demos.json has no demo called ${id}`);

  document.title = `${demo.title} · whatwg_streams demos`;
  const links = element('nav', {},
    element('a', { href: '../', textContent: 'All demos' }));
  if (demo.upstream) {
    links.append(element('a', { href: demo.upstream, textContent: `The ${demo.from} original` }));
  }
  document.body.prepend(links, element('h1', { textContent: demo.title }),
    element('p', { textContent: demo.summary }));

  // The source is for reading along, and the demo runs without it.
  const code = element('pre');
  document.body.append(element('details', {},
    element('summary', { textContent: `Rust source: ${demo.source}` }), code));
  fetch(`../src/${demo.source}`)
    .then(async source => {
      code.textContent = source.ok ? await source.text() : `HTTP ${source.status}`;
    })
    .catch(error => { code.textContent = message(error); });

  // Unlike `fetch`, `import()` resolves against this script's folder, not the page's.
  // A browser may reuse a file for a while without asking, as GitHub Pages lets it, and the
  // module and its wasm only fit their own build. So both are asked for by that build.
  const { BUILD } = await import(`./pkg/build.js?${Date.now()}`);
  const wasm = await import(`./pkg/gallery.js?${BUILD}`);
  await wasm.default({
    module_or_path: new URL(`./pkg/gallery_bg.wasm?${BUILD}`, import.meta.url),
  });
  if (typeof wasm[demo.run] !== 'function') throw new Error(`the module has no ${demo.run}`);
  return wasm[demo.run];
}

try {
  const run = await load();

  start.addEventListener('click', () => {
    controller = new AbortController();
    const { signal } = controller;
    start.disabled = true;
    cancel.disabled = reset.disabled = false;
    show('Running');
    running = run(output, signal)
      .then(() => show('Done'))
      .catch(error => {
        if (signal.aborted) show('Cancelled');
        else show('Failed', `Failed: ${message(error)}`);
      })
      .finally(() => { cancel.disabled = true; });
  });

  cancel.addEventListener('click', () => controller.abort());

  reset.addEventListener('click', async () => {
    reset.disabled = true;
    controller.abort();
    await running;
    if (crashed) return;
    output.replaceChildren();
    start.disabled = false;
    show('Ready');
  });

  start.disabled = false;
  show('Ready');
} catch (error) {
  show('Failed', `Failed to load: ${message(error)}`);
}

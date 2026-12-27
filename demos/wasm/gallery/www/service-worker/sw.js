// Loads the module and listens: `commits_page` makes the response.
import init, { commits_page } from '../pkg/gallery.js';
import { BUILD } from '../pkg/build.js';

// The wasm is kept from the install. A browser stops an idle worker and starts it again from its
// stored copy of the scripts, which only fits the wasm of the same build.
const WASM = new URL(`../pkg/gallery_bg.wasm?${BUILD}`, import.meta.url);
const PREFIX = 'service-worker-demo-';
const KEPT = PREFIX + BUILD;

self.addEventListener('install', event => {
  event.waitUntil(caches.open(KEPT)
    .then(kept => kept.add(new Request(WASM, { cache: 'reload' }))));
  self.skipWaiting();
});

self.addEventListener('activate', event => {
  event.waitUntil(caches.keys()
    .then(names => Promise.all(names
      .filter(name => name.startsWith(PREFIX) && name !== KEPT)
      .map(name => caches.delete(name))))
    .then(() => self.clients.claim()));
});

let ready;
// A load that fails is tried again on the next request.
const load = () => ready ??= caches.match(WASM, { cacheName: KEPT })
  .then(kept => init({ module_or_path: kept ?? fetch(WASM) }))
  .catch(error => {
    ready = undefined;
    throw error;
  });

self.addEventListener('fetch', event => {
  const url = new URL(event.request.url);
  if (!url.pathname.endsWith('/commits')) return;
  event.respondWith(load()
    .then(() => fetch('../assets/commits.json'))
    .then(commits => commits_page(commits, url.searchParams.has('slow'))));
});

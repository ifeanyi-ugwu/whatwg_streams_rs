// Only loads the module and listens: `commits_page` makes the response.
import init, { commits_page } from '../pkg/gallery.js';

const ready = init();

self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', event => event.waitUntil(self.clients.claim()));
self.addEventListener('fetch', event => {
  const url = new URL(event.request.url);
  if (!url.pathname.endsWith('/commits')) return;
  event.respondWith(ready
    .then(() => fetch('../assets/commits.json'))
    .then(commits => commits_page(commits, url.searchParams.has('slow'))));
});

// `readyWorker()` registers sw.js and resolves once its newest version is the one that answers.
window.readyWorker = async () => {
  // It is missing on a page served neither over HTTPS nor from this machine.
  if (!('serviceWorker' in navigator)) throw new Error('this page cannot have a service worker');
  const registration = await navigator.serviceWorker
    .register('sw.js', { type: 'module', updateViaCache: 'none' })
    .catch(error => {
      throw new Error(`the service worker did not register, which needs module workers: ${error}`);
    });
  const newest = () => registration.installing ?? registration.waiting;
  // Taken now: a worker whose install fails is soon gone from the registration.
  const first = newest();
  // `register` answers without looking whether the scripts have changed. Offline, the installed
  // worker goes on serving.
  await registration.update().catch(() => {});
  const coming = newest() ?? first;
  if (coming) {
    await new Promise((resolve, reject) => {
      const check = () => {
        if (coming.state === 'activated') resolve();
        if (coming.state !== 'redundant') return;
        // An older worker, or a newer one, can still answer.
        if (registration.active) resolve();
        else reject(new Error('the service worker did not install'));
      };
      coming.addEventListener('statechange', check);
      check();
    });
  }
  // Without any worker, `ready` would never settle.
  if (!registration.active) throw new Error('the service worker did not install');
  await navigator.serviceWorker.ready;
};

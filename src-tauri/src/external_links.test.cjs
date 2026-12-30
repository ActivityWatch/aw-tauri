// Exercise the actual initialization script with browser-like anchor clicks.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const source = fs.readFileSync(__dirname + '/lib.rs', 'utf8');
for (const DASHBOARD of ['http://127.0.0.1:5600/', 'http://192.168.1.10:5600/', 'http://[::1]:5600/']) {
// lib.rs substitutes the dashboard's own host and port into the script at window-build time.
const script = source
  .match(/\.initialization_script\(\s*&?r#"([\s\S]*?)"#/)[1]
  .replaceAll('__AW_DASHBOARD_PORT__', new URL(DASHBOARD).port || '80')
  .replaceAll('__AW_DASHBOARD_HOST__', new URL(DASHBOARD).hostname);
let listener;
const calls = [];
vm.runInNewContext(script, {
  document: { addEventListener: (name, fn) => { assert.equal(name, 'click'); listener = fn; } },
  window: { __TAURI_INTERNALS__: { invoke: (command, args) => calls.push({ command, args }) } },
});
function click(href, download) {
  calls.length = 0;
  let prevented = false;
  const url = new URL(href, DASHBOARD);
  listener({ target: { tagName: 'A', href: url.href, protocol: url.protocol, hostname: url.hostname, port: url.port, hasAttribute: name => name === 'download' && download !== undefined }, preventDefault() { prevented = true; }, stopPropagation() {} });
  return { prevented, calls: calls.length };
}
assert.deepEqual(click(`blob:${DASHBOARD}synthetic`, 'aw-bucket-export.json'), { prevented: false, calls: 0 });
assert.deepEqual(click(`blob:${DASHBOARD}plain`), { prevented: true, calls: 1 });
assert.deepEqual(click(DASHBOARD + '#/buckets'), { prevented: false, calls: 0 });
// Another program can be listening at localhost, on the address family the server doesn't use.
assert.deepEqual(click('http://localhost:5600/#/buckets'), { prevented: true, calls: 1 });
assert.deepEqual(click('https://activitywatch.net/'), { prevented: true, calls: 1 });
assert.deepEqual(click('mailto:test@example.org'), { prevented: true, calls: 1 });
assert.deepEqual(click('http://localhost:9999/'), { prevented: true, calls: 1 });
assert.deepEqual(click('https://localhost.example.com/help'), { prevented: true, calls: 1 });
assert.deepEqual(click('http://localhost@external.example/help'), { prevented: true, calls: 1 });
// javascript: pseudo-links must stay in-page; their Vue @click handler must run (aw-tauri#309)
assert.deepEqual(click('javascript:void(0);'), { prevented: false, calls: 0 });
}
console.log('PASS blob export bypasses external opener; javascript: stays in-page; local and external links retain behavior');

// A download click ends an export whose request finished, never one that still loads.
{
  const script = fs.readFileSync(__dirname + '/dashboard.rs', 'utf8').match(/EXPORT_SCRIPT: &str = r#"([\s\S]*?)"#/)[1];
  const counts = [];
  const timers = [];
  let click;
  class XMLHttpRequest {
    constructor() { this.readyState = 0; this.listeners = []; }
    open() { this.readyState = 1; }
    send() {}
    addEventListener(name, fn) { this.listeners.push(fn); }
    finish(before) { this.readyState = 4; this.status = 200; if (before) { before(); } this.listeners.forEach(fn => fn.call(this)); }
  }
  const window = { addEventListener() {}, __TAURI_INTERNALS__: { invoke: (_, { count }) => { counts.push(count); return Promise.resolve(); } } };
  window.top = window;
  vm.runInNewContext(script, {
    window, XMLHttpRequest, URL, location: { href: 'http://127.0.0.1:5600/' },
    document: { addEventListener: (_, fn) => { click = fn; } },
    setTimeout: (fn, delay) => timers.push({ fn, delay }),
  });
  const run = delay => timers.splice(0).forEach(t => t.delay <= delay ? t.fn() : timers.push(t));
  const download = () => click({ target: { closest: () => ({}) } });
  const get = path => { const request = new XMLHttpRequest(); request.open('GET', path); request.send(); return request; };
  const all = get('/api/0/export');
  const bucket = get('/api/0/buckets/b/export');
  assert.equal(counts.at(-1), 2);
  bucket.finish(download); // the web UI can click before our own loadend listener runs
  run(300000);
  assert.equal(counts.at(-1), 1, 'the full export is still loading');
  download(); // a download that is no export, such as the work report
  run(300000);
  assert.equal(counts.at(-1), 1, 'another download does not end the full export');
  all.finish(download);
  run(5000);
  assert.equal(counts.at(-1), 0);
  console.log('PASS a download click ends only an export that finished loading');
}

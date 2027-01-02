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
  document: { addEventListener: (name, fn) => { assert.equal(name, 'click'); listener = fn; }, createElement: () => link('A', DASHBOARD) },
  window: { __TAURI_INTERNALS__: { invoke: (command, args) => calls.push({ command, args }) } },
});
// An HTML link or area: setting href updates the parsed parts, as in a browser.
function link(tagName, href, download) {
  let url = new URL(href, DASHBOARD);
  return {
    tagName,
    get href() { return url.href; }, set href(value) { url = new URL(value, DASHBOARD); },
    get protocol() { return url.protocol; }, get hostname() { return url.hostname; }, get port() { return url.port; },
    hasAttribute: name => name === 'download' && download !== undefined,
  };
}
function clickOn(target) {
  calls.length = 0;
  let prevented = false;
  listener({ target, preventDefault() { prevented = true; }, stopPropagation() {} });
  return { prevented, calls: calls.length };
}
const click = (href, download) => clickOn(link('A', href, download));
// A link inside an SVG: lowercase name, no parsed parts, href is an SVGAnimatedString.
const svgLink = (href, download) => ({ tagName: 'a', href: { baseVal: href }, hasAttribute: name => name === 'download' && download !== undefined });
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
// Links in an SVG and in an image map (aw-tauri#327)
assert.deepEqual(clickOn({ tagName: 'text', parentElement: svgLink('https://activitywatch.net/') }), { prevented: true, calls: 1 });
assert.equal(calls[0].args.url, 'https://activitywatch.net/');
assert.deepEqual(clickOn(svgLink('#/buckets')), { prevented: false, calls: 0 });
assert.deepEqual(clickOn(svgLink(`blob:${DASHBOARD}chart`, 'chart.svg')), { prevented: false, calls: 0 });
assert.deepEqual(clickOn(link('AREA', 'https://activitywatch.net/')), { prevented: true, calls: 1 });
assert.deepEqual(clickOn(link('AREA', '#/buckets')), { prevented: false, calls: 0 });
}
console.log('PASS blob export bypasses external opener; javascript: stays in-page; local and external links retain behavior');

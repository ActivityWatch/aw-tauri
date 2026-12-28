// Run the real script in pages that share one localStorage, as after a reload or restart.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const script = fs.readFileSync(__dirname + '/dashboard_zoom.js', 'utf8');

function open(store, { platform = 'Linux x86_64', broken = false } = {}) {
  const levels = [];
  const on = {};
  let now = 0;
  const fail = () => { throw new Error('storage is off'); };
  vm.runInNewContext(script, {
    console,
    navigator: { platform },
    localStorage: {
      getItem: broken ? fail : key => (key in store ? store[key] : null),
      setItem: broken ? fail : (key, value) => { store[key] = value; },
    },
    window: {
      addEventListener: (name, fn) => { on[name] = fn; },
      __TAURI_INTERNALS__: {
        invoke: (command, args) => {
          assert.equal(command, 'plugin:webview|set_webview_zoom');
          levels.push(args.value);
          return Promise.resolve();
        },
      },
    },
  });
  return {
    levels,
    key: (key, modifier = 'ctrlKey') => on.keydown({ key, [modifier]: true }),
    wheel: (deltaY, ctrlKey = true, wait = 200) => {
      let prevented = false;
      now += wait;
      on.wheel({ deltaY, ctrlKey, timeStamp: now, preventDefault() { prevented = true; } });
      return prevented;
    },
  };
}

// Zoom in twice, start again: the level is applied, and the next step goes on from there.
const store = {};
let page = open(store);
assert.deepEqual(page.levels, [], 'a first start leaves the zoom alone');
page.key('=');
page.key('+');
assert.deepEqual(page.levels, [1.2, 1.4]);
page = open(store);
assert.deepEqual(page.levels, [1.4], 'the zoom comes back');
page.key('+');
page.key('-');
assert.deepEqual(page.levels, [1.4, 1.6, 1.4]);

// Back to 100%, and it stays there.
page.key('0');
assert.equal(page.levels.at(-1), 1);
assert.deepEqual(open(store).levels, []);

// The wheel zooms only with Ctrl; sideways scrolling doesn't.
page = open({});
assert.equal(page.wheel(-120), true);
assert.equal(page.wheel(-120, false), false);
assert.equal(page.wheel(0), false);
assert.equal(page.wheel(120), true);
assert.deepEqual(page.levels, [1.2, 1]);

// A touchpad sends a burst of small events for one swipe: 30 in 300 ms are three steps.
page = open({});
for (let i = 0; i < 30; i++) assert.equal(page.wheel(-3, true, 10), true);
assert.deepEqual(page.levels, [1.2, 1.4, 1.6]);

// Command on a Mac, and plain typing never zooms.
page = open({}, { platform: 'MacIntel' });
page.key('+');
page.key('+', 'metaKey');
page.key('a', 'metaKey');
assert.deepEqual(page.levels, [1.2]);

// Limits, a damaged value, and storage that is switched off.
page = open({});
for (let i = 0; i < 9; i++) page.key('-');
assert.equal(page.levels.at(-1), 0.2);
assert.deepEqual(open({ 'aw-tauri-zoom': '400' }).levels, [10]);
assert.deepEqual(open({ 'aw-tauri-zoom': 'x' }).levels, []);
page = open({}, { broken: true });
page.key('+');
assert.deepEqual(page.levels, [1.2]);

console.log('PASS dashboard zoom survives a reload and a restart');

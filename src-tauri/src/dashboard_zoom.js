// Zoom shortcuts for the dashboard on Linux and macOS. Tauri's own script for
// these keeps the level in a variable, so a restart loses it and a reload makes
// the next step start from 100%. This one keeps it in the dashboard's localStorage.
(function () {
  var KEY = 'aw-tauri-zoom';
  var isMac = /^Mac/.test(navigator.platform);

  function clamp(level) {
    // One decimal, so that repeated steps of 0.2 don't drift.
    return Math.min(Math.max(Math.round(level * 10) / 10, 0.2), 10);
  }

  function load() {
    try {
      var level = Number(localStorage.getItem(KEY));
      return Number.isFinite(level) && level > 0 ? clamp(level) : 1;
    } catch (e) {
      return 1;
    }
  }

  function apply(level) {
    window.__TAURI_INTERNALS__
      .invoke('plugin:webview|set_webview_zoom', { value: level })
      .catch(function (e) { console.warn('Could not set the zoom', e); });
  }

  var zoom = load();

  function set(level) {
    zoom = clamp(level);
    try {
      localStorage.setItem(KEY, String(zoom));
    } catch (e) {
      // Without storage the zoom still works, until the next start.
    }
    apply(zoom);
  }

  // WebKit can retain native zoom on reload even when storage is unavailable.
  apply(zoom);

  window.addEventListener('keydown', function (event) {
    if (!(isMac ? event.metaKey : event.ctrlKey)) return;
    if (event.key === '-') set(zoom - 0.2);
    else if (event.key === '=' || event.key === '+') set(zoom + 0.2);
    else if (event.key === '0') set(1);
  });

  // A touchpad sends dozens of events for one swipe. Limit the rate to one step
  // per 100 ms; a longer gesture can still make several steps.
  var lastStep = -Infinity;
  window.addEventListener('wheel', function (event) {
    if (!event.ctrlKey || !event.deltaY) return;
    event.preventDefault();
    if (event.timeStamp - lastStep < 100) return;
    lastStep = event.timeStamp;
    set(zoom + (event.deltaY < 0 ? 0.2 : -0.2));
  }, { passive: false });
})();

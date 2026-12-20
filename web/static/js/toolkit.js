(function () {
  'use strict';

  const FALLBACK_VERSION = '4.4.2';
  const VERSION =
    (typeof GM_info !== 'undefined' && GM_info && GM_info.script && GM_info.script.version) || FALLBACK_VERSION;
  const TAG = '[Blombooru Toolkit Sharp Fork 3]';

  // Two copies of the toolkit on one page would double every feature (two
  // infinite-scroll appenders, two metadata hooks, ...). Only the first one
  // runs - disable the other copy in the userscript manager to switch builds.
  const runningBuild = document.documentElement.getAttribute('data-bbtp-version') ||
    (document.documentElement.getAttribute('data-bbtp-active') === '1' ? 'another fork' : null);
  if (runningBuild) {
    console.warn(TAG, 'v' + VERSION + ' idles: ' + runningBuild + ' is already active - disable that copy first');
    return;
  }
  document.documentElement.setAttribute('data-bbtp-version', VERSION);

  /* ------------------------------------------------------------------ *
   * Storage
   * ------------------------------------------------------------------ */

  const PREFIX = 'bbtp.';
  const LEGACY_PREFIX = 'bbt.';

  // Built-in settings: feature values come from the server settings.json
  // (`toolkit`), while localStorage only holds per-browser state (collapsed
  // sections, copied metadata snapshot, debug).
  const SERVER_CONFIG = window.BLOMBOORU_TOOLKIT || {};
  const globalValues = new Map();

  // Defined before the storage helpers: rawGet() reports failures through
  // warn(), and DEBUG is read below at load time.
  const warn = (...args) => console.warn(TAG, ...args);

  function rawGet(key, fallback) {
    try {
      if (typeof GM_getValue === 'function') return GM_getValue(key, fallback);
      const raw = localStorage.getItem(key);
      return raw === null ? fallback : JSON.parse(raw);
    } catch (err) {
      warn('read failed:', key, err);
      return fallback;
    }
  }

  function rawSet(key, value) {
    try {
      if (typeof GM_setValue === 'function') GM_setValue(key, value);
      else localStorage.setItem(key, JSON.stringify(value));
    } catch (err) {
      warn('write failed:', key, err);
    }
  }

  function applyServerConfig(cfg) {
    globalValues.clear();
    const features = cfg && typeof cfg === 'object' && cfg.features && typeof cfg.features === 'object'
      ? cfg.features
      : {};
    for (const [id, feat] of Object.entries(features)) {
      if (!feat || typeof feat !== 'object') continue;
      if (typeof feat.enabled === 'boolean') globalValues.set('on.' + id, feat.enabled);
      const settings = feat.settings && typeof feat.settings === 'object' && !Array.isArray(feat.settings)
        ? feat.settings
        : {};
      for (const [key, value] of Object.entries(settings)) {
        if (value !== undefined && value !== null) globalValues.set('s.' + id + '.' + key, value);
      }
    }
    if (cfg && typeof cfg.booru_meta_only === 'boolean') {
      globalValues.set('booru-meta-only.on', cfg.booru_meta_only);
    }
  }
  applyServerConfig(SERVER_CONFIG);

  const get = (key, fallback) => {
    if (globalValues.has(key)) return globalValues.get(key);
    return rawGet(PREFIX + key, fallback);
  };
  const set = (key, value) => {
    if (key.startsWith('on.') || key.startsWith('s.') || key === 'booru-meta-only.on') {
      globalValues.set(key, value);
      return;
    }
    rawSet(PREFIX + key, value);
  };

  function migrateLegacy() {
    if (get('migrated', false)) return;
    // The 2.x script stored toggles as "bbt.on.<id>"; carry them over once.
    const ids = ['hide-child-posts', 'save-as-jpg'];
    for (const id of ids) {
      const old = rawGet(LEGACY_PREFIX + 'on.' + id, undefined);
      if (old !== undefined && get('on.' + id, undefined) === undefined) {
        set('on.' + id, old);
      }
    }
    set('migrated', true);
  }

  /* ------------------------------------------------------------------ *
   * Logging and tuning constants
   * ------------------------------------------------------------------ */

  // Off by default. Enable with the userscript storage: GM_setValue('bbtp.debug', true).
  const DEBUG = get('debug', false);
  const log = (...args) => { if (DEBUG) console.log(TAG, ...args); };

  // Decorator hub debounce: mutations are coalesced into one decorator pass.
  const DECORATE_DEBOUNCE_MS = 40;
  // How often a quiet page (no DOM mutations) re-checks tiles near the
  // viewport edge while the user scrolls.
  const IDLE_POLL_MS = 1500;
  // Slow poll for UI that depends on state without DOM mutations
  // (admin mode, selection bar presence).
  const SLOW_POLL_MS = 2500;
  // Parallel full-file fetches / metadata fetches for gallery tiles.
  const CONCURRENCY = 2;
  // Only consider tiles within this distance of the viewport for
  // background work (child badges, hi-res renders).
  const PRELOAD_MARGIN_PX = 700;

  /* ------------------------------------------------------------------ *
   * Small helpers
   * ------------------------------------------------------------------ */

  function addStyle(id, css) {
    const old = document.getElementById(id);
    if (old) old.remove();
    const style = document.createElement('style');
    style.id = id;
    style.textContent = css;
    (document.head || document.documentElement).appendChild(style);
    return style;
  }

  // Runs fn once the DOM exists; handles being switched off before that.
  function onDom(fn) {
    let cancelled = false;
    let cleanup = null;
    let listener = null;

    const run = () => {
      if (cancelled) return;
      try {
        cleanup = fn() || null;
      } catch (err) {
        console.error(TAG, 'mount failed', err);
      }
    };

    if (document.readyState === 'loading') {
      listener = run;
      document.addEventListener('DOMContentLoaded', run, { once: true });
    } else {
      run();
    }

    return () => {
      cancelled = true;
      if (listener) document.removeEventListener('DOMContentLoaded', listener);
      const fnCleanup = cleanup;
      cleanup = null;
      if (fnCleanup) {
        try {
          fnCleanup();
        } catch (err) {
          warn('cleanup failed', err);
        }
      }
    };
  }

  // Selector for one gallery tile; the id is escaped so odd values can
  // never break out of the attribute selector.
  const tileSelector = (id) =>
    '#gallery-grid .gallery-item[data-id="' + (window.CSS && CSS.escape ? CSS.escape(String(id)) : String(id)) + '"]';

  const svgIcon = (id, size = 14) =>
    '<svg width="' + size + '" height="' + size + '" viewBox="0 0 24 24" aria-hidden="true"><use href="#' + id + '"/></svg>';

  // Blombooru serves tile thumbnails at /api/media/<id>/thumbnail, versioned
  // by the content hash so cache invalidations propagate. Raw list items
  // carry id + hash, so the URL can always be rebuilt for a tile the site's
  // factory left without a working image source.
  const thumbUrlFor = (item) => {
    const id = item && item.id;
    if (id === undefined || id === null) return '';
    return '/api/media/' + id + '/thumbnail' + (item.hash ? '?v=' + item.hash : '');
  };

  async function copyText(text) {
    try {
      if (navigator.clipboard && window.isSecureContext) {
        await navigator.clipboard.writeText(text);
        return true;
      }
    } catch (err) {
      /* fall through to the textarea trick (plain http origins) */
    }
    try {
      const area = document.createElement('textarea');
      area.value = text;
      area.setAttribute('readonly', '');
      area.style.cssText = 'position:fixed;left:-9999px;top:0;opacity:0;';
      document.body.appendChild(area);
      area.select();
      const ok = document.execCommand('copy');
      area.remove();
      return ok;
    } catch (err) {
      warn('copy failed', err);
      return false;
    }
  }

  const isGalleryPage = () =>
    location.pathname === '/' || location.pathname === '/index.html';

  const isMediaPage = () =>
    /^\/(media|shared)\/\d+/.test(location.pathname) ||
    /^\/album\/[^/]+\/media\/\d+/.test(location.pathname);

  // The script is matched broadly; only act on Blombooru pages.
  function isBlombooru() {
    if (document.getElementById('main-scroll') || document.getElementById('gallery-grid')) return true;
    return /Blombooru/i.test(document.title || '');
  }

  /* ------------------------------------------------------------------ *
   * Shared style injection for the toolkit UI
   * ------------------------------------------------------------------ */

  const UI_STYLE_ID = 'bbtp-ui-style';

  const UI_CSS = `
#bbtp-backdrop { position: fixed; inset: 0; z-index: 2147483646; display: flex; align-items: center; justify-content: center; padding: 16px; background: rgba(0,0,0,.55); font: 12px/1.45 system-ui, -apple-system, "Segoe UI", sans-serif; }
.bbtp-panel { width: 100%; max-width: 460px; max-height: 82vh; display: flex; flex-direction: column; background: var(--surface, #1e1e2e); color: var(--text, #cdd6f4); border: 1px solid var(--border, #45475a); border-radius: 8px; box-shadow: 0 16px 48px rgba(0,0,0,.65); overflow: hidden; }
.bbtp-panel header { display: flex; align-items: center; gap: 8px; padding: 10px 12px; border-bottom: 1px solid var(--border, #45475a); background: var(--surface-light, #313244); }
.bbtp-panel header strong { font-size: 13px; }
.bbtp-version { font-size: 10px; color: var(--text-tertiary, #7f849c); }
.bbtp-close { margin-left: auto; padding: 0 4px; border: 0; background: transparent; color: inherit; font-size: 18px; line-height: 1; cursor: pointer; }
.bbtp-body { overflow-y: auto; padding: 8px 12px 12px; }
.bbtp-group { margin: 12px 0 4px; padding-bottom: 4px; border-bottom: 1px solid var(--border, #45475a); font-size: 10px; letter-spacing: .08em; text-transform: uppercase; color: var(--text-tertiary, #7f849c); }
.bbtp-row { padding: 6px 0; border-bottom: 1px dashed color-mix(in srgb, var(--border, #45475a) 55%, transparent); }
.bbtp-row:last-child { border-bottom: 0; }
.bbtp-row-head { display: flex; align-items: center; gap: 8px; }
.bbtp-row-head label { flex: 1; font-size: 12px; cursor: pointer; }
.bbtp-row-head input[type=checkbox] { width: 14px; height: 14px; accent-color: var(--primary-color, #89b4fa); cursor: pointer; }
.bbtp-row.nope .bbtp-row-head label { color: var(--text-tertiary, #7f849c); }
.bbtp-here { padding: 1px 5px; border: 1px solid var(--border, #45475a); border-radius: 999px; font-size: 9px; color: var(--text-tertiary, #7f849c); }
.bbtp-opts { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; margin: 6px 0 0 22px; }
.bbtp-opt { display: flex; align-items: center; gap: 6px; font-size: 11px; color: var(--text-secondary, #bac2de); }
.bbtp-opt select { padding: 2px 4px; border: 1px solid var(--border, #45475a); border-radius: 4px; background: var(--background, #11111b); color: var(--text, #cdd6f4); font: inherit; cursor: pointer; }
.bbtp-opt input[type=range] { width: 110px; accent-color: var(--primary-color, #89b4fa); cursor: pointer; }
.bbtp-btn { padding: 3px 8px; border: 1px solid var(--border, #45475a); border-radius: 4px; background: var(--surface-light, #313244); color: var(--text, #cdd6f4); font: inherit; font-size: 11px; cursor: pointer; }
.bbtp-btn:hover { border-color: var(--primary-color, #89b4fa); }
.bbtp-danger { color: var(--red, #f38ba8); }
.bbtp-panel footer { display: flex; align-items: center; gap: 8px; padding: 8px 12px; border-top: 1px solid var(--border, #45475a); background: var(--surface-light, #313244); }
.bbtp-hint { margin-left: auto; font-size: 10px; color: var(--text-tertiary, #7f849c); }
#bbtp-gear { position: fixed; left: 12px; bottom: 12px; z-index: 2147483640; width: 32px; height: 32px; padding: 0; border: 1px solid var(--border, #45475a); border-radius: 50%; background: var(--surface, #1e1e2e); color: var(--text, #cdd6f4); font-size: 15px; line-height: 1; cursor: pointer; opacity: .55; transition: opacity .15s, transform .15s; }
#bbtp-gear:hover { opacity: 1; transform: rotate(15deg); }
.bbtp-toasts { position: fixed; right: 12px; bottom: 12px; z-index: 2147483647; display: flex; flex-direction: column; align-items: flex-end; gap: 6px; pointer-events: none; }
.bbtp-toast { max-width: 320px; padding: 6px 10px; border: 1px solid var(--border, #45475a); border-left: 3px solid var(--primary-color, #89b4fa); border-radius: 4px; background: var(--surface, #1e1e2e); color: var(--text, #cdd6f4); font: 11px/1.4 system-ui, sans-serif; box-shadow: 0 4px 16px rgba(0,0,0,.5); pointer-events: auto; animation: bbtp-toast-in .15s ease-out; }
.bbtp-toast.ok { border-left-color: var(--green, #a6e3a1); }
.bbtp-toast.err { border-left-color: var(--red, #f38ba8); }
@keyframes bbtp-toast-in { from { opacity: 0; transform: translateY(6px); } }
.bbtp-copy-row { display: flex; flex-wrap: wrap; gap: 6px; margin-top: 8px; padding-top: 8px; border-top: 1px solid var(--border, #45475a); }
.bbtp-copy-row .bbtp-btn { flex: 1 1 0; min-width: 0; padding: 6px 8px; border: 1px solid color-mix(in srgb, var(--text, #cdd6f4) 35%, var(--surface, #1e1e2e)); border-radius: 6px; background: color-mix(in srgb, var(--text, #cdd6f4) 12%, var(--surface, #1e1e2e)); color: var(--text, #cdd6f4); font-size: 12px; font-weight: 600; text-align: center; }
`;

  function addUiStyle() {
    if (!document.getElementById(UI_STYLE_ID)) addStyle(UI_STYLE_ID, UI_CSS);
  }

  /* ------------------------------------------------------------------ *
   * Toasts
   * ------------------------------------------------------------------ */

  let toastHost = null;

  function toast(message, kind) {
    if (!document.body) return;
    addUiStyle();
    if (!toastHost) {
      toastHost = document.createElement('div');
      toastHost.className = 'bbtp-toasts';
      toastHost.setAttribute('aria-live', 'polite');
      document.body.appendChild(toastHost);
    }
    // Bulk flows can fire many toasts in a row: keep the newest few.
    while (toastHost.children.length >= 4) toastHost.firstElementChild.remove();
    const el = document.createElement('div');
    el.className = 'bbtp-toast' + (kind ? ' ' + kind : '');
    el.textContent = message;
    el.title = 'Click to dismiss';
    el.addEventListener('click', () => el.remove());
    toastHost.appendChild(el);
    setTimeout(() => {
      el.style.transition = 'opacity .2s';
      el.style.opacity = '0';
      setTimeout(() => el.remove(), 220);
    }, 2400);
  }

  /* ------------------------------------------------------------------ *
   * Metadata cache: the gallery API already knows dimensions/size/tags,
   * the tiles only keep an id. Read-only capture of same-origin responses.
   * Bounded: on long SPA sessions the oldest entries are evicted first.
   * ------------------------------------------------------------------ */

  const META_CACHE_MAX = 2000;
  const metaCache = new Map();
  // Ids whose cached entry is a full detail response (has hierarchy, ...).
  // Entries that came from gallery list responses are partial: they are
  // fine for dimensions / filename but must never answer a detail lookup.
  const metaFull = new Set();

  function ingestMeta(data, full) {
    if (!data) return;
    if (Array.isArray(data.items)) {
      data.items.forEach((item) => ingestMeta(item, false));
      return;
    }
    if (data.id !== undefined && data.id !== null) {
      const key = String(data.id);
      const existing = metaCache.get(key);
      const keepFull = !full && metaFull.has(key) && !!existing;
      if (metaCache.has(key)) {
        metaCache.delete(key); // keep insertion order = recency
      } else if (metaCache.size >= META_CACHE_MAX) {
        const oldest = metaCache.keys().next().value;
        metaCache.delete(oldest);
        metaFull.delete(oldest);
      }
      // A later partial list item must not downgrade a full detail entry:
      // its fresher fields win, the detail-only fields (hierarchy, ...) stay.
      if (keepFull) {
        metaCache.set(key, Object.assign({}, existing, data));
      } else {
        metaCache.set(key, data);
        if (full) metaFull.add(key);
        else metaFull.delete(key);
      }
    }
  }

  function installFetchHook() {
    // Intentionally never restored: the hook lives for the whole page.
    // Patched on the page's own window (unsafeWindow) - assigning to the
    // sandbox window would never see the site's requests.
    const pw = pageWindow();
    if (typeof pw.fetch !== 'function' || pw.__bbtpFetchHook) return;
    pw.__bbtpFetchHook = true;
    const original = pw.fetch;
    pw.fetch = function (...args) {
      const result = original.apply(this, args);
      try {
        const url = typeof args[0] === 'string' ? args[0] : (args[0] && args[0].url) || '';
        if (/\/api\/(media|search)(\/|\?|$)/.test(url)) {
          // Only /api/media/<id> answers are full detail records.
          const isDetail = /\/api\/media\/\d+\/?(\?|$)/.test(url);
          result.then((res) => {
            try {
              res.clone().json().then((data) => ingestMeta(data, isDetail)).catch((err) => {
                log('fetch hook: response is not JSON', url, err && err.message);
              });
            } catch (err) {
              /* body already used elsewhere - ignore */
            }
          }).catch(() => { /* the page handles its own request errors */ });
        }
      } catch (err) {
        /* never break the page's own fetch */
      }
      return result;
    };
  }

  const metaGet = (id) => metaCache.get(String(id)) || null;

  // In-flight dedupe: while a metadata request is pending, every caller
  // shares the same promise instead of issuing its own copy (the
  // child-count queue and the sharp-tile queue can race on the same id).
  const metaInflight = new Map();

  // needFull: the caller needs the detail record (hierarchy, ...), so a
  // partial entry that came from a gallery list does not count as known.
  function fetchMeta(id, needFull) {
    const key = String(id);
    const known = metaGet(key);
    if (known && (!needFull || metaFull.has(key))) return Promise.resolve(known);
    const pending = metaInflight.get(key);
    if (pending) return pending;
    const promise = fetch('/api/media/' + key, { credentials: 'include' })
      .then((res) => (res.ok ? res.json() : null))
      .then((data) => {
        if (data) ingestMeta(data, true);
        return data;
      })
      .catch((err) => {
        log('metadata request failed for #' + key, err && err.message);
        return null;
      })
      .finally(() => metaInflight.delete(key));
    metaInflight.set(key, promise);
    return promise;
  }

  // Always asks the server (never the cache) and throws on failure - for
  // flows that write data back (bulk metadata copy/paste), where a stale
  // tag list would silently drop tags.
  async function fetchPostJson(id) {
    const key = String(id);
    let data = null;
    try {
      const res = await fetch('/api/media/' + key, { credentials: 'include' });
      data = res.ok ? await res.json() : null;
    } catch (err) {
      data = null;
    }
    if (!data) throw new Error('request failed');
    ingestMeta(data, true);
    return data;
  }

  /* ------------------------------------------------------------------ *
   * Settings access
   * ------------------------------------------------------------------ */

  function featureById(id) {
    return FEATURES.find((feature) => feature.id === id) || null;
  }

  function sGet(featureId, key) {
    const feature = featureById(featureId);
    const spec = feature && (feature.settings || []).find((s) => s.key === key);
    return get('s.' + featureId + '.' + key, spec ? spec.default : undefined);
  }

  function sSet(featureId, key, value) {
    set('s.' + featureId + '.' + key, value);
  }

  /* ------------------------------------------------------------------ *
   * Shared decorator hub: one MutationObserver for every feature that
   * needs to touch dynamically rendered tiles.
   * ------------------------------------------------------------------ */

  const decorators = new Set();
  let decorateQueued = false;
  let docObserver = null;

  function runDecorators() {
    for (const fn of decorators) {
      try {
        fn();
      } catch (err) {
        warn('decorator failed', err);
      }
    }
  }

  function scheduleDecorate() {
    if (decorateQueued) return;
    decorateQueued = true;
    // setTimeout rather than requestAnimationFrame: rAF is suspended in
    // background tabs, which would leave tiles undecorated until a switch.
    setTimeout(() => {
      decorateQueued = false;
      runDecorators();
    }, DECORATE_DEBOUNCE_MS);
  }

  // Mutations that only add / remove the toolkit's own elements (toasts,
  // badges, sentinel, buttons) cannot need a new decorator pass.
  function isOwnNode(node) {
    if (!node || node.nodeType !== 1) return node ? node.nodeType === 3 && !/\S/.test(node.nodeValue || '') : true;
    const id = node.id || '';
    const cls = typeof node.className === 'string' ? node.className : '';
    return id.indexOf('bbtp-') === 0 || /(^|\s)bbtp-/.test(cls) ||
      (node.tagName === 'STYLE' && id.indexOf('bbtp') === 0) ||
      (node.tagName === 'LINK' && node.rel === 'prefetch');
  }

  function onDocMutations(records) {
    for (const record of records) {
      for (const node of record.addedNodes) if (!isOwnNode(node)) return scheduleDecorate();
      for (const node of record.removedNodes) if (!isOwnNode(node)) return scheduleDecorate();
    }
  }

  function ensureDocObserver() {
    if (docObserver) return;
    docObserver = new MutationObserver(onDocMutations);
    docObserver.observe(document.documentElement, { childList: true, subtree: true });
  }

  function addDecorator(fn) {
    decorators.add(fn);
    ensureDocObserver();
    scheduleDecorate();
    return () => {
      decorators.delete(fn);
      if (!decorators.size && docObserver) {
        docObserver.disconnect();
        docObserver = null;
      }
    };
  }

  /* ------------------------------------------------------------------ *
   * Shared viewport refresher: features that care about "tiles near the
   * viewport" all need the same scroll / resize / idle-poll wiring.
   * Returns a cleanup function.
   * ------------------------------------------------------------------ */

  function bindViewportRefresher() {
    const scroller = document.getElementById('main-scroll');
    const onRefresh = () => scheduleDecorate();
    if (scroller) scroller.addEventListener('scroll', onRefresh, { passive: true });
    window.addEventListener('resize', onRefresh);
    // Belt and braces: a quiet page (everything already rendered) can
    // otherwise never re-check tiles that gained their layout late.
    const poll = setInterval(scheduleDecorate, IDLE_POLL_MS);
    return () => {
      if (scroller) scroller.removeEventListener('scroll', onRefresh);
      window.removeEventListener('resize', onRefresh);
      clearInterval(poll);
    };
  }

  /* ------------------------------------------------------------------ *
   * Background collectors (child badges, sharp tiles) must not compete
   * with the gallery's own first paint: their detail/full-file fetches
   * saturate the connection pool and main thread right while thumbnails
   * are loading, which shows up as seconds of blank page. Hold them
   * until the browser is idle after first paint.
   * ------------------------------------------------------------------ */

  let backgroundReady = false;

  function armBackgroundReady() {
    if (backgroundReady) return;
    backgroundReady = true;
    scheduleDecorate();
  }

  if (typeof requestIdleCallback === 'function') {
    requestIdleCallback(armBackgroundReady, { timeout: 1200 });
  } else {
    setTimeout(armBackgroundReady, 400);
  }

  /* ------------------------------------------------------------------ *
   * Shared bounded worker queue: processes ids with limited concurrency,
   * viewport-closest id first, each id at most once until reset. Used by
   * the child-count badges and the sharp-tile renderer.
   * ------------------------------------------------------------------ */

  function createWorkerQueue({ concurrency = CONCURRENCY, process, retries = 2 }) {
    const queued = new Set();
    const failed = new Set();
    const attempts = new Map();
    let queue = [];
    let active = 0;
    let epoch = 0; // bumped by reset() so late retry timers become no-ops

    // concurrency may be a number or a function (read per pump so a
    // settings change applies without rebuilding the queue).
    function cap() {
      return typeof concurrency === 'function' ? Math.max(1, Number(concurrency()) || 1) : concurrency;
    }

    // Visible tiles first; the queue can mix pages from different moments.
    // Priorities are computed once per sort from a single id -> tile map
    // (one grid scan) instead of a querySelector per comparison.
    function sortByPriority() {
      if (queue.length < 2) return;
      const tiles = new Map();
      const grid = document.getElementById('gallery-grid');
      if (grid) {
        for (const el of grid.querySelectorAll('.gallery-item')) {
          if (el.dataset && el.dataset.id) tiles.set(el.dataset.id, el);
        }
      }
      const viewport = window.innerHeight;
      const priority = new Map();
      for (const id of queue) {
        const item = tiles.get(String(id));
        if (!item) {
          priority.set(id, Infinity);
          continue;
        }
        const rect = item.getBoundingClientRect();
        if (rect.top >= viewport) priority.set(id, rect.top - viewport);
        else if (rect.bottom <= 0) priority.set(id, -rect.bottom);
        else priority.set(id, 0); // on screen
      }
      queue.sort((a, b) => priority.get(a) - priority.get(b));
    }

    function retryLater(id) {
      const used = (attempts.get(id) || 0) + 1;
      attempts.set(id, used);
      if (used > retries) {
        failed.add(id);
        return;
      }
      const myEpoch = epoch;
      setTimeout(() => {
        if (myEpoch !== epoch || queued.has(id) || failed.has(id)) return;
        queued.add(id);
        queue.push(id);
        pump();
      }, 2500 * used);
    }

    function pump() {
      let sorted = false;
      while (active < cap() && queue.length) {
        if (!sorted) {
          sortByPriority();
          sorted = true;
        }
        const id = queue.shift();
        queued.delete(id);
        if (failed.has(id)) continue;
        active++;
        Promise.resolve()
          .then(() => process(id))
          .then(() => attempts.delete(id))
          .catch((err) => {
            warn('queued task failed for #' + id, err);
            // Permanent failures (video tiles, deleted posts, ...) are marked
            // and never retried; transient ones get the retry backoff.
            if (err && err.permanent) failed.add(id);
            else retryLater(id);
          })
          .finally(() => {
            active--;
            pump();
          });
      }
    }

    return {
      add(id) {
        if (queued.has(id) || failed.has(id)) return false;
        queued.add(id);
        queue.push(id);
        return true;
      },
      pump,
      reset() {
        epoch++;
        queue = [];
        queued.clear();
        failed.clear();
        attempts.clear();
      },
    };
  }

  /* ================================================================== *
   * Feature: only parents in the main grid
   * ================================================================== */

  function mountHideChildPosts() {
    return onDom(() => {
      const style = addStyle(
        'bbtp-hide-children-style',
        'html.bbtp-hide-children #gallery-grid .gallery-item.child-item { display: none !important; }'
      );
      document.documentElement.classList.add('bbtp-hide-children');
      return () => {
        style.remove();
        document.documentElement.classList.remove('bbtp-hide-children');
      };
    });
  }

  /* ================================================================== *
   * Feature: child-count badge on parent tiles
   *
   * A booru set is one parent plus its children. The gallery API only says
   * whether a tile has children, so for parent tiles near the viewport
   * this fetches the detail (which includes the hierarchy) and puts the
   * size of the whole set - parent + children - in a small round badge.
   * ================================================================== */

  const childCounts = new Map();
  // AbortSignal for the per-image "load" listeners; aborted on cleanup so
  // toggling the feature off actually detaches them.
  let childBadgeAbort = new AbortController();
  const childCountQueue = createWorkerQueue({
    process: async (id) => {
      if (childCounts.has(id)) return; // fetched between add and pop
      // fetchMeta dedupes concurrent reads and ingests the response,
      // so other consumers (sharp tiles, paste flow) reuse it for free.
      // needFull: gallery list items carry no hierarchy.
      const data = await fetchMeta(id, true);
      if (!data) throw new Error('metadata request failed');
      const children = Array.isArray(data.hierarchy)
        ? data.hierarchy.filter((child) => Number(child.parent_id) === Number(id)).length
        : 0;
      childCounts.set(id, children + 1);
      paintChildBadge(id);
    },
  });

  // Rect of the actually-painted picture inside an object-fit: contain
  // <img> box (the element box fills the tile; the picture is letterboxed).
  function pictureRect(img) {
    const r = img.getBoundingClientRect();
    const nw = img.naturalWidth;
    const nh = img.naturalHeight;
    if (!r.width || !r.height || !nw || !nh) return r;
    const scale = Math.min(r.width / nw, r.height / nh);
    const width = nw * scale;
    const height = nh * scale;
    const left = r.left + (r.width - width) / 2;
    const top = r.top + (r.height - height) / 2;
    return { left, top, width, height, right: left + width, bottom: top + height };
  }

  function paintChildBadge(id) {
    const total = childCounts.get(id);
    if (!total || total < 2) return;
    const item = document.querySelector(tileSelector(id));
    if (!item || !item.classList.contains('parent-item')) return;

    let badge = item.querySelector(':scope > .bbtp-child-badge');
    if (!badge) {
      badge = document.createElement('span');
      badge.className = 'bbtp-child-badge';
      item.appendChild(badge);
    }
    badge.textContent = String(total);
    badge.title = (total - 1) + ' child post' + (total === 2 ? '' : 's');

    // Anchor the badge to the rendered picture, not the square tile: the
    // site letterboxes loaded thumbnails (object-fit: contain), so the
    // tile corners are usually empty background.
    const img = item.querySelector('img');
    const imgRect = img ? pictureRect(img) : null;
    if (imgRect && imgRect.width > 4 && imgRect.height > 4) {
      const itemRect = item.getBoundingClientRect();
      badge.style.left = 'auto';
      badge.style.top = 'auto';
      badge.style.right = Math.max(2, itemRect.right - imgRect.right + 5) + 'px';
      badge.style.bottom = Math.max(2, itemRect.bottom - imgRect.bottom + 5) + 'px';
    }
  }

  function collectChildCounts() {
    if (!backgroundReady) return;
    const grid = document.getElementById('gallery-grid');
    if (!grid) return;
    let added = false;
    for (const item of grid.querySelectorAll('.gallery-item.parent-item')) {
      const id = item.dataset && item.dataset.id;
      if (!id) continue;

      // The badge must follow the picture box, which changes when the
      // thumbnail loads or a full-render image is swapped in.
      // Double rAF: the site also flips the "loaded" fit class from its own
      // rAF handler, so this repaints after that layout settles.
      const img = item.querySelector('img');
      if (img && !img.dataset.bbtpBadgeHook) {
        img.dataset.bbtpBadgeHook = '1';
        img.addEventListener('load', () => {
          requestAnimationFrame(() => requestAnimationFrame(() => paintChildBadge(id)));
        }, { signal: childBadgeAbort.signal });
      }

      if (childCounts.has(id)) {
        paintChildBadge(id);
        continue;
      }
      const rect = item.getBoundingClientRect();
      if (rect.top > window.innerHeight + PRELOAD_MARGIN_PX || rect.bottom < -PRELOAD_MARGIN_PX) continue;
      added = childCountQueue.add(id) || added;
    }
    if (added) childCountQueue.pump();
  }

  function mountChildCountBadges() {
    return onDom(() => {
      const style = addStyle(
        'bbtp-child-count-style',
        '#gallery-grid .bbtp-child-badge {' +
          ' position: absolute; right: 7px; bottom: 7px; z-index: 4;' +
          ' min-width: 26px; height: 26px; padding: 0 7px; box-sizing: border-box;' +
          ' border-radius: 999px; background: rgba(0,0,0,.74); color: #fff;' +
          ' font: 600 13px/26px system-ui, -apple-system, "Segoe UI", sans-serif;' +
          ' text-align: center; pointer-events: none;' +
          ' box-shadow: 0 1px 3px rgba(0,0,0,.45);' +
          ' }'
      );

      const off = addDecorator(collectChildCounts);
      const unbindViewport = bindViewportRefresher();
      childBadgeAbort = new AbortController(); // fresh signal for this mount
      collectChildCounts();

      return () => {
        off();
        unbindViewport();
        childBadgeAbort.abort();
        style.remove();
        document.querySelectorAll('.bbtp-child-badge').forEach((n) => n.remove());
        // Drop the per-image hooks so a re-enable starts clean.
        document.querySelectorAll('img[data-bbtp-badge-hook]').forEach((img) => {
          delete img.dataset.bbtpBadgeHook;
        });
        childCounts.clear();
        childCountQueue.reset();
      };
    });
  }

  /* ================================================================== *
   * Selection indicator anchored to the picture box
   *
   * Tiles letterbox their image (object-fit: contain), so the stock
   * indicator at the tile's top-left corner floats in the empty void
   * beside the picture. Pin it to the rendered image's top-left instead,
   * the same anchoring the child-count badge uses for the bottom-right.
   * ================================================================== */

  let indicatorAbort = new AbortController();

  function positionSelectIndicator(item) {
    const indicator = item.querySelector(':scope > .select-indicator');
    const img = item.querySelector('img');
    if (!indicator || !img) return;
    const imgRect = pictureRect(img);
    if (!imgRect.width || imgRect.width <= 4 || imgRect.height <= 4) return;
    const itemRect = item.getBoundingClientRect();
    indicator.style.left = Math.max(2, imgRect.left - itemRect.left + 5) + 'px';
    indicator.style.top = Math.max(2, imgRect.top - itemRect.top + 5) + 'px';
    indicator.style.right = 'auto';
    indicator.style.bottom = 'auto';
  }

  function collectSelectIndicators() {
    document.querySelectorAll('.gallery-item').forEach((item) => {
      if (!item.querySelector(':scope > .select-indicator')) return;
      positionSelectIndicator(item);
      const img = item.querySelector('img');
      if (img && !img.dataset.bbtpIndicatorHook) {
        img.dataset.bbtpIndicatorHook = '1';
        img.addEventListener('load', () => {
          requestAnimationFrame(() => requestAnimationFrame(() => positionSelectIndicator(item)));
        }, { signal: indicatorAbort.signal });
      }
    });
  }

  function mountSelectIndicatorAnchor() {
    return onDom(() => {
      indicatorAbort = new AbortController();
      const off = addDecorator(collectSelectIndicators);
      const unbindViewport = bindViewportRefresher();
      collectSelectIndicators();

      return () => {
        off();
        unbindViewport();
        indicatorAbort.abort();
        document.querySelectorAll('.gallery-item .select-indicator').forEach((el) => {
          el.style.left = '';
          el.style.top = '';
          el.style.right = '';
          el.style.bottom = '';
        });
        document.querySelectorAll('img[data-bbtp-indicator-hook]').forEach((img) => {
          delete img.dataset.bbtpIndicatorHook;
        });
      };
    });
  }

  /* ================================================================== *
   * Feature: bigger previews
   * ================================================================== */

  function mountBiggerPreviews() {
    return onDom(() => {
      const size = String(sGet('bigger-previews', 'size') || '240');
      document.documentElement.style.setProperty('--bbtp-tile', size + 'px');
      document.documentElement.classList.add('bbtp-bigger-previews');
      // The site hardcodes Tailwind column counts (2/3/4/5/7/8); swapping in
      // auto-fill ties the count to the tile size instead. Phones stay 2-up.
      const style = addStyle(
        'bbtp-previews-style',
        '@media (min-width: 640px) {' +
          ' html.bbtp-bigger-previews #gallery-grid {' +
          ' grid-template-columns: repeat(auto-fill, minmax(var(--bbtp-tile, 240px), 1fr)) !important;' +
          ' }' +
          ' }'
      );
      return () => {
        style.remove();
        document.documentElement.classList.remove('bbtp-bigger-previews');
        document.documentElement.style.removeProperty('--bbtp-tile');
      };
    });
  }

  /* ================================================================== *
   * Feature: sharp large previews
   *
   * Gallery tiles get a fixed ~300px JPEG thumbnail from the server and
   * go soft whenever a tile shows more pixels than that (big tile sizes,
   * HiDPI screens). This feature detects those tiles, loads the full
   * file and renders a crisply downscaled, uncropped whole-image preview.
   * ================================================================== */

  const SERVER_THUMB_PX = 300; // Blombooru resizes every preview to this

  // session cache: media id -> { url, px } of the hi-res whole-image render.
  // Bounded: long infinite-scroll sessions would otherwise keep every blob.
  const SHARP_CACHE_MAX = 300;
  const sharpUrlCache = new Map();
  let sharpClients = 0; // mounts sharing the caches/queue

  // Put a tile back on its server thumbnail (used when a render is evicted
  // or the feature is switched off, so no tile keeps a revoked blob URL).
  function sharpRestoreImg(img) {
    if (!img || !img.dataset || img.dataset.bbtpHires === undefined) return;
    if (img.dataset.bbtpOrig) img.src = img.dataset.bbtpOrig;
    delete img.dataset.bbtpHires;
    delete img.dataset.bbtpOrig;
  }

  function sharpRemember(id, entry) {
    const previous = sharpUrlCache.get(id);
    if (previous) URL.revokeObjectURL(previous.url);
    sharpUrlCache.delete(id); // re-insert = most recent
    sharpUrlCache.set(id, entry);

    if (sharpUrlCache.size <= SHARP_CACHE_MAX) return;
    const keepBand = PRELOAD_MARGIN_PX * 3;
    for (const [oldId, cached] of sharpUrlCache) {
      if (sharpUrlCache.size <= SHARP_CACHE_MAX) break;
      if (oldId === id) continue;
      const tile = document.querySelector(tileSelector(oldId));
      if (tile) {
        const rect = tile.getBoundingClientRect();
        // Never evict tiles the user is looking at or about to scroll to.
        if (rect.bottom > -keepBand && rect.top < window.innerHeight + keepBand) continue;
        sharpRestoreImg(tile.querySelector('img'));
      }
      URL.revokeObjectURL(cached.url);
      sharpUrlCache.delete(oldId);
    }
  }

  function sharpConcurrency() {
    const value = Number(sGet('sharp-tiles', 'parallel'));
    return value >= 1 && value <= 6 ? Math.round(value) : CONCURRENCY;
  }

  const sharpQueue = createWorkerQueue({
    concurrency: sharpConcurrency,
    process: (id) => sharpProcess(id),
  });

  function sharpMode() {
    return String(sGet('sharp-tiles', 'mode') || 'auto');
  }

  function sharpMaxPx() {
    const value = Number(sGet('sharp-tiles', 'maxSize'));
    return isFinite(value) && value >= 256 ? value : 1024;
  }

  function applySharp(id) {
    const cached = sharpUrlCache.get(id);
    if (!cached) return;
    const item = document.querySelector(tileSelector(id));
    const img = item && item.querySelector('img');
    if (!img) return;
    if (img.src === cached.url) return;
    if (img.dataset.bbtpHires === undefined) img.dataset.bbtpOrig = img.getAttribute('src') || '';
    img.dataset.bbtpHires = '1';
    img.src = cached.url;
  }

  // Errors that will not get better by being retried (non-image files,
  // 4xx responses) carry permanent = true so the queue drops the id at once.
  const permanentFail = (message) => {
    const err = new Error(message);
    err.permanent = true;
    return err;
  };

  async function sharpProcess(id) {
    if (sharpUrlCache.has(id)) {
      applySharp(id);
      return;
    }
    const selector = tileSelector(id);
    // Re-resolve the tile (it may have scrolled away or been unmounted).
    const item = document.querySelector(selector);
    if (!item || !item.querySelector('img')) return;

    const dpr = window.devicePixelRatio || 1;
    const want = item.clientWidth * dpr; // pixels the tile actually shows
    if (!want) return;

    // Auto mode: skip when the thumbnail already covers the display size
    // (with a little headroom). The site letterboxes tiles with
    // object-fit: contain, so what matters is the thumbnail's long edge
    // vs the tile's device-pixel size. Checked before any fetch, so
    // tiles that stay on the thumbnail cost nothing.
    if (sharpMode() === 'auto' && want < SERVER_THUMB_PX * 1.15) return;

    // A tile that grew (setting change / window resize) may already have
    // a render from a smaller pass - only re-render when it is too small.
    // Checked before any request so a big enough render costs nothing.
    const cached = sharpUrlCache.get(id);
    if (cached && cached.px >= want) {
      applySharp(id);
      return;
    }

    // Kick off the full-file download immediately: it does not depend on
    // the metadata (only the decode step does), so both requests run in
    // parallel and the tile is ready one round-trip sooner. Abortable, so
    // a bail-out below never leaves a big download running.
    const abort = new AbortController();
    const filePromise = fetch('/api/media/' + id + '/file', { credentials: 'include', signal: abort.signal });
    filePromise.catch(() => { /* surfaced where it is awaited */ });

    let meta = metaGet(id);
    if (!meta || !meta.width || !meta.height) meta = await fetchMeta(id, true);
    if (!meta || !meta.width || !meta.height) {
      abort.abort();
      throw new Error('no media metadata');
    }

    // Render slightly above the display size so browser smoothing has
    // real pixels to work with; capped by the quality setting.
    const target = Math.min(sharpMaxPx(), Math.round(want * 1.15));

    // Whole image, aspect preserved - nothing is cropped away. The tile
    // letterboxes with object-fit: contain, so scale the long edge to the
    // tile's device-pixel size.
    const scale = Math.min(1, target / Math.max(meta.width, meta.height));
    const rw = Math.max(1, Math.round(meta.width * scale));
    const rh = Math.max(1, Math.round(meta.height * scale));

    const res = await filePromise;
    if (!res.ok) {
      const err = new Error('HTTP ' + res.status);
      // 4xx will not get better on its own; only server errors are retried.
      if (res.status >= 400 && res.status < 500) err.permanent = true;
      throw err;
    }

    // Videos etc. - the static decoder cannot help. Decided from the
    // headers, so the body of a video is never downloaded.
    const headerMime = (res.headers.get('content-type') || '').split(';')[0].trim();
    if (headerMime && !/^image\//i.test(headerMime)) {
      abort.abort();
      throw permanentFail('not a still image');
    }
    const full = await res.blob();
    const mime = full.type || headerMime || '';
    if (!/^image\//.test(mime)) throw permanentFail('not a still image');

    const fitDecode = (blob) =>
      createImageBitmap(blob, {
        resizeWidth: rw,
        resizeHeight: rh,
        resizeQuality: 'high',
      });

    let outBlob = null;
    let outType = 'image/jpeg';
    try {
      // 1. Native decode (jpg/png/webp/avif/gif, plus jxl where supported).
      outType = /image\/jxl/i.test(mime) ? 'image/jpeg' : (mime || 'image/jpeg');
      outBlob = await bitmapToBlob(await fitDecode(full), outType, 0.92);
    } catch (nativeErr) {
      if (!/jxl/i.test(mime)) throw nativeErr;
      // 2. JXL WASM fallback (~1.4MB WASM, first use only; one at a time).
      const bytes = new Uint8Array(await full.arrayBuffer());
      const pngBlob = await decodeJxlWithWasm(bytes);
      outBlob = await bitmapToBlob(await fitDecode(pngBlob), 'image/jpeg', 0.92);
    }

    const url = URL.createObjectURL(outBlob);
    sharpRemember(id, { url, px: target });

    // The tile may have been replaced while we decoded - re-check.
    applySharp(id);
  }

  function sharpCollect() {
    if (!backgroundReady) return;
    const grid = document.getElementById('gallery-grid');
    if (!grid) return;
    const mode = sharpMode();
    if (mode === 'off') return;

    let added = false;
    for (const item of grid.querySelectorAll('.gallery-item')) {
      const id = item.dataset && item.dataset.id;
      if (!id) continue;
      if (sharpUrlCache.has(id)) {
        applySharp(id);
        continue;
      }
      const img = item.querySelector('img');
      if (!img || !img.getAttribute('src')) continue;

      // Only tiles near the viewport, and (in auto mode) only tiles that
      // show more pixels than the 300px thumbnail provides.
      const rect = item.getBoundingClientRect();
      if (rect.top > window.innerHeight + PRELOAD_MARGIN_PX || rect.bottom < -PRELOAD_MARGIN_PX) continue;
      const dpr = window.devicePixelRatio || 1;
      if (mode === 'auto' && item.clientWidth * dpr < SERVER_THUMB_PX * 1.15) continue;

      added = sharpQueue.add(id) || added;
    }
    if (added) sharpQueue.pump();
  }

  function mountSharpTiles() {
    return onDom(() => {
      sharpClients++;

      // Let the browser do the smoothing (ngram filters) instead of
      // doubling up scaling artefacts.
      const style = addStyle(
        'bbtp-sharp-style',
        '#gallery-grid .gallery-item img { image-rendering: auto !important; }'
      );

      const off = addDecorator(sharpCollect);
      // Scrolling does not mutate the DOM, so poll the viewport edge.
      const unbindViewport = bindViewportRefresher();
      sharpCollect();

      return () => {
        off();
        unbindViewport();
        sharpClients--;
        style.remove();
        if (sharpClients <= 0) {
          sharpQueue.reset();
          // Put every tile back on its thumbnail BEFORE revoking, so the
          // grid never keeps a dead blob URL after the feature is stopped.
          document.querySelectorAll('#gallery-grid img[data-bbtp-hires]').forEach(sharpRestoreImg);
          for (const cached of sharpUrlCache.values()) {
            if (cached) URL.revokeObjectURL(cached.url);
          }
          sharpUrlCache.clear();
        }
      };
    });
  }

  /* ================================================================== *
   * Feature: infinite scroll for the main gallery
   *
   * Gallery.loadContent() renders one page and clears the grid, so this
   * keeps its own offset counter, asks the same endpoint with the same
   * filters / sort / search and appends the rendered items when the end of
   * the grid comes into view.
   *
   * The API accepts a `limit` query parameter (the admin "Items Per Page"
   * setting is only the default), so the request size is configurable here
   * and can be much larger than 200. Paging is offset based, so a bigger
   * limit never skips items - the overlap with the page the site already
   * rendered is deduplicated by id.
   *
   * Duplicates are impossible by construction: every id that was appended
   * is remembered (across grid re-renders too) and never appended twice. A
   * page that only repeats known items is skipped, a short/empty page ends
   * the run.
   * ================================================================== */

  function infiniteDistance() {
    const value = Number(sGet('infinite-scroll', 'distance'));
    return Number.isFinite(value) && value > 0 ? value : 800;
  }

  // The API has no upper bound on `limit`; the admin setting only caps the
  // default. 500 keeps one response at a reasonable size.
  function infiniteLimit() {
    const value = Number(sGet('infinite-scroll', 'limit'));
    return Number.isFinite(value) && value >= 50 && value <= 5000 ? Math.round(value) : 500;
  }

  function mountInfiniteScroll() {
    return onDom(() => {
      const hidePagerBar = sGet('infinite-scroll', 'pager') !== 'show';
      // The sentinel can fire the moment the first page renders if the
      // grid happens to be shorter than the viewport + margin; give the
      // first paint a grace period before auto-appending more pages.
      const mountedAt = performance.now();
      const style = addStyle(
        'bbtp-infinite-style',
        '#bbtp-load-more, #bbtp-end-of-list, #bbtp-retry-more { padding: 14px 0; text-align: center; font-size: 11px; opacity: .75; }' +
          ' #bbtp-retry-more button { cursor: pointer; text-decoration: underline; background: none; border: 0; color: inherit; font: inherit; }' +
          ' #bbtp-scroll-sentinel { height: 1px; width: 100%; pointer-events: none; grid-column: 1 / -1; }' +
          (hidePagerBar ? ' #page-nav { display: none !important; }' : '')
      );

      const gallery = () => {
        const instance = pageWindow().gallery;
        return instance && instance.elements && instance.elements.grid ? instance : null;
      };
      const gridEl = () => document.getElementById('gallery-grid');

      const seen = new Set(); // every id on screen / already appended
      let offset = 0;         // how many items the server has handed out from the top
      let lastGrid = null;
      let sawLoading = false;
      let ended = false;
      let appending = false;
      let cooldownUntil = 0;
      let raf = 0;
      let observer = null;
      // Cleared on cleanup so an in-flight page load never appends after
      // the feature was switched off.
      let stopped = false;
      // The grid's first tile id: a change means the site re-rendered the
      // content even when its isLoading window slipped past the polls.
      let firstTileId = null;
      // Until the site has rendered its own first page, our loader must not
      // run: firing earlier races the site's boot, and tiles built from the
      // raw list endpoint (in the server's default sort, not the current
      // one) can land at the top of the grid without working thumbnails -
      // a dark, empty-looking block above the real content.
      let firstRenderDone = false;

      function statusRow(text, id, retry) {
        const grid = gridEl();
        if (!grid) return;
        let row = document.getElementById(id);
        if (!row) {
          row = document.createElement('div');
          row.id = id;
          row.className = 'col-span-full';
          const sentinel = document.getElementById('bbtp-scroll-sentinel');
          if (sentinel && sentinel.parentElement === grid) sentinel.before(row);
          else grid.appendChild(row);
        }
        if (retry) {
          row.textContent = '';
          const button = document.createElement('button');
          button.type = 'button';
          button.textContent = text;
          button.addEventListener('click', () => {
            cooldownUntil = 0;
            clearStatus();
            maybeLoad(true);
          });
          row.appendChild(button);
        } else {
          row.textContent = text;
        }
      }

      function clearStatus() {
        ['bbtp-load-more', 'bbtp-end-of-list', 'bbtp-retry-more'].forEach((id) => {
          const row = document.getElementById(id);
          if (row) row.remove();
        });
      }

      const showLoader = () => statusRow('Loading more\u2026', 'bbtp-load-more', false);
      const showEnd = () => statusRow('No more posts', 'bbtp-end-of-list', false);
      const showRetry = () => statusRow('Could not load more - retry', 'bbtp-retry-more', true);
      const hideLoader = () => {
        const row = document.getElementById('bbtp-load-more');
        if (row) row.remove();
      };

      // Whichever element actually scrolls wins: the app can scroll
      // #main-scroll itself, some layouts scroll the document instead.
      function nearBottom() {
        const margin = infiniteDistance();
        const scroller = document.getElementById('main-scroll');
        if (scroller && (scroller.scrollHeight || 0) - (scroller.clientHeight || 0) > 8) {
          const room = (scroller.scrollHeight || 0) - (scroller.scrollTop || 0) - (scroller.clientHeight || 0);
          return room <= margin;
        }
        const doc = document.scrollingElement || document.documentElement;
        const room = (doc.scrollHeight || 0) - ((window.innerHeight || 0) + (window.scrollY || 0));
        return room <= margin;
      }

      function collectSeen() {
        const grid = gridEl();
        if (!grid) return;
        for (const el of grid.querySelectorAll('.gallery-item')) {
          if (el.dataset && el.dataset.id) seen.add(String(el.dataset.id));
        }
      }

      function resetSequence(g) {
        const grid = gridEl();
        const rendered = grid ? grid.querySelectorAll('.gallery-item').length : 0;
        const page = Math.max(1, Number(g && g.currentPage) || 1);
        // The site renders one page at a time; assume full pages before the
        // current one so a direct visit to ?page=N keeps its place.
        offset = page > 1 ? (page - 1) * rendered + rendered : rendered;
        ended = false;
        cooldownUntil = 0;
        seen.clear();
        collectSeen();
        clearStatus();
      }

      // offset follows the site: a load it starts itself (pager, filter,
      // sort, search) or a new grid element restarts the sequence.
      function syncState(g) {
        if (gridEl() !== lastGrid) {
          lastGrid = gridEl();
          resetSequence(g);
        }
        if (g.isLoading) {
          sawLoading = true;
          return;
        }
        if (sawLoading) {
          sawLoading = false;
          firstRenderDone = true;
          resetSequence(g);
        }
      }

      function buildUrl(g, page, limit) {
        const params = new URLSearchParams();
        params.set('page', page);
        params.set('limit', String(limit));
        if (g.currentRating) params.set('rating', g.currentRating);
        try {
          if (typeof g.appendSortParams === 'function') g.appendSortParams(params);
        } catch (err) {
          /* sort params are a bonus, the page still works without them */
        }
        const search = new URLSearchParams(location.search).get('q');
        let endpoint = '/api/media/';
        if (search) {
          endpoint = '/api/search';
          params.set('q', search);
        }
        if (g.selectedCustomFilters && g.selectedCustomFilters.size) {
          try {
            g.selectedCustomFilters.forEach((filter) => params.append('custom_filter', filter));
          } catch (err) {
            /* optional */
          }
        }
        return endpoint + '?' + params.toString();
      }

      async function fetchPage(g, page, limit) {
        const response = await fetch(buildUrl(g, page, limit), { credentials: 'include' });
        if (!response.ok) throw new Error('HTTP ' + response.status);
        return response.json();
      }

      async function loadMore(g) {
        if (stopped || appending) return;
        appending = true;
        showLoader();

        let limit = infiniteLimit();
        let appended = 0;

        try {
          // Up to three pages per trigger: a page that only repeats what is
          // already on screen is skipped instead of being appended twice.
          for (let attempt = 0; attempt < 3; attempt++) {
            if (Date.now() < cooldownUntil || offset > 500000) break;

            const page = Math.floor(offset / limit) + 1;
            const data = await fetchPage(g, page, limit);
            const items = Array.isArray(data.items) ? data.items : [];
            const pages = typeof data.pages === 'number' && data.pages > 0 ? data.pages : null;
            if (pages) g.totalPages = pages;
            if (!items.length) {
              log('infinite scroll: page', page, 'is empty - end of list');
              ended = true;
              break;
            }

            // The server may cap or ignore the requested `limit` (the admin
            // "Items Per Page" setting wins in some builds). A short page is
            // only the end of the list when the server itself says there are
            // no more pages; otherwise the slice that came back defines the
            // page size this build actually honors, and paging switches to
            // it instead of wrongly ending or looping on a repeated page.
            let short = items.length < limit;
            if (short && pages && page < pages) {
              limit = items.length;
              short = false;
            }

            // Where this slice ends on the server, even if some ids are dups.
            offset = (page - 1) * limit + items.length;

            const fresh = items.filter((item) => item && item.id !== undefined && !seen.has(String(item.id)));
            if (!fresh.length) {
              log('infinite scroll: page', page, 'repeated items already on screen - skipping ahead');
              if (short) {
                ended = true;
                break;
              }
              continue;
            }

            hideLoader();
            if (typeof g.processTagCounts === 'function') {
              try {
                g.processTagCounts(fresh);
              } catch (err) {
                /* tag counters are cosmetic */
              }
            }

            const grid = gridEl();
            if (!grid) return;
            for (const item of fresh) {
              try {
                const tile = g.createGalleryItem(item);
                if (!tile) continue;
                grid.appendChild(tile);
                // The site's own fetch pipeline enriches its list items with
                // the thumbnail URL before rendering; a raw endpoint item can
                // arrive without it, and the factory then renders an image
                // with no source - a dark, invisible tile. Rebuild it from the
                // item's own fields.
                const img = tile.querySelector ? tile.querySelector('img') : null;
                if (img && !img.getAttribute('src') && !img.getAttribute('srcset')) {
                  const thumb = thumbUrlFor(item);
                  if (thumb) img.src = thumb;
                }
                seen.add(String(item.id));
                appended++;
              } catch (err) {
                warn('infinite scroll: could not render item', err);
              }
            }

            if (short || (pages && page >= pages)) ended = true;
            // The tiles were appended after the sentinel: re-pin it to the
            // end of the grid so forced triggers keep firing at the edge.
            ensureSentinel();
            break;
          }

          if (!appended) {
            // Three pages with nothing new: the end, or a build that keeps
            // answering with the same slice. Stop instead of looping.
            ended = true;
            showEnd();
            return;
          }

          log('infinite scroll: page', Math.floor(offset / limit), '-', appended,
            'new items (limit ' + limit + ')');
          if (typeof g.refreshTagsSection === 'function') {
            Promise.resolve().then(() => g.refreshTagsSection())
              .catch((err) => log('infinite scroll: tag refresh failed', err && err.message));
          }
          if (typeof g.renderPagination === 'function') {
            try {
              g.renderPagination();
            } catch (err) {
              /* pager stays as it is */
            }
          }
          if (ended) showEnd();
        } catch (err) {
          cooldownUntil = Date.now() + 5000;
          warn('infinite scroll: request failed', err);
          showRetry();
        } finally {
          appending = false;
          hideLoader();
        }
      }

      // Appends are gated on the site's own first paint. Tiles already
      // sitting in the grid also count: when the isLoading flip slipped
      // past the polls, their presence proves the site rendered.
      function checkFirstRender() {
        if (firstRenderDone) return;
        const grid = gridEl();
        const tiles = grid ? grid.querySelectorAll('.gallery-item') : null;
        if (tiles && tiles.length) {
          firstRenderDone = true;
          log('infinite scroll: site first render seen,', tiles.length, 'tiles');
        }
      }

      // force = the sentinel saw the end of the grid, so the scroll maths do
      // not have to agree (custom scroll containers can confuse them).
      function maybeLoad(force) {
        const g = gallery();
        if (!g || appending) return;
        syncState(g);
        if (g.isLoading || ended) return;
        checkFirstRender();
        if (!firstRenderDone) return;
        if (Date.now() < cooldownUntil) return;
        if (typeof g.createGalleryItem !== 'function') return;
        if (force && performance.now() - mountedAt < 800) return;
        if (!force && !nearBottom()) return;
        loadMore(g);
      }

      let scroller = null;
      const requestLoad = (force) => {
        if (raf) return;
        raf = requestAnimationFrame(() => {
          raf = 0;
          maybeLoad(force);
        });
      };
      const onScroll = () => requestLoad(false);
      const bindScroller = () => {
        const el = document.getElementById('main-scroll');
        if (el === scroller) return;
        if (scroller) scroller.removeEventListener('scroll', onScroll);
        scroller = el;
        if (scroller) scroller.addEventListener('scroll', onScroll, { passive: true });
      };

      // A sentinel after the last tile is the most reliable trigger: an
      // IntersectionObserver against the viewport fires no matter which
      // element actually scrolls.
      function ensureSentinel() {
        const grid = gridEl();
        if (!grid) return;
        // Never pin the sentinel into an empty grid: it would become the
        // first cell and the gallery's tiles would render after it,
        // leaving a phantom empty cell until the next poll re-pins it.
        if (!grid.querySelector('.gallery-item')) return;
        let sentinel = document.getElementById('bbtp-scroll-sentinel');
        if (!sentinel) {
          sentinel = document.createElement('div');
          sentinel.id = 'bbtp-scroll-sentinel';
        }
        if (grid.lastElementChild !== sentinel) grid.appendChild(sentinel);
        if (!observer && typeof IntersectionObserver === 'function') {
          observer = new IntersectionObserver((entries) => {
            if (entries.some((entry) => entry.isIntersecting)) requestLoad(true);
          }, { root: null, rootMargin: '0px 0px ' + infiniteDistance() + 'px 0px', threshold: 0 });
          observer.observe(sentinel);
        }
      }

      // Any load the site starts itself resets our offset counter.
      function hookGallery() {
        const g = pageWindow().gallery;
        if (!g || g.__bbtpInfiniteScroll || typeof g.loadContent !== 'function') return false;
        g.__bbtpInfiniteScroll = true;
        g.__bbtpLoadContent = g.loadContent.bind(g);
        g.loadContent = function () {
          resetSequence(g);
          const result = g.__bbtpLoadContent();
          setTimeout(ensureSentinel, 0);
          return result;
        };
        return true;
      }

      function unhookGallery() {
        const g = pageWindow().gallery;
        if (!g || !g.__bbtpInfiniteScroll) return;
        if (g.__bbtpLoadContent) g.loadContent = g.__bbtpLoadContent;
        delete g.__bbtpInfiniteScroll;
        delete g.__bbtpLoadContent;
      }

      bindScroller();
      hookGallery();
      window.addEventListener('scroll', onScroll, { passive: true });
      window.addEventListener('resize', onScroll);
      // A site reload can start and finish between two polls, which the
      // isLoading window then misses entirely; the first tile's id
      // changing catches it regardless of how the site swaps content in.
      function watchFirstTile() {
        const grid = gridEl();
        if (!grid) {
          firstTileId = null;
          return;
        }
        const first = grid.querySelector('.gallery-item');
        const id = (first && first.dataset && first.dataset.id) || null;
        if (firstTileId !== null && id !== null && id !== firstTileId && !appending) {
          const g = gallery();
          if (g) {
            log('infinite scroll: first tile changed', firstTileId, '->', id, '- resetting');
            resetSequence(g);
          }
        }
        firstTileId = id;
      }

      const poll = setInterval(() => {
        bindScroller();
        hookGallery();
        watchFirstTile();
        ensureSentinel();
        maybeLoad(false);
      }, 1200);
      ensureSentinel();
      const armed = gallery();
      log('infinite scroll: armed', armed ? '(' + (armed.totalPages || 1) + ' pages, limit ' + infiniteLimit() + ')' : '(gallery not found yet)');
      maybeLoad(false);

      return () => {
        if (raf) cancelAnimationFrame(raf);
        raf = 0;
        clearInterval(poll);
        stopped = true;
        if (scroller) scroller.removeEventListener('scroll', onScroll);
        window.removeEventListener('scroll', onScroll);
        window.removeEventListener('resize', onScroll);
        unhookGallery();
        if (observer) observer.disconnect();
        observer = null;
        const sentinel = document.getElementById('bbtp-scroll-sentinel');
        if (sentinel) sentinel.remove();
        clearStatus();
        hideLoader();
        style.remove();
      };
    });
  }

  /* ================================================================== *
   * Feature: prefetch previous / next media
   * ================================================================== */

  function mountPrefetchNeighbours() {
    return onDom(() => {
      const added = new Set();
      const links = [];

      const ensure = () => {
        for (const selector of ['#nav-next-btn', '#nav-prev-btn']) {
          const link = document.querySelector(selector);
          const match = ((link && link.getAttribute('href')) || '').match(/\/media\/(\d+)/);
          if (!match) continue;
          const id = match[1];
          if (added.has(id)) continue;
          added.add(id);

          const prefetch = document.createElement('link');
          prefetch.rel = 'prefetch';
          prefetch.as = 'fetch';
          prefetch.href = '/api/media/' + id + '/file';
          document.head.appendChild(prefetch);
          links.push(prefetch);

          // Also warm the metadata so it is ready on the next page.
          fetchMeta(id); // never rejects; failures are logged inside
        }
      };

      // The nav row can be populated after load; retry on DOM changes.
      const off = addDecorator(ensure);
      ensure();

      return () => {
        off();
        links.forEach((link) => link.remove());
      };
    });
  }

  /* ================================================================== *
   * Feature: remember collapsible media sections
   * ================================================================== */

  const MEDIA_SECTIONS = [
    { button: '#hierarchy-media-toggle', panel: '#hierarchy-media-content' },
    { button: '#edit-tags-toggle', panel: '#edit-tags-content' },
    { button: '#suggested-tags-toggle', panel: '#suggested-tags-content' },
  ];

  function mountCollapseMemory() {
    return onDom(() => {
      const handlers = [];

      for (const section of MEDIA_SECTIONS) {
        const button = document.querySelector(section.button);
        const panel = document.querySelector(section.panel);
        if (!button || !panel) continue;

        const visible = () => getComputedStyle(panel).display !== 'none';

        // Prefer the site's own toggle; fall back to setting display directly
        // when the page's handler is unavailable (e.g. broken media init).
        const setVisible = (want) => {
          if (visible() === want) return;
          button.click();
          setTimeout(() => {
            if (visible() !== want) panel.style.display = want ? 'block' : 'none';
          }, 0);
        };

        const saved = get('collapse.' + section.panel, null);
        if (saved === 'closed') setVisible(false);
        else if (saved === 'open') setVisible(true);

        const onToggle = () => {
          const before = visible();
          setTimeout(() => {
            let after = visible();
            if (after === before) {
              panel.style.display = before ? 'none' : 'block';
              after = !before;
            }
            set('collapse.' + section.panel, after ? 'open' : 'closed');
          }, 0);
        };
        button.addEventListener('click', onToggle);
        handlers.push([button, onToggle]);
      }

      return () => handlers.forEach(([button, handler]) => button.removeEventListener('click', handler));
    });
  }

  /* ================================================================== *
   * Feature: sticky media sidebar
   * ================================================================== */

  function mountStickySidebar() {
    return onDom(() => {
      if (!isMediaPage()) return () => {};
      const info = document.getElementById('media-info-content');
      const column = info && info.parentElement && info.parentElement.parentElement;
      if (!column) return () => {};

      column.classList.add('bbtp-media-sidebar');
      document.documentElement.classList.add('bbtp-sticky-sidebar');
      // No max-height / overflow here on purpose: an inner scrollbar made the
      // info column look different from the stock page.
      const style = addStyle(
        'bbtp-sticky-style',
        '@media (min-width: 1024px) {' +
          ' html.bbtp-sticky-sidebar .bbtp-media-sidebar {' +
          ' position: sticky; top: 57px; align-self: start;' +
          ' }' +
          ' }'
      );

      return () => {
        column.classList.remove('bbtp-media-sidebar');
        document.documentElement.classList.remove('bbtp-sticky-sidebar');
        style.remove();
      };
    });
  }

  /* ================================================================== *
   * Shared media-page helpers (copy tools + converter use these)
   * ================================================================== */

  function mediaPageId() {
    const match = location.pathname.match(/\/media\/(\d+)/);
    return match ? match[1] : null;
  }

  function pageDownloadButton() {
    return document.getElementById('download-btn');
  }

  function mediaTags() {
    return [...document.querySelectorAll('#tags-container .tag-list a')]
      .map((a) => (a.textContent || '').trim())
      .filter(Boolean);
  }

  function mediaFilename() {
    const download = pageDownloadButton();
    if (download && download.getAttribute('download')) return download.getAttribute('download');
    const id = mediaPageId();
    const meta = id && metaGet(id);
    if (meta && meta.filename) return meta.filename;
    // Fallback used to name converted files ("media-123"); copy tools
    // treat it as a real value instead of "nothing to copy".
    return id ? 'media-' + id : '';
  }

  function mediaSource() {
    const input = document.getElementById('source-input');
    if (input && input.value && input.value.trim()) return input.value.trim();
    const id = mediaPageId();
    const meta = id && metaGet(id);
    if (meta && meta.source) return meta.source;
    const display = document.getElementById('source-display-text');
    if (display && display.textContent.trim()) return display.textContent.trim();
    return '';
  }

  /* ================================================================== *
   * Feature: copy tools on media pages
   * ================================================================== */

  function mountCopyTools() {
    return onDom(() => {
      const onClick = async (event) => {
        const button = event.target.closest && event.target.closest('[data-bbtp-copy]');
        if (!button) return;
        event.preventDefault();
        const what = button.getAttribute('data-bbtp-copy');
        let text = '';
        if (what === 'tags') text = mediaTags().join(' ');
        else if (what === 'source') text = mediaSource();
        else text = mediaFilename();
        if (!text) {
          toast('Nothing to copy', 'err');
          return;
        }
        const ok = await copyText(text);
        toast(ok ? 'Copied ' + what : 'Copy failed', ok ? 'ok' : 'err');
      };

      const ensure = () => {
        const info = document.getElementById('media-info-content');
        if (!info || info.querySelector('.bbtp-copy-row')) return;
        const row = document.createElement('div');
        row.className = 'bbtp-copy-row';
        row.innerHTML =
          '<button type="button" class="bbtp-btn" data-bbtp-copy="tags">Copy tags</button>' +
          '<button type="button" class="bbtp-btn" data-bbtp-copy="source">Copy source</button>' +
          '<button type="button" class="bbtp-btn" data-bbtp-copy="filename">Copy filename</button>';
        row.addEventListener('click', onClick);
        info.appendChild(row);
      };

      // The sidebar can be re-rendered after load; keep the row present.
      const off = addDecorator(ensure);
      ensure();

      return () => {
        off();
        document.querySelectorAll('.bbtp-copy-row').forEach((row) => row.remove());
      };
    });
  }

  /* ================================================================== *
   * Feature: bulk copy / paste post metadata (parent -> children)
   *
   * Booru sets usually have one parent picture and several child posts
   * that should share the same tags, rating, source and description.
   * Two buttons are added to the gallery's selection bar: select the
   * parent and "Copy Metadata", then select the children and
   * "Paste Metadata" to apply it to every selected post.
   * ================================================================== */

  const POST_META_KEY = 'post-meta';
  const POST_META_MARK = 'bbtp.post-meta';

  const postTagNames = (media) =>
    (media && Array.isArray(media.tags) ? media.tags : [])
      .map((tag) => tag.name)
      .filter(Boolean);

  function postSnapshot(media) {
    return {
      mark: POST_META_MARK,
      version: 1,
      from: Number(media.id),
      filename: media.filename || '',
      tags: postTagNames(media),
      rating: media.rating || '',
      source: media.source || '',
      description: media.description || '',
      at: Date.now(),
    };
  }

  function storedPostMeta() {
    const value = get(POST_META_KEY, null);
    return value && value.mark === POST_META_MARK && Array.isArray(value.tags) ? value : null;
  }

  function selectedPostIds() {
    const ids = new Set();
    for (const name of ['gallery', 'albumViewer', 'tagsGallery']) {
      const instance = pageWindow()[name];
      if (!instance || !instance.selectedItems || typeof instance.selectedItems.forEach !== 'function') continue;
      instance.selectedItems.forEach((id) => {
        const value = Number(id);
        if (value) ids.add(value);
      });
    }
    if (ids.size) return [...ids];

    // Fallback for grids that do not expose their selection set.
    document.querySelectorAll('.gallery-item.selected').forEach((item) => {
      const value = Number(item.dataset && item.dataset.id);
      if (value) ids.add(value);
    });
    return [...ids];
  }

  function activeGalleries() {
    return ['gallery', 'albumViewer', 'tagsGallery']
      .map((name) => pageWindow()[name])
      .filter((instance) => instance && typeof instance.loadContent === 'function');
  }

  function refreshGalleries() {
    const galleries = activeGalleries();
    if (!galleries.length) {
      // No scriptable grid exposed - fall back to a plain reload.
      location.reload();
      return;
    }
    for (const gallery of galleries) {
      try {
        if (typeof gallery.clearSelection === 'function') gallery.clearSelection();
        gallery.loadContent();
      } catch (err) {
        /* one broken grid must not stop the others */
      }
    }
  }

  function syncPostMetaButtons() {
    const paste = document.getElementById('bbtp-bulk-meta-paste');
    const one = document.getElementById('bbtp-bulk-meta-children');
    const snapshot = storedPostMeta();
    const source = snapshot
      ? '#' + snapshot.from + (snapshot.filename ? ' (' + snapshot.filename + ')' : '')
      : '';

    if (paste) {
      paste.title = snapshot
        ? 'Apply tags, rating, source and description copied from ' + source + ' to the selected posts'
        : 'Select the parent post and click Copy Metadata first';
    }
    if (one) {
      one.title = 'Copy tags, rating, source and description from the selected parent to all of its children' +
        (snapshot ? ' (last copied from ' + source + ')' : '');
    }
  }

  async function copyPostMetaFromSelection() {
    const ids = selectedPostIds();
    if (ids.length !== 1) {
      toast(ids.length ? 'Select exactly one post to copy from' : 'Select the parent post first', 'err');
      return;
    }
    const id = ids[0];
    try {
      const media = await fetchPostJson(id);
      const snapshot = postSnapshot(media);
      set(POST_META_KEY, snapshot);
      // Also put it on the OS clipboard; paste itself reads the stored copy
      // because browsers block clipboard reads on plain http origins.
      await copyText(JSON.stringify(snapshot, null, 2));
      toast('Copied ' + snapshot.tags.length + ' tags + metadata from #' + id, 'ok');
      syncPostMetaButtons();
    } catch (err) {
      toast('Copy failed: ' + (err.message || 'request failed'), 'err');
    }
  }

  function mergeTagNames(current, incoming) {
    const seen = new Set(current.map((name) => name.toLowerCase()));
    const merged = current.slice();
    for (const name of incoming) {
      const key = name.toLowerCase();
      if (seen.has(key)) continue;
      seen.add(key);
      merged.push(name);
    }
    return merged;
  }

  // Guard rails shared by both apply flows: warn on tag replacement and
  // on very large batches.
  function confirmApply(count, noun, fromId, replace) {
    if (replace && count > 1 &&
        !window.confirm('Replace ALL tags on ' + count + ' ' + noun + ' with the tags from #' + fromId + '?')) {
      return false;
    }
    if (count > 50 &&
        !window.confirm('Apply the metadata from #' + fromId + ' to ' + count + ' ' + noun + '?')) {
      return false;
    }
    return true;
  }

  // Apply one snapshot to one post via PATCH. In merge mode the post's
  // current tags are fetched first so nothing is silently dropped.
  async function patchPostMeta(id, snapshot, replace) {
    let body;
    if (replace) {
      body = {
        tags: snapshot.tags,
      };
    } else {
      const target = await fetchPostJson(id);
      body = {
        tags: mergeTagNames(postTagNames(target), snapshot.tags),
      };
    }
    if (snapshot.rating) body.rating = snapshot.rating;
    // Only overwrite source / description when the copied post has one,
    // so pasting never wipes information the target already had.
    if (snapshot.source) body.source = snapshot.source;
    if (snapshot.description) body.description = snapshot.description;

    const res = await fetch('/api/media/' + id, {
      method: 'PATCH',
      credentials: 'include',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    });
    if (!res.ok) {
      const error = await res.json().catch(() => ({}));
      throw new Error(error.detail || 'HTTP ' + res.status);
    }
    // The post changed on the server: drop the cached copy.
    metaCache.delete(String(id));
    metaFull.delete(String(id));
  }

  // Sequentially apply a snapshot to a list of post ids, keeping the
  // button label as a progress indicator. summarize(ok, failed) builds
  // the result toast (text + kind).
  async function applyMetaToPosts(ids, snapshot, replace, button, summarize) {
    const label = button ? button.textContent : '';
    let ok = 0;
    let failed = 0;

    if (button) button.disabled = true;
    try {
      for (let i = 0; i < ids.length; i++) {
        if (button) button.textContent = 'Pasting ' + (i + 1) + '/' + ids.length + '\u2026';
        try {
          await patchPostMeta(ids[i], snapshot, replace);
          ok++;
        } catch (err) {
          failed++;
          console.warn(TAG, 'metadata paste failed for #' + ids[i], err);
        }
      }
    } finally {
      if (button) {
        button.textContent = label;
        button.disabled = false;
      }
    }

    const [text, kind] = summarize(ok, failed);
    toast(text, kind);
    refreshGalleries();
  }

  async function pastePostMetaToSelection(button) {
    const ids = selectedPostIds();
    if (!ids.length) {
      toast('Select at least one post first', 'err');
      return;
    }

    const snapshot = storedPostMeta();
    if (!snapshot) {
      toast('Nothing copied yet - select the parent and click Copy Metadata first', 'err');
      return;
    }

    const replace = sGet('post-meta', 'tags') === 'replace';
    if (!confirmApply(ids.length, 'posts', snapshot.from, replace)) return;

    await applyMetaToPosts(ids, snapshot, replace, button, (ok, failed) => [
      'Pasted metadata into ' + ok + ' post' + (ok === 1 ? '' : 's') +
        (failed ? ' (' + failed + ' failed)' : ''),
      failed ? 'err' : 'ok',
    ]);
  }

  // One-button flow used when "Only parents" hides the children: select the
  // parent, click once, and its metadata is applied to every child.
  async function copyPostMetaToChildren(button) {
    const ids = selectedPostIds();
    if (ids.length !== 1) {
      toast(ids.length ? 'Select exactly one parent post' : 'Select the parent post first', 'err');
      return;
    }
    const parentId = ids[0];

    let parent;
    try {
      parent = await fetchPostJson(parentId);
    } catch (err) {
      toast('Copy to children failed: ' + (err.message || 'request failed'), 'err');
      return;
    }

    const children = (Array.isArray(parent.hierarchy) ? parent.hierarchy : [])
      .filter((child) => Number(child.parent_id) === Number(parentId));
    if (!children.length) {
      toast('#' + parentId + ' has no child posts', 'err');
      return;
    }

    const snapshot = postSnapshot(parent);
    set(POST_META_KEY, snapshot);
    await copyText(JSON.stringify(snapshot, null, 2));

    const replace = sGet('post-meta', 'tags') === 'replace';
    if (!confirmApply(children.length, 'children', parentId, replace)) return;

    const childIds = children.map((child) => child.id);
    await applyMetaToPosts(childIds, snapshot, replace, button, (ok, failed) => [
      'Copied metadata from #' + parentId + ' into ' + ok + ' child' + (ok === 1 ? '' : 'ren') +
        (failed ? ' (' + failed + ' failed)' : ''),
      failed ? 'err' : 'ok',
    ]);
  }

  function mountPostMetaTools() {
    return onDom(() => {
      const style = addStyle(
        'bbtp-post-meta-style',
        '#bbtp-bulk-meta-copy:disabled, #bbtp-bulk-meta-paste:disabled { opacity: .5; cursor: not-allowed; }'
      );

      const onClick = (event) => {
        const button = event.target.closest && event.target.closest('[data-bbtp-bulk-meta]');
        if (!button) return;
        event.preventDefault();
        event.stopPropagation();
        const action = button.getAttribute('data-bbtp-bulk-meta');
        if (action === 'copy') copyPostMetaFromSelection();
        else if (action === 'paste') pastePostMetaToSelection(button);
        else copyPostMetaToChildren(button);
      };

      const adminMode = () => {
        const siteApp = pageWindow().app;
        if (siteApp && typeof siteApp.isAdminMode === 'boolean') return siteApp.isAdminMode;
        return document.body.classList.contains('admin-mode');
      };

      const makeButton = (id, action, label, title) => {
        const button = document.createElement('button');
        button.type = 'button';
        button.id = id;
        button.className = 'btn px-3 py-1 cursor-pointer';
        button.setAttribute('data-bbtp-bulk-meta', action);
        button.textContent = label;
        button.title = title;
        return button;
      };

      const insertButton = (row, button) => {
        // Keep the destructive button last, like the stock bar.
        const del = document.getElementById('bulk-delete-btn');
        if (del && del.parentElement === row) del.before(button);
        else row.appendChild(button);
      };

      const ensure = () => {
        const bar = document.getElementById('bulk-actions');
        if (!bar) return;
        // The tags gallery uses the same bar but holds tags, not media posts.
        if (!document.getElementById('bulk-delete-btn') && !document.getElementById('bulk-remove-btn')) return;

        if (!adminMode()) {
          bar.querySelectorAll('[data-bbtp-bulk-meta]').forEach((btn) => btn.remove());
          return;
        }

        const row = bar.querySelector('div');
        if (!row) return;

        // Both workflows live side by side: the manual Copy / Paste pair and
        // the one-click "copy to all children" button.
        if (!document.getElementById('bbtp-bulk-meta-copy')) {
          insertButton(row, makeButton(
            'bbtp-bulk-meta-copy',
            'copy',
            'Copy Metadata',
            'Copy tags, rating, source and description from the selected post'
          ));
        }
        if (!document.getElementById('bbtp-bulk-meta-paste')) {
          insertButton(row, makeButton(
            'bbtp-bulk-meta-paste',
            'paste',
            'Paste Metadata',
            'Apply the copied metadata to the selected posts'
          ));
        }
        if (!document.getElementById('bbtp-bulk-meta-children')) {
          insertButton(row, makeButton(
            'bbtp-bulk-meta-children',
            'children',
            'Copy Metadata to Children',
            'Copy tags, rating, source and description from the selected parent to all of its child posts'
          ));
        }

        syncPostMetaButtons();
      };

      document.addEventListener('click', onClick, true);
      const off = addDecorator(ensure);
      ensure();
      // Admin mode and the selection bar can change without a childList
      // mutation, so re-check on a slow poll as well.
      const retries = [400, 1200, 2500].map((ms) => setTimeout(ensure, ms));
      const poll = setInterval(ensure, SLOW_POLL_MS);

      return () => {
        document.removeEventListener('click', onClick, true);
        off();
        retries.forEach(clearTimeout);
        clearInterval(poll);
        style.remove();
        document.querySelectorAll('[data-bbtp-bulk-meta]').forEach((btn) => btn.remove());
      };
    });
  }

  /* ================================================================== *
   * Feature: booru import without the picture
   *
   * Blombooru's Admin > Content "URL Import" box fetches a booru post's
   * tags, rating and source and then downloads the full file straight into
   * the upload queue. With this switch on, the download is skipped: the
   * metadata becomes a queue card that you attach your own file to (a JXL
   * you converted yourself, a re-encode, ...).
   *
   * The hook sits on UrlImporter.addToQueue(), i.e. after Blombooru has
   * fetched the metadata, so pasting, Enter, the Fetch button and batch
   * .txt URL lists all take the same path. Direct media URLs (not booru
   * posts) still import the normal way.
   * ================================================================== */

  const META_ONLY_KEY = 'booru-meta-only.on';
  const META_CARD_ATTR = 'data-bbtp-meta';
  const metaCards = []; // pending metadata cards, page lifetime
  let metaSeq = 0;
  let metaHooksPoll = null;

  // Page objects are patched through unsafeWindow when the managers give us
  // an isolated sandbox: assigning to a page object through the sandbox
  // `window` stays invisible to the page under Firefox/Xray, which is why
  // 3.9.0/3.9.1 could not stop the download there.
  function pageWindow() {
    if (typeof unsafeWindow !== 'undefined' && unsafeWindow) return unsafeWindow;
    return window;
  }

  // On by default: the checkbox in the URL import box is the switch users
  // see, and the whole point of this feature is to not download the file.
  const metaOnlyOn = () => !!get(META_ONLY_KEY, true);

  // Batch .txt imports queue dozens of posts at once; toast only once per
  // burst instead of one message per URL.
  let metaLastToastAt = 0;
  function metaQuiet() {
    const now = Date.now();
    if (now - metaLastToastAt < 1500) return true;
    metaLastToastAt = now;
    return false;
  }

  const metaEsc = (value) =>
    String(value == null ? '' : value)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');

  function metaHost(url) {
    try {
      return new URL(url).hostname;
    } catch (err) {
      return '';
    }
  }

  function metaFromPost(post) {
    const tags = (post.tags || [])
      .filter((tag) => tag && tag.name)
      .map((tag) => ({ name: tag.name, category: tag.category || 'general' }));
    return {
      key: 'bbtp-meta-' + (++metaSeq),
      source: post.source || post.booru_url || '',
      filename: post.filename || 'booru-post',
      tags,
      rating: post.rating || 'safe',
      description: post.description || '',
      postedAt: post.uploaded_at || null,
      width: post.width || 0,
      height: post.height || 0,
    };
  }

  function metaCardEl(meta) {
    const card = document.createElement('div');
    card.className = 'upload-thumb-card surface border relative flex flex-col';
    card.setAttribute(META_CARD_ATTR, meta.key);

    const names = meta.tags.map((tag) => tag.name);
    const dims = meta.width && meta.height ? meta.width + 'x' + meta.height : '';
    card.title = [names.join(' '), dims, meta.source].filter(Boolean).join('\n');

    card.innerHTML =
      '<div class="relative w-full aspect-square overflow-hidden flex flex-col items-center justify-center gap-1 px-2 text-center"' +
        ' style="background-image: repeating-linear-gradient(45deg, transparent, transparent 6px, rgba(127,127,127,.08) 6px, rgba(127,127,127,.08) 12px);">' +
        '<span class="text-[10px] font-bold uppercase tracking-wider">No image</span>' +
        '<span class="text-[10px] text-secondary">' + metaEsc(meta.tags.length) + ' tags &middot; ' + metaEsc(meta.rating) + '</span>' +
        (dims ? '<span class="text-[10px] text-secondary">' + metaEsc(dims) + '</span>' : '') +
        '<span class="text-[10px] text-secondary truncate w-full">' + metaEsc(metaHost(meta.source)) + '</span>' +
      '</div>' +
      '<div class="p-1 border-t text-[10px] truncate font-mono text-secondary" title="' + metaEsc(meta.filename) + '">' +
        metaEsc(meta.filename) +
      '</div>' +
      '<div class="flex gap-1 p-1">' +
        '<button type="button" class="btn-primary flex-1 px-1 py-0.5 text-[10px] cursor-pointer bbtp-meta-attach">Attach file</button>' +
        '<button type="button" class="btn px-1.5 py-0.5 text-[10px] cursor-pointer bbtp-meta-drop" title="Remove this card">&times;</button>' +
      '</div>' +
      '<div class="bbtp-meta-apply-row p-1 pt-0" style="display:none;">' +
        '<button type="button" class="btn w-full px-1 py-0.5 text-[10px] cursor-pointer bbtp-meta-apply">Apply to 0 files</button>' +
      '</div>';

    const fileInput = document.createElement('input');
    fileInput.type = 'file';
    fileInput.accept = 'image/*,video/*';
    fileInput.style.display = 'none';
    card.appendChild(fileInput);

    fileInput.addEventListener('change', () => {
      const file = fileInput.files && fileInput.files[0];
      if (file) attachMetaFile(meta, file);
    });

    card.querySelector('.bbtp-meta-attach').addEventListener('click', (event) => {
      event.stopPropagation();
      fileInput.click();
    });
    card.querySelector('.bbtp-meta-drop').addEventListener('click', (event) => {
      event.stopPropagation();
      dropMetaCard(meta, false);
    });

    const applyButton = card.querySelector('.bbtp-meta-apply');
    if (applyButton) {
      applyButton.addEventListener('click', (event) => {
        event.stopPropagation();
        const items = metaStagedItems();
        if (!items.length) return;
        applyMetaToItems(meta, items).then((count) => {
          metaSyncApplyButtons();
          toast('Filled ' + count + ' queued file' + (count === 1 ? '' : 's') + ' with ' +
            meta.tags.length + ' tags, rating ' + meta.rating + ' and the source', 'ok');
        }).catch((err) => {
          toast('Could not fill the queue: ' + ((err && err.message) || err), 'err');
        });
      });
    }

    // Dropping the file straight onto the card works as well.
    card.addEventListener('dragover', (event) => {
      event.preventDefault();
      event.stopPropagation();
      card.classList.add('border-primary');
    });
    card.addEventListener('dragleave', () => card.classList.remove('border-primary'));
    card.addEventListener('drop', (event) => {
      event.preventDefault();
      event.stopPropagation();
      card.classList.remove('border-primary');
      const file = event.dataTransfer && event.dataTransfer.files && event.dataTransfer.files[0];
      if (file) attachMetaFile(meta, file);
    });

    // A metadata card is not a real queue item: never let the grid's own
    // click / selection handling see it.
    card.addEventListener('click', (event) => event.stopPropagation());
    return card;
  }

  const META_FALLBACK_ID = 'bbtp-meta-pending';

  // The cards normally live inside Blombooru's staged-media grid. If that
  // grid is missing (different Blombooru version, queue not booted yet), the
  // cards go into a strip under the URL import box instead, so a pasted link
  // never ends up invisible.
  function metaFallbackHost() {
    const section = document.getElementById('url-import-section');
    if (!section) return null;
    let host = document.getElementById(META_FALLBACK_ID);
    if (host) return host;
    host = document.createElement('div');
    host.id = META_FALLBACK_ID;
    host.className = 'mt-3';
    host.innerHTML =
      '<p class="text-xs font-bold uppercase tracking-wider mb-2">Waiting for a file</p>' +
      '<div id="' + META_FALLBACK_ID + '-grid" class="grid grid-cols-3 sm:grid-cols-5 gap-2"></div>';
    const status = section.querySelector('#url-import-status');
    if (status) section.insertBefore(host, status);
    else section.appendChild(host);
    return host;
  }

  function metaPaint() {
    const grid = document.getElementById('upload-thumbnail-grid');
    const fallback = document.getElementById(META_FALLBACK_ID);

    if (!metaCards.length) {
      if (fallback) fallback.remove();
      return;
    }
    // Once the real queue grid exists the strip is redundant.
    if (grid && fallback) fallback.remove();

    const host = grid || (metaFallbackHost() && document.getElementById(META_FALLBACK_ID + '-grid'));
    if (!host) return;

    for (const meta of metaCards) {
      const selector = '[' + META_CARD_ATTR + '="' + meta.key + '"]';
      const card = document.querySelector(selector);
      if (!card) {
        host.appendChild(metaCardEl(meta));
      } else if (grid && card.parentElement !== grid) {
        // The staged-media grid came up after the card was created.
        grid.appendChild(card);
      }
    }
    metaSyncApplyButtons();
  }

  // The staged-media section belongs to Blombooru: it may only be force-opened
  // for a pending card, and closed again only when we opened it and can prove
  // the upload session is empty. Whatever the site shows is never hidden here.
  let metaSectionForced = false;

  function metaSyncVisibility() {
    const section = document.getElementById('upload-review-section');
    if (!section) return;

    if (metaCards.length) {
      if (section.style.display === 'none') {
        section.style.display = 'block';
        metaSectionForced = true;
      }
      return;
    }

    if (!metaSectionForced) return;

    let known = false;
    let idle = false;
    try {
      const uploader = pageWindow().uploaderInstance;
      const session = uploader && uploader.session;
      if (session && typeof session.getItemCount === 'function') {
        known = true;
        idle = !uploader.isProcessingFiles && session.getItemCount() === 0;
      }
    } catch (err) {
      known = false;
    }

    if (known && idle) {
      section.style.display = 'none';
      metaSectionForced = false;
    }
  }

  function dropMetaCard(meta, silent) {
    const index = metaCards.indexOf(meta);
    if (index >= 0) metaCards.splice(index, 1);
    const card = document.querySelector('[' + META_CARD_ATTR + '="' + meta.key + '"]');
    if (card) card.remove();
    metaSyncVisibility();
    if (!silent) toast('Metadata card removed');
  }

  function attachMetaFile(meta, file) {
    const uploader = pageWindow().uploaderInstance;
    if (!uploader || typeof uploader.addBooruImport !== 'function') {
      toast('The upload queue is still loading - try again in a moment', 'err');
      return;
    }

    const hints = {};
    for (const tag of meta.tags) hints[tag.name.toLowerCase()] = tag.category;

    // Prefer the original method when the metadata-only guard is installed,
    // otherwise attaching would be caught by it as another booru import.
    const add = uploader.__bbtpAddBooruImport || uploader.addBooruImport;
    // Same shape the site's own URL import uses, minus file_url.
    add.call(uploader, file, {
      rating: meta.rating,
      source: meta.source,
      tags: meta.tags.map((tag) => tag.name),
      description: meta.description,
      categoryHints: hints,
      booru_date: meta.postedAt,
    }).then((item) => {
      if (!item) return;
      dropMetaCard(meta, true);
      toast('Queued ' + file.name + ' with ' + meta.tags.length + ' tags', 'ok');
    }).catch((err) => {
      toast('Attach failed: ' + ((err && err.message) || 'upload failed'), 'err');
    });
  }

  function metaStagedItems() {
    const uploader = pageWindow().uploaderInstance;
    const session = uploader && uploader.session;
    if (!session || typeof session.getAllItems !== 'function') return [];
    try {
      const items = session.getAllItems();
      return Array.isArray(items) ? items.filter((item) => item && item.item_id !== undefined) : [];
    } catch (err) {
      return [];
    }
  }

  // Fills tags / rating / source (and a description when the targets have
  // none yet) into staged queue items through the session's bulk edit.
  async function applyMetaToItems(meta, items) {
    const uploader = pageWindow().uploaderInstance;
    const session = uploader && uploader.session;
    if (!session || typeof session.bulkUpdate !== 'function') {
      throw new Error('this Blombooru build has no bulk queue edit');
    }
    const ids = items.map((item) => item.item_id);
    if (!ids.length) return 0;

    const update = { add_tags: meta.tags.map((tag) => tag.name) };
    if (meta.rating) update.rating = meta.rating;
    if (meta.source) update.source = meta.source;
    if (meta.description && items.every((item) => !item.description)) {
      update.description = meta.description;
    }

    await session.bulkUpdate(ids, update);
    return ids.length;
  }

  function metaSyncApplyButtons() {
    if (!metaCards.length) return;
    const count = metaStagedItems().length;
    document.querySelectorAll('.upload-thumb-card[' + META_CARD_ATTR + '] .bbtp-meta-apply-row').forEach((row) => {
      row.style.display = count ? '' : 'none';
      const button = row.querySelector('.bbtp-meta-apply');
      if (button) button.textContent = 'Apply to ' + count + ' file' + (count === 1 ? '' : 's');
    });
  }

  function queueMetaCard(post) {
    const meta = metaFromPost(post);
    if (meta.source && metaCards.some((card) => card.source === meta.source)) {
      if (metaQuiet()) return;
      toast('That post is already waiting for a file', 'err');
      return;
    }

    // Files are already waiting in the queue: put the metadata into them
    // instead of adding another card that nobody would attach anything to.
    const staged = metaStagedItems();
    if (staged.length) {
      applyMetaToItems(meta, staged).then((count) => {
        if (metaQuiet()) return;
        toast('Filled ' + count + ' queued file' + (count === 1 ? '' : 's') + ' with ' +
          meta.tags.length + ' tags, rating ' + meta.rating + ' and the source', 'ok');
      }).catch((err) => {
        warn('metadata apply failed', err);
        metaCards.push(meta);
        metaPaint();
        metaSyncVisibility();
        toast('Could not fill the queued files (' + ((err && err.message) || err) + ') - kept the metadata on a card', 'err');
      });
      log('applied metadata only for', meta.filename, 'to', staged.length, 'staged files');
      return;
    }

    metaCards.push(meta);
    metaPaint();
    metaSyncVisibility();
    log('queued metadata only for', meta.filename, '(' + meta.tags.length + ' tags)');
    if (metaQuiet()) return;
    toast('Queued metadata only: ' + meta.tags.length + ' tags - attach your file to the new card', 'ok');
  }

  // The page defines UrlImporter in a classic script, so the instance is
  // patched through window.urlImporter (no access to the class binding).
  function hookUrlImporter() {
    const importer = pageWindow().urlImporter;
    if (!importer || importer.__bbtpMetaOnly || typeof importer.addToQueue !== 'function') return false;

    importer.__bbtpMetaOnly = true;
    importer.__bbtpAddToQueue = importer.addToQueue.bind(importer);
    importer.addToQueue = function (media, signal) {
      if (!metaOnlyOn() || !media || !media.is_booru_post) {
        return importer.__bbtpAddToQueue(media, signal);
      }
      // Never reject the page's own import promise: the metadata was fetched,
      // so the worst case here is a missing card, not a failed import.
      try {
        queueMetaCard(media);
      } catch (err) {
        warn('metadata card failed', err);
        toast('Only the metadata was fetched, but the queue card failed: ' + ((err && err.message) || err), 'err');
      }
      return Promise.resolve();
    };
    return true;
  }

  function unhookUrlImporter() {
    const importer = pageWindow().urlImporter;
    if (!importer || !importer.__bbtpMetaOnly) return;
    if (importer.__bbtpAddToQueue) importer.addToQueue = importer.__bbtpAddToQueue;
    delete importer.__bbtpMetaOnly;
    delete importer.__bbtpAddToQueue;
  }

  function metaFromBooruImport(metadata, file) {
    const hints = metadata.categoryHints || {};
    const tags = (Array.isArray(metadata.tags) ? metadata.tags : []).map((name) => ({
      name: String(name),
      category: hints[String(name).toLowerCase()] || 'general',
    }));
    return {
      key: 'bbtp-meta-' + (++metaSeq),
      source: metadata.source || '',
      filename: (file && file.name) || 'booru-post',
      tags,
      rating: metadata.rating || 'safe',
      description: metadata.description || '',
      postedAt: metadata.booru_date || null,
      width: 0,
      height: 0,
    };
  }

  // Safety net for builds where the UrlImporter instance cannot be patched
  // (older Blombooru, stricter sandbox): by the time the queue's own
  // addBooruImport() runs the file may already be downloaded, but it must
  // never be staged. Direct media URLs still go through unchanged.
  function hookUploader() {
    const uploader = pageWindow().uploaderInstance;
    if (!uploader || uploader.__bbtpMetaOnlyUploader) return false;
    if (typeof uploader.addBooruImport !== 'function') return false;

    uploader.__bbtpMetaOnlyUploader = true;
    const original = uploader.addBooruImport.bind(uploader);
    uploader.__bbtpAddBooruImport = original;
    uploader.addBooruImport = function (file, metadata, options) {
      if (!metaOnlyOn() || !metadata) return original(file, metadata, options);

      const looksBooru = metadata.categoryHints !== undefined ||
        metadata.description !== undefined ||
        metadata.userAssignedTags !== undefined ||
        (Array.isArray(metadata.tags) && metadata.tags.length > 0);

      if (!looksBooru) return original(file, metadata, options);

      warn('booru import reached the queue - the UrlImporter hook is missing on this build');
      try {
        queueMetaCard(metaFromBooruImport(metadata, file));
      } catch (err) {
        warn('metadata card failed (uploader fallback)', err);
      }
      return Promise.resolve(null);
    };
    return true;
  }

  function unhookUploader() {
    const uploader = pageWindow().uploaderInstance;
    if (!uploader || !uploader.__bbtpMetaOnlyUploader) return;
    if (uploader.__bbtpAddBooruImport) uploader.addBooruImport = uploader.__bbtpAddBooruImport;
    delete uploader.__bbtpMetaOnlyUploader;
    delete uploader.__bbtpAddBooruImport;
  }

  // renderGrid() rewrites the whole grid, which would wipe the cards.
  function hookQueueGrid() {
    const uploader = pageWindow().uploaderInstance;
    const grid = uploader && uploader.queueGrid;
    if (!grid || grid.__bbtpMetaOnly || typeof grid.renderGrid !== 'function') return false;

    grid.__bbtpMetaOnly = true;
    grid.__bbtpRenderGrid = grid.renderGrid.bind(grid);
    grid.renderGrid = function () {
      grid.__bbtpRenderGrid();
      metaPaint();
      metaSyncVisibility();
    };
    return true;
  }

  function unhookQueueGrid() {
    const uploader = pageWindow().uploaderInstance;
    const grid = uploader && uploader.queueGrid;
    if (!grid || !grid.__bbtpMetaOnly) return;
    if (grid.__bbtpRenderGrid) grid.renderGrid = grid.__bbtpRenderGrid;
    delete grid.__bbtpMetaOnly;
    delete grid.__bbtpRenderGrid;
  }

  function mountBooruMetaOnly() {
    return onDom(() => {
      const section = document.getElementById('url-import-section');
      if (!section) return () => {};

      const style = addStyle(
        'bbtp-meta-only-style',
        '#bbtp-meta-only-row { display: flex; align-items: flex-start; gap: 6px; margin-top: 10px; font-size: 11px; cursor: pointer; }' +
          ' #bbtp-meta-only-row input { margin-top: 2px; accent-color: var(--primary-color, #89b4fa); cursor: pointer; }' +
          ' #bbtp-meta-only-hint { margin: 4px 0 0 20px; font-size: 10px; opacity: .75; }' +
          ' .upload-thumb-card[data-bbtp-meta] { border-style: dashed; }'
      );

      const row = document.createElement('label');
      row.id = 'bbtp-meta-only-row';
      row.innerHTML =
        '<input type="checkbox" id="bbtp-meta-only-toggle"' + (metaOnlyOn() ? ' checked' : '') + '>' +
        '<span>Copy only tags, rating and source (no image)</span>';

      const hint = document.createElement('p');
      hint.id = 'bbtp-meta-only-hint';
      hint.className = 'text-xs text-secondary';
      hint.style.display = metaOnlyOn() ? '' : 'none';
      hint.textContent =
        'Pasting a booru post link fills the tags, rating and source into the files already staged in the queue - ' +
        'no picture is downloaded. With nothing staged yet it drops a card you can attach your own file to.';

      const urlInput = section.querySelector('#url-import-input');
      const anchor = urlInput ? urlInput.parentElement : null;
      if (anchor && anchor.parentElement === section) {
        anchor.after(row);
        row.after(hint);
      } else {
        section.appendChild(row);
        section.appendChild(hint);
      }

      const toggle = row.querySelector('input');
      toggle.addEventListener('change', () => {
        set(META_ONLY_KEY, toggle.checked);
        hint.style.display = toggle.checked ? '' : 'none';
        hookUrlImporter();
        toast(
          toggle.checked ? 'Booru import: tags, rating and source only' : 'Booru import: files again',
          'ok'
        );
      });

      // The uploader / importer instances are created by the page's own
      // scripts; poll until both exist (and pick up re-creations).
      const poll = () => {
        try {
          hookUrlImporter();
          hookQueueGrid();
          hookUploader();
          metaPaint();
          metaSyncVisibility();
        } catch (err) {
          warn('metadata queue poll failed', err);
        }
      };
      metaHooksPoll = setInterval(poll, 800);
      poll();

      return () => {
        if (metaHooksPoll) clearInterval(metaHooksPoll);
        metaHooksPoll = null;
        style.remove();
        row.remove();
        hint.remove();
        const fallback = document.getElementById(META_FALLBACK_ID);
        if (fallback) fallback.remove();
        document.querySelectorAll('.upload-thumb-card[' + META_CARD_ATTR + ']').forEach((card) => card.remove());
        metaCards.length = 0;
        metaSectionForced = false;
        unhookUrlImporter();
        unhookQueueGrid();
        unhookUploader();
      };
    });
  }

  /* ================================================================== *
   * Feature: Download JPG / PNG / WEBP
   * ================================================================== */

  const CONVERT_BTN_ID = 'bbtp-save-image';
  // Pinned to an exact version: an unpinned URL would run whatever gets
  // published to npm next inside this page. Bump deliberately after review.
  const JXL_POLYFILL_VERSION = '0.2.0';
  const JXL_POLYFILL_ESM =
    'https://cdn.jsdelivr.net/npm/jxl-rs-polyfill@' + JXL_POLYFILL_VERSION + '/dist/jxl-polyfill.js';

  const FORMATS = {
    jpeg: { mime: 'image/jpeg', ext: 'jpg', label: 'JPG' },
    png: { mime: 'image/png', ext: 'png', label: 'PNG' },
    webp: { mime: 'image/webp', ext: 'webp', label: 'WEBP' },
  };

  let originalDownloadHTML = null;

  const convertButton = () => document.getElementById(CONVERT_BTN_ID);
  const baseName = (name) => (name || 'image').replace(/\.[a-z0-9]+$/i, '');

  function mediaUrl() {
    const download = pageDownloadButton();
    if (download && download.href && !download.href.endsWith('#')) return download.href;
    const img = document.querySelector('#media-container img');
    if (img && img.currentSrc) return img.currentSrc;
    if (img && img.src) return img.src;
    const id = mediaPageId();
    return id ? '/api/media/' + id + '/file' : null;
  }

  function saveBlob(blob, name) {
    const link = document.createElement('a');
    link.href = URL.createObjectURL(blob);
    link.download = name;
    (document.body || document.documentElement).appendChild(link);
    link.click();
    link.remove();
    setTimeout(() => URL.revokeObjectURL(link.href), 10000);
  }

  function canvasToBlob(canvas, type, quality) {
    return new Promise((resolve, reject) => {
      canvas.toBlob((blob) => (blob ? resolve(blob) : reject(new Error('toBlob returned null'))), type, quality);
    });
  }

  async function bitmapToBlob(bitmap, mime, quality) {
    const canvas = document.createElement('canvas');
    canvas.width = bitmap.width;
    canvas.height = bitmap.height;
    const ctx = canvas.getContext('2d');
    if (mime === 'image/jpeg') {
      ctx.fillStyle = '#ffffff';
      ctx.fillRect(0, 0, canvas.width, canvas.height);
    }
    ctx.drawImage(bitmap, 0, 0);
    if (typeof bitmap.close === 'function') bitmap.close();
    return canvasToBlob(canvas, mime, quality);
  }

  let jxlPolyfillPromise = null;
  // The polyfill is ~1.4 MB from a CDN: after a failed import, hold off for
  // a while so repeated converts / tile renders do not hammer the network.
  const JXL_RETRY_BACKOFF_MS = 60000;
  let jxlRetryNotBefore = 0;

  async function decodeJxlWithWasm(bytes) {
    if (Date.now() < jxlRetryNotBefore) {
      throw new Error('JXL decoder unavailable - retry in a minute');
    }
    if (!jxlPolyfillPromise) {
      // Import once per page; later decodes reuse it.
      jxlPolyfillPromise = import(JXL_POLYFILL_ESM).catch((err) => {
        jxlPolyfillPromise = null; // allow a retry after the backoff
        jxlRetryNotBefore = Date.now() + JXL_RETRY_BACKOFF_MS;
        throw err;
      });
    }
    const mod = await jxlPolyfillPromise;
    const decodeFn = mod.decodeJxlToPng || mod.decode_jxl_to_png || (mod.default && mod.default.decodeJxlToPng);
    if (typeof decodeFn !== 'function') throw new Error('JXL polyfill did not export a decode function');
    const out = await decodeFn(bytes);
    const data = out instanceof Uint8Array ? out : new Uint8Array(out);
    return new Blob([data], { type: 'image/png' });
  }

  function setBusy(busy) {
    const button = convertButton();
    if (button) {
      button.disabled = busy;
      button.style.opacity = busy ? '0.5' : '';
      button.style.cursor = busy ? 'wait' : 'pointer';
    }

    const download = pageDownloadButton();
    if (!download) return;
    if (busy && originalDownloadHTML === null) originalDownloadHTML = download.innerHTML;
    download.style.opacity = busy ? '0.5' : '';
    download.style.pointerEvents = busy ? 'none' : '';
    if (busy) {
      download.innerHTML = 'Converting...';
    } else if (originalDownloadHTML !== null) {
      download.innerHTML = originalDownloadHTML;
      originalDownloadHTML = null;
    }
  }

  function restoreDownloadButton() {
    if (originalDownloadHTML === null) return;
    const download = pageDownloadButton();
    if (download) {
      download.innerHTML = originalDownloadHTML;
      download.style.opacity = '';
      download.style.pointerEvents = '';
    }
    originalDownloadHTML = null;
  }

  function convertFormat() {
    return FORMATS[sGet('save-as-jpg', 'format')] || FORMATS.jpeg;
  }

  function convertQuality() {
    const value = Number(sGet('save-as-jpg', 'quality'));
    if (!isFinite(value)) return 0.92;
    return Math.min(1, Math.max(0.3, value / 100));
  }

  async function convertImage() {
    const url = mediaUrl();
    if (!url) {
      toast('Converter: could not find the media URL', 'err');
      return;
    }

    const format = convertFormat();
    const quality = format.mime === 'image/png' ? undefined : convertQuality();
    const name = baseName(mediaFilename()) + '.' + format.ext;

    // A hung /file request must not leave the buttons disabled forever.
    const abort = new AbortController();
    const timeout = setTimeout(() => abort.abort(), 60000);
    try {
      setBusy(true);
      const res = await fetch(url, { credentials: 'same-origin', signal: abort.signal });
      if (!res.ok) throw new Error('fetch ' + res.status);

      const buf = await res.arrayBuffer();
      const bytes = new Uint8Array(buf);
      const mime = res.headers.get('content-type') || '';
      const isJxl = /jxl/i.test(mime) || /\.jxl($|\?)/i.test(url);

      // 1. Native decode: jpg/png/webp/avif/gif, plus jxl on Safari or Chrome
      //    with the flag. Animated JXL gives the first frame only.
      try {
        const bitmap = await createImageBitmap(new Blob([buf], { type: mime || 'application/octet-stream' }));
        saveBlob(await bitmapToBlob(bitmap, format.mime, quality), name);
        toast('Saved ' + name, 'ok');
        return;
      } catch (nativeErr) {
        if (!isJxl) throw nativeErr;
        // otherwise fall through to the WASM decoder
      }

      // 2. JXL WASM fallback (~1.4MB, first use only).
      const pngBlob = await decodeJxlWithWasm(bytes);
      const bitmap = await createImageBitmap(pngBlob);
      saveBlob(await bitmapToBlob(bitmap, format.mime, quality), name);
      toast('Saved ' + name, 'ok');
    } catch (err) {
      console.error(TAG, '[converter]', err);
      const reason = err && err.name === 'AbortError' ? 'timed out' : err.message;
      toast(
        'Convert failed: ' + reason +
        ' (JXL needs internet access to jsdelivr.net for the WASM decoder)',
        'err'
      );
    } finally {
      clearTimeout(timeout);
      setBusy(false);
    }
  }

  function injectConvertButton() {
    if (convertButton()) return;
    const download = pageDownloadButton();
    if (!download || !download.parentElement) return;

    const button = document.createElement('button');
    button.id = CONVERT_BTN_ID;
    button.type = 'button';
    button.className = download.className;
    button.style.cursor = 'pointer';
    button.innerHTML = svgIcon('icon-download', 16) + ' Download ' + convertFormat().label;
    download.insertAdjacentElement('afterend', button);
    button.addEventListener('click', convertImage);
  }

  function mountConvertButton() {
    return onDom(() => {
      injectConvertButton();
      // The download row can be re-rendered after load; keep the button
      // present via the shared decorator hub (no extra MutationObserver).
      const off = addDecorator(injectConvertButton);

      return () => {
        off();
        restoreDownloadButton();
        const button = convertButton();
        if (button) button.remove();
      };
    });
  }

  /* ================================================================== *
   * Feature registry
   * ================================================================== */

  const FEATURES = [
    {
      id: 'bigger-previews',
      label: 'Bigger gallery previews',
      group: 'Gallery',
      defaultOn: true,
      page: isGalleryPage,
      start: mountBiggerPreviews,
      settings: [
        {
          key: 'size',
          type: 'select',
          label: 'Tile size',
          default: '240',
          options: [
            { value: '160', label: 'Small (160px)' },
            { value: '200', label: 'Medium (200px)' },
            { value: '240', label: 'Large (240px)' },
            { value: '300', label: 'Extra large (300px)' },
            { value: '360', label: 'Huge (360px)' },
            { value: '432', label: 'Giant (432px)' },
            { value: '512', label: 'Maximum (512px)' },
          ],
        },
      ],
    },
    {
      id: 'sharp-tiles',
      label: 'Sharp large previews (load full files)',
      group: 'Gallery',
      defaultOn: true,
      page: isGalleryPage,
      start: mountSharpTiles,
      settings: [
        {
          key: 'mode',
          type: 'select',
          label: 'When',
          default: 'auto',
          options: [
            { value: 'auto', label: 'Auto - tiles bigger than the 300px thumbnail' },
            { value: 'always', label: 'Always render from the full file' },
            { value: 'off', label: 'Never (thumbnails only)' },
          ],
        },
        {
          key: 'maxSize',
          type: 'select',
          label: 'Hi-res render cap',
          default: '1024',
          options: [
            { value: '512', label: '512px (lightest)' },
            { value: '768', label: '768px' },
            { value: '1024', label: '1024px' },
            { value: '1440', label: '1440px (sharpest, heaviest)' },
          ],
        },
        {
          key: 'parallel',
          type: 'select',
          label: 'Parallel fetches',
          default: '2',
          options: [
            { value: '1', label: '1 (gentlest)' },
            { value: '2', label: '2 (default)' },
            { value: '3', label: '3' },
            { value: '4', label: '4 (faster, harder on the server)' },
            { value: '6', label: '6 (fastest, hardest on the server)' },
          ],
        },
      ],
    },
    {
      id: 'infinite-scroll',
      label: 'Infinite scroll (gallery)',
      group: 'Gallery',
      defaultOn: true,
      page: isGalleryPage,
      start: mountInfiniteScroll,
      settings: [
        {
          key: 'distance',
          type: 'select',
          label: 'Next page',
          default: '800',
          options: [
            { value: '400', label: '400px before the end' },
            { value: '800', label: '800px before the end' },
            { value: '1200', label: '1200px before the end' },
            { value: '2000', label: '2000px (preload early)' },
          ],
        },
        {
          key: 'limit',
          type: 'select',
          label: 'Items per request',
          default: '500',
          options: [
            { value: '200', label: '200 (server default)' },
            { value: '500', label: '500 (default)' },
            { value: '1000', label: '1000 (heavy)' },
            { value: '2000', label: '2000 (very heavy)' },
            { value: '5000', label: '5000 (maximum)' },
          ],
        },
        {
          key: 'pager',
          type: 'select',
          label: 'Page bar',
          default: 'hide',
          options: [
            { value: 'hide', label: 'Hidden (infinite scroll)' },
            { value: 'show', label: 'Show the page numbers' },
          ],
        },
      ],
    },
    {
      id: 'hide-child-posts',
      label: 'Only parents (hide child posts)',
      group: 'Gallery',
      defaultOn: true,
      page: isGalleryPage,
      start: mountHideChildPosts,
    },
    {
      id: 'child-count-badge',
      label: 'Child count badge on parent tiles',
      group: 'Gallery',
      defaultOn: true,
      page: isGalleryPage,
      start: mountChildCountBadges,
    },
    {
      id: 'post-meta',
      label: 'Bulk copy / paste metadata (parent to child)',
      group: 'Gallery',
      defaultOn: true,
      page: () => !!document.getElementById('bulk-delete-btn') || !!document.getElementById('bulk-remove-btn'),
      start: mountPostMetaTools,
      settings: [
        {
          key: 'tags',
          type: 'select',
          label: 'Pasted tags',
          default: 'merge',
          options: [
            { value: 'merge', label: 'Add to the child\'s tags' },
            { value: 'replace', label: 'Replace all tags' },
          ],
        },
      ],
    },
    {
      id: 'booru-meta-only',
      label: 'Booru import: metadata only (no image)',
      group: 'Upload',
      defaultOn: true,
      page: () => !!document.getElementById('url-import-section'),
      start: mountBooruMetaOnly,
    },
    {
      id: 'save-as-jpg',
      label: 'Download JPG / PNG / WEBP button',
      group: 'Media',
      defaultOn: true,
      page: isMediaPage,
      start: mountConvertButton,
      settings: [
        {
          key: 'format',
          type: 'select',
          label: 'Format',
          default: 'jpeg',
          options: [
            { value: 'jpeg', label: 'JPG' },
            { value: 'png', label: 'PNG (lossless)' },
            { value: 'webp', label: 'WEBP' },
          ],
        },
        {
          key: 'quality',
          type: 'range',
          label: 'Quality',
          default: 92,
          min: 50,
          max: 100,
          step: 1,
          unit: '%',
        },
      ],
    },
    {
      id: 'prefetch-neighbours',
      label: 'Prefetch previous / next media',
      group: 'Media',
      defaultOn: true,
      page: isMediaPage,
      start: mountPrefetchNeighbours,
    },
    {
      id: 'collapse-memory',
      label: 'Remember collapsed sections',
      group: 'Media',
      defaultOn: true,
      page: isMediaPage,
      start: mountCollapseMemory,
    },
    {
      id: 'sticky-sidebar',
      label: 'Sticky info sidebar',
      group: 'Media',
      defaultOn: true,
      page: isMediaPage,
      start: mountStickySidebar,
    },
    {
      id: 'copy-tools',
      label: 'Copy tags / source / filename',
      group: 'Media',
      defaultOn: true,
      page: isMediaPage,
      start: mountCopyTools,
    },
  ];

  /* ================================================================== *
   * Engine: state, start / stop, menu, settings panel
   * ================================================================== */

  const running = new Map(); // feature id -> cleanup()
  let menuIDs = [];

  const isOn = (feature) => get('on.' + feature.id, feature.defaultOn !== false);

  function usable(feature) {
    try {
      return feature.page ? !!feature.page() : true;
    } catch (err) {
      warn(feature.id + ': page() threw', err);
      return false;
    }
  }

  function startFeature(feature) {
    if (running.has(feature.id)) return;
    try {
      const cleanup = feature.start();
      running.set(feature.id, typeof cleanup === 'function' ? cleanup : () => {});
    } catch (err) {
      console.error(TAG, feature.id + ': start() threw', err);
    }
  }

  function stopFeature(feature) {
    const cleanup = running.get(feature.id);
    if (!cleanup) return;
    running.delete(feature.id);
    try {
      cleanup();
    } catch (err) {
      warn(feature.id + ': cleanup threw', err);
    }
  }

  function apply(feature) {
    if (isOn(feature) && usable(feature)) startFeature(feature);
    else stopFeature(feature);
  }

  function restart(feature) {
    stopFeature(feature);
    apply(feature);
  }

  function toggle(feature, value) {
    // No explicit value = flip; the panel checkbox passes its own state so
    // panel and menu share exactly one code path.
    const next = value === undefined ? !isOn(feature) : !!value;
    set('on.' + feature.id, next);
    apply(feature);
    refreshMenu();
    if (panelEl && panelEl.style.display !== 'none') renderPanel();
  }

  function resetAll() {
    set(META_ONLY_KEY, true); // the import-box checkbox is not a feature setting
    for (const feature of FEATURES) {
      set('on.' + feature.id, feature.defaultOn !== false);
      for (const spec of feature.settings || []) {
        set('s.' + feature.id + '.' + spec.key, spec.default);
      }
      restart(feature);
    }
    refreshMenu();
    if (panelEl && panelEl.style.display !== 'none') renderPanel();
    toast('Toolkit reset to defaults', 'ok');
  }

  /* ---------- userscript menu ---------- */

  function refreshMenu() {
    if (typeof GM_registerMenuCommand !== 'function') return false;
    if (!isBlombooru()) return false;

    if (typeof GM_unregisterMenuCommand === 'function') {
      for (const id of menuIDs) {
        try {
          GM_unregisterMenuCommand(id);
        } catch (err) {
          /* already gone */
        }
      }
    }
    menuIDs = [];

    menuIDs.push(GM_registerMenuCommand('\u2699\uFE0F Toolkit settings\u2026', openPanel));
    for (const feature of FEATURES) {
      if (!usable(feature)) continue;
      menuIDs.push(
        GM_registerMenuCommand((isOn(feature) ? '\u2705 ' : '\u2B1C ') + feature.label, () => toggle(feature))
      );
    }
    menuIDs.push(GM_registerMenuCommand('\u21BA Reset to defaults', resetAll));
    return true;
  }

  /* ---------- settings panel ---------- */

  let panelEl = null;

  function ensurePanel() {
    if (panelEl) return;

    addUiStyle();
    panelEl = document.createElement('div');
    panelEl.id = 'bbtp-backdrop';
    panelEl.style.display = 'none';
    panelEl.innerHTML =
      '<div class="bbtp-panel" role="dialog" aria-modal="true" aria-label="Blombooru Toolkit Sharp Fork settings">' +
        '<header><strong>Blombooru Toolkit Sharp Fork 3</strong><span class="bbtp-version"></span>' +
          '<button type="button" class="bbtp-close" title="Close">\u00d7</button></header>' +
        '<div class="bbtp-body"></div>' +
        '<footer><button type="button" class="bbtp-btn bbtp-reset">Reset to defaults</button>' +
          '<span class="bbtp-hint">Changes apply instantly</span></footer>' +
      '</div>';
    document.body.appendChild(panelEl);

    panelEl.addEventListener('mousedown', (event) => {
      if (event.target === panelEl) closePanel();
    });
    panelEl.querySelector('.bbtp-close').addEventListener('click', closePanel);
    panelEl.querySelector('.bbtp-reset').addEventListener('click', resetAll);

    // The panel lives for the page's lifetime, so this listener is
    // intentionally never removed.
    document.addEventListener('keydown', (event) => {
      if (!panelEl || panelEl.style.display === 'none') return;
      if (event.key === 'Escape') {
        event.stopPropagation();
        closePanel();
        return;
      }
      // Keep Tab inside the dialog while it is open.
      if (event.key === 'Tab') {
        const focusable = [...panelEl.querySelectorAll('button, input, select, [href], [tabindex]:not([tabindex="-1"])')]
          .filter((el) => !el.disabled && el.offsetParent !== null);
        if (!focusable.length) return;
        const first = focusable[0];
        const last = focusable[focusable.length - 1];
        const active = document.activeElement;
        if (!panelEl.contains(active)) {
          event.preventDefault();
          first.focus();
        } else if (event.shiftKey && active === first) {
          event.preventDefault();
          last.focus();
        } else if (!event.shiftKey && active === last) {
          event.preventDefault();
          first.focus();
        }
      }
    }, true);
  }

  function buildSetting(feature, spec) {
    const wrap = document.createElement('label');
    wrap.className = 'bbtp-opt';
    const caption = document.createElement('span');
    caption.textContent = spec.label;
    wrap.appendChild(caption);

    if (spec.type === 'select') {
      const select = document.createElement('select');
      for (const option of spec.options) {
        const el = document.createElement('option');
        el.value = option.value;
        el.textContent = option.label;
        select.appendChild(el);
      }
      select.value = String(sGet(feature.id, spec.key));
      select.addEventListener('change', () => {
        sSet(feature.id, spec.key, select.value);
        restart(feature);
      });
      wrap.appendChild(select);
      return wrap;
    }

    if (spec.type === 'range') {
      const input = document.createElement('input');
      input.type = 'range';
      input.min = spec.min;
      input.max = spec.max;
      input.step = spec.step;
      input.value = String(sGet(feature.id, spec.key));
      const output = document.createElement('span');
      const show = () => { output.textContent = input.value + (spec.unit || ''); };
      show();
      input.addEventListener('input', show);
      input.addEventListener('change', () => {
        sSet(feature.id, spec.key, Number(input.value));
        restart(feature);
      });
      wrap.appendChild(input);
      wrap.appendChild(output);
      return wrap;
    }

    return wrap;
  }

  function buildRow(feature) {
    const row = document.createElement('div');
    row.className = 'bbtp-row';

    const head = document.createElement('div');
    head.className = 'bbtp-row-head';

    const checkbox = document.createElement('input');
    checkbox.type = 'checkbox';
    checkbox.checked = isOn(feature);
    checkbox.id = 'bbtp-on-' + feature.id;
    checkbox.addEventListener('change', () => toggle(feature, checkbox.checked));

    const label = document.createElement('label');
    label.htmlFor = checkbox.id;
    label.textContent = feature.label;

    head.appendChild(checkbox);
    head.appendChild(label);

    if (!usable(feature)) {
      row.classList.add('nope');
      const note = document.createElement('span');
      note.className = 'bbtp-here';
      note.textContent = 'not on this page';
      head.appendChild(note);
    }
    row.appendChild(head);

    if (feature.settings && feature.settings.length) {
      const options = document.createElement('div');
      options.className = 'bbtp-opts';
      for (const spec of feature.settings) options.appendChild(buildSetting(feature, spec));
      row.appendChild(options);
    }

    return row;
  }

  function renderPanel() {
    if (!panelEl) return;
    const body = panelEl.querySelector('.bbtp-body');
    if (!body) return;

    const version = panelEl.querySelector('.bbtp-version');
    if (version) version.textContent = 'v' + VERSION;

    const groups = new Map();
    for (const feature of FEATURES) {
      const name = feature.group || 'General';
      if (!groups.has(name)) groups.set(name, []);
      groups.get(name).push(feature);
    }

    body.textContent = '';
    for (const [name, features] of groups) {
      const heading = document.createElement('div');
      heading.className = 'bbtp-group';
      heading.textContent = name;
      body.appendChild(heading);
      for (const feature of features) body.appendChild(buildRow(feature));
    }
  }

  let panelReturnFocus = null;

  function openPanel() {
    if (!document.body) return;
    ensurePanel();
    renderPanel();
    panelReturnFocus = document.activeElement;
    panelEl.style.display = 'flex';
    const close = panelEl.querySelector('.bbtp-close');
    if (close) close.focus();
  }

  function closePanel() {
    if (!panelEl) return;
    panelEl.style.display = 'none';
    const back = panelReturnFocus;
    panelReturnFocus = null;
    if (back && typeof back.focus === 'function' && document.contains(back)) back.focus();
  }

  /* ---------- floating gear ---------- */

  let gearEl = null;

  function mountGear() {
    if (gearEl || !document.body) return;
    addUiStyle();
    gearEl = document.createElement('button');
    gearEl.id = 'bbtp-gear';
    gearEl.type = 'button';
    gearEl.title = 'Blombooru Toolkit Sharp Fork 3 settings';
    gearEl.setAttribute('aria-label', 'Blombooru Toolkit Sharp Fork 3 settings');
    gearEl.textContent = '\u2699';
    gearEl.addEventListener('click', openPanel);
    document.body.appendChild(gearEl);
  }

  /* ================================================================== *
   * Route watcher
   *
   * Features are only started once at boot, but the site can change page
   * without a reload (history navigation) and some pages build their UI
   * late (the selection bar, the URL import box). Every tick: start any
   * enabled feature that has become usable; when the path changed,
   * restart the running ones so they bind to the new page.
   * ================================================================== */

  const ROUTE_POLL_MS = 1000;

  function watchRoutes() {
    // Path only: the gallery changes ?page= / ?q= itself and handles that.
    let lastPath = location.pathname;
    let lastUsable = FEATURES.map((feature) => usable(feature)).join();

    const tick = () => {
      const path = location.pathname;
      const routeChanged = path !== lastPath;
      lastPath = path;

      if (routeChanged) {
        log('route changed ->', path);
        for (const feature of FEATURES) restart(feature);
      } else {
        for (const feature of FEATURES) {
          if (!running.has(feature.id)) apply(feature);
        }
      }

      const nowUsable = FEATURES.map((feature) => usable(feature)).join();
      if (nowUsable !== lastUsable) {
        lastUsable = nowUsable;
        refreshMenu();
        if (panelEl && panelEl.style.display !== 'none') renderPanel();
      }
    };

    setInterval(tick, ROUTE_POLL_MS);
    window.addEventListener('popstate', tick);
  }

  /* ================================================================== *
   * Boot
   * ================================================================== */

  // The fetch hook must be live at document-start to capture the site's
  // first API responses.
  // Server admin panel settings can re-apply immediately without a reload.
  window.BlombooruToolkit = {
    applyConfig(cfg) {
      applyServerConfig(cfg);
      for (const feature of FEATURES) restart(feature);
    },
  };
  window.addEventListener('blombooru-toolkit-save', (event) => {
    try {
      window.BlombooruToolkit.applyConfig(event.detail);
    } catch (err) {
      warn('applyConfig failed', err);
    }
  });

  installFetchHook();

  log('v' + VERSION + ' loaded on', location.href);

  onDom(() => {
    if (!isBlombooru()) {
      log('not a Blombooru page, idling');
      return;
    }

    // Legacy 2.x values are only migrated on real Blombooru pages; every
    // other site matched by @match must stay untouched.
    migrateLegacy();

    for (const feature of FEATURES) apply(feature);
    mountSelectIndicatorAnchor();
    watchRoutes();
    log('v' + VERSION + ' ready');
  });
})();
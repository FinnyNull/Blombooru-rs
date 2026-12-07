/* Blombooru Toolkit - native replacement for the userscript. */
(function () {
  'use strict';
  const TAG = '[Blombooru Toolkit]';
  const PREFIX = 'bbtp.';
  const get = (key, fallback) => {
    try {
      const raw = localStorage.getItem(PREFIX + key);
      return raw === null ? fallback : JSON.parse(raw);
    } catch (e) { return fallback; }
  };
  const set = (key, value) => {
    try { localStorage.setItem(PREFIX + key, JSON.stringify(value)); } catch (e) {}
  };

  const features = [
    { id: 'bigger-previews', label: 'Bigger gallery previews', group: 'Gallery', on: true },
    { id: 'page-zoom', label: 'Gallery page zoom', group: 'Gallery', on: true },
    { id: 'sharp-tiles', label: 'Sharp large previews', group: 'Gallery', on: true },
    { id: 'infinite-scroll', label: 'Infinite scroll', group: 'Gallery', on: true },
    { id: 'only-parents', label: 'Only parents (hide children)', group: 'Gallery', on: true },
    { id: 'child-badge', label: 'Child count badge', group: 'Gallery', on: true },
    { id: 'download-zip', label: 'Download selected as ZIP', group: 'Gallery', on: true },
    { id: 'booru-meta-only', label: 'Booru import: metadata only', group: 'Upload', on: true },
    { id: 'save-as', label: 'Download AVIF', group: 'Media', on: true },
    { id: 'prefetch', label: 'Prefetch next / previous', group: 'Media', on: true },
    { id: 'collapse-memory', label: 'Remember collapsed sections', group: 'Media', on: true },
    { id: 'sticky-sidebar', label: 'Sticky info sidebar', group: 'Media', on: true },
    { id: 'copy-tools', label: 'Copy tags / source / filename', group: 'Media', on: true },
    { id: 'perf-hud', label: 'Performance HUD', group: 'Diagnostics', on: false },
  ];
  const isOn = (id) => {
    const f = features.find((x) => x.id === id);
    return get('on.' + id, f ? f.on : false);
  };

  const addStyle = (id, css) => {
    let el = document.getElementById(id);
    if (el) el.remove();
    el = document.createElement('style');
    el.id = id;
    el.textContent = css;
    (document.head || document.documentElement).appendChild(el);
    return el;
  };
  const isGallery = () => location.pathname === '/' || location.pathname === '/index.html';
  const isMedia = () => /^\/(media|shared)\/\d+/.test(location.pathname) || /^\/album\/[^/]+\/media\/\d+/.test(location.pathname);
  const mediaId = () => {
    const m = location.pathname.match(/\/media\/(\d+)/);
    return m ? m[1] : null;
  };
  const toast = (message, kind) => {
    let host = document.getElementById('bbtp-toasts');
    if (!host) {
      host = document.createElement('div');
      host.id = 'bbtp-toasts';
      host.style.cssText = 'position:fixed;right:12px;bottom:12px;z-index:2147483647;display:flex;flex-direction:column;gap:6px;';
      document.body.appendChild(host);
    }
    const el = document.createElement('div');
    el.textContent = message;
    el.style.cssText = 'padding:6px 10px;border-radius:4px;background:#1e1e2e;color:#cdd6f4;border-left:3px solid ' +
      (kind === 'err' ? '#f38ba8' : '#a6e3a1') + ';font:11px system-ui;box-shadow:0 2px 10px rgba(0,0,0,.5)';
    host.appendChild(el);
    setTimeout(() => el.remove(), 2600);
  };
  const copyText = async (text) => {
    try { await navigator.clipboard.writeText(text); return true; } catch (e) {}
    const area = document.createElement('textarea');
    area.value = text; document.body.appendChild(area); area.select();
    const ok = document.execCommand('copy'); area.remove(); return ok;
  };
  const api = async (url, options) => {
    const res = await fetch(url, Object.assign({ credentials: 'include' }, options || {}));
    if (!res.ok) throw new Error('HTTP ' + res.status);
    return res.json();
  };

  /* one decorator hub */
  const decorators = new Set();
  let queued = false;
  const runDecorators = () => { decorators.forEach((fn) => { try { fn(); } catch (e) { console.warn(TAG, e); } }); };
  const schedule = () => {
    if (queued) return;
    queued = true;
    setTimeout(() => { queued = false; runDecorators(); }, 60);
  };
  const observer = new MutationObserver((records) => {
    for (const r of records) {
      for (const n of r.addedNodes) if (n.nodeType === 1 && n.id && n.id.indexOf('bbtp-') === 0) return;
      for (const n of r.removedNodes) if (n.nodeType === 1 && n.id && n.id.indexOf('bbtp-') === 0) return;
      schedule(); return;
    }
  });
  observer.observe(document.documentElement, { childList: true, subtree: true });
  const addDecorator = (fn) => { decorators.add(fn); schedule(); return () => decorators.delete(fn); };

  const running = new Map();
  function applyFeature(id) {
    const mount = MOUNTS[id];
    if (!mount) return;
    // ?perf=1 shows the HUD even when the toggle is off.
    const forced = id === 'perf-hud' && new URLSearchParams(location.search).has('perf');
    if (isOn(id) || forced) {
      if (!running.has(id)) {
        try { running.set(id, mount() || (() => {})); } catch (e) { console.error(TAG, id, e); }
      }
    } else if (running.has(id)) {
      try { running.get(id)(); } catch (e) { console.warn(TAG, e); }
      running.delete(id);
    }
  }
  function setOn(id, value) {
    set('on.' + id, !!value);
    applyFeature(id);
  }
  function toggleFeature(id) {
    setOn(id, !isOn(id));
  }
  const clampZoom = (value) =>
    Math.min(130, Math.max(100, Math.round(Number(value) || 108)));
  function getZoom() {
    return clampZoom(get('s.page-zoom.value', 108));
  }
  function setZoom(value) {
    const percent = clampZoom(value);
    set('s.page-zoom.value', percent);
    if (running.has('page-zoom')) {
      try { running.get('page-zoom')(); } catch (e) { console.warn(TAG, e); }
      running.delete('page-zoom');
    }
    applyFeature('page-zoom');
    return percent;
  }

  /* ---------------- galleries ---------------- */
  const MOUNTS = {};

  MOUNTS['page-zoom'] = function () {
    if (!isGallery()) return () => {};
    // Zoom the content column only: the app shell (header, footer, toolkit
    // panel) is laid out in px and would clip at a fractional page zoom.
    const target = document.querySelector('main > div.flex-1.w-full');
    if (!target) return () => {};
    const percent = Math.min(130, Math.max(100, Math.round(Number(get('s.page-zoom.value', 108)) || 108)));
    const zoom = percent / 100;
    const placeAll = () => document.querySelectorAll('.gallery-item').forEach((item) => {
      if (typeof window.positionGalleryOverlays === 'function') window.positionGalleryOverlays(item);
    });
    target.style.zoom = String(zoom);
    requestAnimationFrame(placeAll);
    return () => {
      target.style.removeProperty('zoom');
      requestAnimationFrame(placeAll);
    };
  };

  MOUNTS['perf-hud'] = function () {
    const el = document.createElement('div');
    el.id = 'bbtp-perf';
    el.style.cssText = 'position:fixed;right:12px;bottom:12px;z-index:2147483645;background:rgba(30,30,46,.94);color:#cdd6f4;border:1px solid #45475a;border-radius:6px;padding:8px 10px;font:11px/1.5 ui-monospace,SFMono-Regular,monospace;min-width:210px;max-width:280px';
    el.innerHTML = '<div style="font-weight:bold;margin-bottom:4px">Performance</div><div id="bbtp-perf-body">measuring…</div>';
    const button = document.createElement('button');
    button.type = 'button';
    button.textContent = 'Run check';
    button.style.cssText = 'margin-top:6px;width:100%;padding:3px 0;border:1px solid #45475a;border-radius:4px;background:#313244;color:#cdd6f4;cursor:pointer;font:inherit';
    el.appendChild(button);
    document.body.appendChild(el);

    const samples = [];
    const originalFetch = window.fetch;
    window.fetch = function (...args) {
      const started = performance.now();
      const url = typeof args[0] === 'string' ? args[0] : (args[0] && args[0].url) || '';
      const done = () => {
        if (String(url).includes('/api/')) {
          samples.push(performance.now() - started);
          if (samples.length > 200) samples.shift();
        }
      };
      return originalFetch.apply(this, args).finally(done);
    };

    let lcp = null;
    let observer = null;
    if (typeof PerformanceObserver !== 'undefined') {
      try {
        observer = new PerformanceObserver((list) => {
          const entries = list.getEntries();
          if (entries.length) lcp = entries[entries.length - 1].startTime;
        });
        observer.observe({ type: 'largest-contentful-paint', buffered: true });
      } catch (e) { observer = null; }
    }

    const pct = (values, p) => {
      if (!values.length) return 0;
      const ordered = [...values].sort((a, b) => a - b);
      return ordered[Math.min(ordered.length - 1, Math.floor((ordered.length - 1) * p))];
    };
    const ms = (value) => (Number.isFinite(value) ? value.toFixed(1) + ' ms' : '—');

    function render() {
      const nav = performance.getEntriesByType('navigation')[0];
      const apiP50 = pct(samples, 0.5);
      const apiP95 = pct(samples, 0.95);
      const heap = performance.memory ? (performance.memory.usedJSHeapSize / 1048576).toFixed(1) + ' MB' : 'n/a';
      const server = nav && nav.serverTiming && nav.serverTiming.length
        ? nav.serverTiming.map((entry) => entry.name + ' ' + entry.duration.toFixed(1) + ' ms').join(', ')
        : '—';
      const body = el.querySelector('#bbtp-perf-body');
      if (!body) return;
      body.innerHTML = [
        'TTFB ' + ms(nav ? nav.responseStart : NaN),
        'DOM ready ' + ms(nav ? nav.domContentLoadedEventEnd : NaN),
        'Load ' + ms(nav ? nav.loadEventEnd : NaN),
        'LCP ' + ms(lcp),
        'Server ' + server,
        'API ' + samples.length + ' req · p50 ' + ms(apiP50) + ' · p95 ' + ms(apiP95),
        'Heap ' + heap
      ].join('<br>');
    }
    const timer = setInterval(render, 1000);
    render();

    button.addEventListener('click', async () => {
      button.disabled = true;
      button.textContent = 'Running…';
      const times = [];
      for (let i = 0; i < 5; i++) {
        const started = performance.now();
        try {
          await fetch('/api/media/?page=1&limit=50&rating=safe&sort=uploaded_at&order=desc', { cache: 'no-store' });
        } catch (e) { /* record anyway */ }
        times.push(performance.now() - started);
      }
      const ordered = times.sort((a, b) => a - b);
      document.getElementById('bbtp-perf-body').insertAdjacentHTML('beforeend',
        '<div style="margin-top:4px;border-top:1px solid #45475a;padding-top:4px">gallery API ×5: min ' +
        ordered[0].toFixed(1) + ' · med ' + ordered[2].toFixed(1) + ' · max ' + ordered[4].toFixed(1) + ' ms</div>');
      button.disabled = false;
      button.textContent = 'Run check';
    });

    return () => {
      clearInterval(timer);
      window.fetch = originalFetch;
      if (observer) observer.disconnect();
      el.remove();
    };
  };

  MOUNTS['bigger-previews'] = function () {
    const size = Number(get('s.bigger-previews.size', 240)) || 240;
    document.documentElement.style.setProperty('--bbtp-tile', size + 'px');
    document.documentElement.classList.add('bbtp-bigger');
    const style = addStyle('bbtp-bigger-style',
      '@media(min-width:640px){html.bbtp-bigger #gallery-grid{grid-template-columns:repeat(auto-fill,minmax(var(--bbtp-tile,240px),1fr))!important}}');
    return () => { style.remove(); document.documentElement.classList.remove('bbtp-bigger'); document.documentElement.style.removeProperty('--bbtp-tile'); };
  };

  MOUNTS['sharp-tiles'] = function () {
    const style = addStyle('bbtp-sharp-style', '#gallery-grid .gallery-item img{image-rendering:auto!important}');
    const off = addDecorator(() => {
      const grid = document.getElementById('gallery-grid');
      if (!grid) return;
      const dpr = window.devicePixelRatio || 1;
      const target = Math.min(1024, Math.round(Math.max(360, 300 * dpr)));
      grid.querySelectorAll('.gallery-item').forEach((item) => {
        if (item.classList.contains('video')) return;
        const img = item.querySelector('img');
        const id = item.dataset.id;
        if (!img || !id) return;
        const rect = item.getBoundingClientRect();
        if (rect.bottom < -700 || rect.top > window.innerHeight + 700) return;
        if (item.clientWidth * dpr < 330) return;
        const src = '/api/media/' + id + '/thumbnail?size=' + target + '&format=avif';
        if (img.dataset.bbtpSrc === src) return;
        if (!img.dataset.bbtpOrig) img.dataset.bbtpOrig = img.getAttribute('src') || '';
        img.dataset.bbtpSrc = src;
        img.src = src;
      });
    });
    const refresh = () => schedule();
    window.addEventListener('scroll', refresh, { passive: true });
    return () => {
      off(); style.remove(); window.removeEventListener('scroll', refresh);
      document.querySelectorAll('#gallery-grid img[data-bbtp-orig]').forEach((img) => {
        img.src = img.dataset.bbtpOrig; delete img.dataset.bbtpOrig; delete img.dataset.bbtpSrc;
      });
    };
  };

  MOUNTS['download-zip'] = function () {
    const onClick = async (e) => {
      const btn = e.target.closest && e.target.closest('#bbtp-download-zip');
      if (!btn) return;
      e.preventDefault();
      e.stopPropagation();
      const ids = [...new Set(
        [...document.querySelectorAll('#gallery-grid .gallery-item.selected')]
          .map((el) => Number(el.dataset.id))
          .filter((id) => id > 0)
      )];
      if (ids.length === 0) {
        toast('Select at least one post', 'err');
        return;
      }
      const label = btn.textContent;
      btn.disabled = true;
      btn.textContent = ' Preparing ZIP…';
      try {
        const res = await fetch('/api/media/download-zip', {
          method: 'POST',
          credentials: 'include',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ ids })
        });
        if (!res.ok) {
          let detail = '';
          try { detail = (await res.json()).detail || ''; } catch (err) {}
          throw new Error(detail || 'HTTP ' + res.status);
        }
        const blob = await res.blob();
        const match = (res.headers.get('content-disposition') || '').match(/filename="?([^";]+)"?/i);
        const link = document.createElement('a');
        link.href = URL.createObjectURL(blob);
        link.download = match ? match[1] : 'blombooru-selection.zip';
        document.body.appendChild(link);
        link.click();
        link.remove();
        setTimeout(() => URL.revokeObjectURL(link.href), 60000);
      } catch (err) {
        toast('Download failed: ' + err.message, 'err');
      } finally {
        btn.disabled = false;
        btn.textContent = label;
      }
    };
    document.addEventListener('click', onClick, true);
    const off = addDecorator(() => {
      const bar = document.getElementById('bulk-actions');
      if (!bar || !document.getElementById('bulk-delete-btn')) return;
      if (document.getElementById('bbtp-download-zip')) return;
      const row = bar.querySelector('div') || bar;
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.id = 'bbtp-download-zip';
      btn.className = 'btn px-3 py-1 cursor-pointer';
      btn.textContent = 'Download ZIP';
      const del = document.getElementById('bulk-delete-btn');
      if (del && del.parentElement) del.parentElement.insertBefore(btn, del);
      else row.appendChild(btn);
    });
    return () => {
      off();
      document.removeEventListener('click', onClick, true);
      const btn = document.getElementById('bbtp-download-zip');
      if (btn) btn.remove();
    };
  };
  MOUNTS['infinite-scroll'] = function () {
    let sentinel = null, observer = null, nextPage = 0, busy = false, ended = false, gen = 0;
    const seen = new Set();
    const style = addStyle('bbtp-infinite-style',
      '#bbtp-sentinel{height:1px}#bbtp-infobar{padding:12px;text-align:center;font-size:11px;opacity:.75}' +
      'html.bbtp-infinite #page-nav{display:none!important}');
    const gallery = () => window.gallery || (window.app && window.app.gallery);
    function reset() {
      gen++;
      const g = gallery();
      const grid = document.getElementById('gallery-grid');
      seen.clear();
      if (grid) grid.querySelectorAll('.gallery-item[data-id]').forEach((el) => seen.add(String(el.dataset.id)));
      busy = false;
      ended = false;
      nextPage = Math.max(1, Number(g && g.currentPage) || 1) + 1;
    }
    // Build the same request the gallery itself makes. Rebuilding the query by
    // hand previously dropped rating/sort/custom filters, so appended pages
    // leaked posts that the current view should have hidden.
    function urlFor(page) {
      const g = gallery();
      const urlParams = new URLSearchParams(location.search);
      const q = urlParams.get('q');
      const hasExplicitSort = urlParams.get('sort') !== null;
      const p = new URLSearchParams();
      p.set('page', page);
      if (g && g.currentRating) p.set('rating', g.currentRating);
      if (!(q && !hasExplicitSort && g && typeof g._hasPositiveSimilarTo === 'function' && g._hasPositiveSimilarTo(q))) {
        if (g && typeof g.appendSortParams === 'function') g.appendSortParams(p);
      }
      let endpoint = '/api/media/';
      if (q) { endpoint = '/api/search'; p.set('q', q); }
      if (g && g.selectedCustomFilters && g.selectedCustomFilters.size) {
        g.selectedCustomFilters.forEach((cf) => p.append('custom_filter', cf));
      }
      return endpoint + '?' + p.toString();
    }
    async function load() {
      const g = gallery();
      if (!g || busy || ended || g.isLoading) return;
      const myGen = gen;
      busy = true;
      try {
        const page = nextPage;
        const data = await api(urlFor(page));
        if (myGen !== gen) return;
        const items = Array.isArray(data.items) ? data.items : [];
        const grid = document.getElementById('gallery-grid');
        if (!grid) return;
        grid.querySelectorAll('.gallery-item[data-id]').forEach((el) => seen.add(String(el.dataset.id)));
        let added = 0;
        for (const item of items) {
          if (!item || item.id === undefined) continue;
          const key = String(item.id);
          if (seen.has(key) || grid.querySelector('.gallery-item[data-id="' + key + '"]')) continue;
          const tile = g.createGalleryItem(item);
          if (!tile) continue;
          grid.appendChild(tile);
          const img = tile.querySelector && tile.querySelector('img');
          if (img && !img.getAttribute('src')) img.src = '/api/media/' + item.id + '/thumbnail' + (item.hash ? '?v=' + item.hash : '');
          seen.add(key); added++;
        }
        const pages = Number(data.pages) || page;
        if (!items.length || !added || page >= pages) ended = true;
        else nextPage = page + 1;
      } catch (e) { console.warn(TAG, 'infinite scroll', e); }
      finally {
        busy = false;
        if (sentinel && sentinel.parentElement) sentinel.parentElement.appendChild(sentinel);
      }
    }
    function ensure() {
      if (!gallery()) return;
      const grid = document.getElementById('gallery-grid');
      if (!grid) return;
      if (!sentinel) { sentinel = document.createElement('div'); sentinel.id = 'bbtp-sentinel'; }
      if (grid.lastElementChild !== sentinel) grid.appendChild(sentinel);
      if (!observer && window.IntersectionObserver) {
        observer = new IntersectionObserver((entries) => {
          if (!entries.some((e) => e.isIntersecting)) return;
          // Re-check the live position: a stale entry from the empty grid can
          // arrive after the gallery has rendered a tall first page.
          if (sentinel && sentinel.getBoundingClientRect().top <= window.innerHeight + 800) load();
        }, { rootMargin: '0px 0px 800px 0px' });
        observer.observe(sentinel);
      }
    }
    const off = addDecorator(() => {
      ensure();
      const g = gallery();
      if (!g || g.isLoading || busy || ended) return;
      if (!sentinel || !sentinel.isConnected) return;
      // Only fetch while the sentinel is near the viewport; otherwise wait for
      // the user to scroll instead of eagerly walking every page.
      if (sentinel.getBoundingClientRect().top <= window.innerHeight + 800) load();
    });
    const g = gallery();
    if (g) document.documentElement.classList.add('bbtp-infinite');
    if (g && typeof g.loadContent === 'function' && !g.__bbtpInfinite) {
      g.__bbtpInfinite = true; g.__bbtpLoad = g.loadContent.bind(g);
      g.loadContent = function () { reset(); const r = g.__bbtpLoad(); setTimeout(ensure, 0); return r; };
    }
    reset();
    return () => {
      gen++; off(); if (observer) observer.disconnect();
      document.documentElement.classList.remove('bbtp-infinite');
      if (sentinel) sentinel.remove(); style.remove();
      const g2 = gallery();
      if (g2 && g2.__bbtpInfinite) { g2.loadContent = g2.__bbtpLoad; delete g2.__bbtpInfinite; delete g2.__bbtpLoad; }
    };
  };

  MOUNTS['only-parents'] = function () {
    const style = addStyle('bbtp-parents-style', 'html.bbtp-parents #gallery-grid .gallery-item.child-item{display:none!important}');
    document.documentElement.classList.add('bbtp-parents');
    return () => { style.remove(); document.documentElement.classList.remove('bbtp-parents'); };
  };

  MOUNTS['child-badge'] = function () {
    const style = addStyle('bbtp-badge-style',
      '.bbtp-child-badge{position:absolute;right:6px;bottom:6px;z-index:4;min-width:22px;height:22px;border-radius:999px;background:rgba(0,0,0,.74);color:#fff;font:600 12px/22px system-ui;text-align:center;pointer-events:none}');
    // Placement lives in gallery-rendering.js so the ring and the badge always
    // agree on the visible picture box.
    const placeBadge = (item) => {
      if (typeof window.positionGalleryOverlays === 'function') {
        window.positionGalleryOverlays(item);
      }
    };
    const placeAllBadges = () => {
      document.querySelectorAll('#gallery-grid .bbtp-child-badge').forEach((badge) => {
        const item = badge.closest('.gallery-item');
        if (item) placeBadge(item);
      });
    };
    window.addEventListener('resize', placeAllBadges, { passive: true });
    const inflight = new Set();
    const off = addDecorator(() => {
      const grid = document.getElementById('gallery-grid');
      if (!grid) return;
      const items = [...grid.querySelectorAll('.gallery-item.parent-item')].filter((item) => {
        const rect = item.getBoundingClientRect();
        return rect.bottom >= -700 && rect.top <= window.innerHeight + 700;
      });
      const pending = [];
      items.forEach((item) => {
        const count = item.dataset.childCount;
        if (count !== undefined && count !== '') {
          // The list response already carries child_count; no round-trip needed.
          paint(item, 1 + (Number(count) || 0) + (item.dataset.parentId ? 1 : 0));
        } else if (Number(item.dataset.id) > 0 && !inflight.has(item.dataset.id)) {
          pending.push(item);
        }
      });
      if (pending.length === 0) return;
      const ids = pending.map((item) => item.dataset.id);
      ids.forEach((id) => inflight.add(id));
      api('/api/media/batch', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ ids: ids.map(Number) })
      }).then((data) => {
        const byId = new Map((data.items || []).map((item) => [Number(item.id), item]));
        pending.forEach((item) => {
          const media = byId.get(Number(item.dataset.id));
          if (!media) return;
          item.dataset.childCount = String(Number(media.child_count) || 0);
          item.dataset.parentId = media.parent_id ? String(media.parent_id) : '';
          paint(item, 1 + (Number(media.child_count) || 0) + (media.parent_id ? 1 : 0));
        });
      }).catch(() => {}).finally(() => ids.forEach((id) => inflight.delete(id)));
    });
    function paint(item, count) {
      if (count <= 1) {
        const stale = item.querySelector('.bbtp-child-badge');
        if (stale) stale.remove();
        return;
      }
      const text = String(count);
      let badge = item.querySelector('.bbtp-child-badge');
      if (badge && badge.dataset.count === text) return;
      if (!badge) {
        badge = document.createElement('span');
        badge.className = 'bbtp-child-badge';
        item.appendChild(badge);
      }
      badge.dataset.count = text;
      if (badge.textContent !== text) badge.textContent = text;
      badge.title = count + (count === 1 ? ' post in this hierarchy' : ' posts in this hierarchy');
      placeBadge(item);
      const img = item.querySelector('img');
      if (img && !img.complete) {
        img.addEventListener('load', () => placeBadge(item), { once: true });
      }
    }
    return () => { off(); style.remove(); window.removeEventListener('resize', placeAllBadges); document.querySelectorAll('.bbtp-child-badge').forEach((n) => n.remove()); };
  };

  /* ---------------- upload: metadata only ---------------- */
  MOUNTS['booru-meta-only'] = function () {
    const section = document.getElementById('url-import-section');
    if (!section) return () => {};
    const style = addStyle('bbtp-metaonly-style', '#bbtp-meta-box{margin-top:10px}#bbtp-meta-card{padding:8px;border:1px dashed var(--border,#45475a);margin-top:6px}');
    const box = document.createElement('div');
    box.id = 'bbtp-meta-box';
    box.innerHTML = '<label style="font-size:11px"><input type="checkbox" id="bbtp-meta-toggle" checked> Booru import: metadata only</label>' +
      '<button type="button" class="btn" id="bbtp-meta-fetch" style="margin-left:6px">Fetch metadata only</button>' +
      '<div id="bbtp-meta-card"></div>';
    section.appendChild(box);
    let pending = null;
    const toggle = box.querySelector('#bbtp-meta-toggle');
    const fetchBtn = box.querySelector('#bbtp-meta-fetch');
    fetchBtn.addEventListener('click', async () => {
      const input = document.getElementById('url-import-input');
      const url = input && input.value.trim();
      if (!url) { toast('Paste a booru URL first', 'err'); return; }
      try {
        const data = await api('/api/media/url-import/fetch', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ url }) });
        pending = data;
        const card = box.querySelector('#bbtp-meta-card');
        card.innerHTML = '<div style="font-size:11px">' + (data.tags || []).length + ' tags &middot; ' + (data.rating || 'safe') +
          '</div><input type="file" id="bbtp-meta-file" accept="image/*,video/*">' +
          '<button type="button" class="btn" id="bbtp-meta-attach">Attach file and upload</button>';
        card.querySelector('#bbtp-meta-attach').addEventListener('click', async () => {
          const fileEl = card.querySelector('#bbtp-meta-file');
          const file = fileEl.files && fileEl.files[0];
          if (!file || !pending) { toast('Choose a file first', 'err'); return; }
          const form = new FormData();
          form.append('file', file);
          form.append('rating', pending.rating || 'safe');
          form.append('tags', (pending.tags || []).map((t) => t.name || t).join(' '));
          if (pending.source) form.append('source', pending.source);
          if (pending.description) form.append('description', pending.description);
          const res = await fetch('/api/media/', { method: 'POST', credentials: 'include', body: form });
          if (!res.ok) { toast('Upload failed: HTTP ' + res.status, 'err'); return; }
          toast('Uploaded with ' + (pending.tags || []).length + ' tags', 'ok');
          pending = null; card.innerHTML = '';
        });
      } catch (err) { toast('Metadata fetch failed: ' + err.message, 'err'); }
    });
    toggle.addEventListener('change', () => { fetchBtn.style.display = toggle.checked ? '' : 'none'; });
    return () => { style.remove(); box.remove(); };
  };

  /* ---------------- media page ---------------- */
  MOUNTS['save-as'] = function () {
    const id = mediaId();
    if (!id || !isMedia()) return () => {};
    const format = get('s.save-as.format', 'avif');
    const quality = Number(get('s.save-as.quality', 85)) || 85;
    const download = document.getElementById('download-btn');
    if (!download || !download.parentElement) return () => {};
    const btn = document.createElement('a');
    btn.id = 'bbtp-save';
    btn.className = download.className;
    btn.href = '/api/media/' + id + '/convert?format=' + format + '&q=' + quality;
    const extension = format === 'png' ? 'png' : (format === 'avif' ? 'avif' : 'jpg');
    btn.download = 'media-' + id + '.' + extension;
    btn.textContent = ' Download ' + format.toUpperCase();
    download.insertAdjacentElement('afterend', btn);
    return () => btn.remove();
  };
  MOUNTS['prefetch'] = function () {
    const prefetched = new Set();
    const created = new Set();
    const bound = [];
    // Read the href at event time: media-navigation.js fills it in later.
    const onIntent = (e) => {
      const button = e.currentTarget;
      const href = (button && button.getAttribute('href')) || '';
      const match = href.match(/\/(?:album\/[^/]+\/)?media\/(\d+)/);
      if (!match) return;
      const id = match[1];
      if (prefetched.has(id)) return;
      prefetched.add(id);
      const pre = document.createElement('link');
      pre.rel = 'prefetch'; pre.as = 'fetch'; pre.href = '/api/media/' + id + '/file';
      pre.dataset.bbtpPrefetch = '1';
      document.head.appendChild(pre);
      created.add(pre);
    };
    const attach = () => {
      ['#nav-prev-btn', '#nav-next-btn'].forEach((sel) => {
        const button = document.querySelector(sel);
        if (!button || button.dataset.bbtpPrefetchBound) return;
        button.dataset.bbtpPrefetchBound = '1';
        button.addEventListener('pointerenter', onIntent);
        button.addEventListener('focus', onIntent);
        bound.push([button, onIntent]);
      });
    };
    attach();
    const off = addDecorator(attach);
    return () => {
      off();
      bound.forEach(([button, fn]) => {
        button.removeEventListener('pointerenter', fn);
        button.removeEventListener('focus', fn);
        delete button.dataset.bbtpPrefetchBound;
      });
      bound.length = 0;
      created.forEach((pre) => pre.remove());
      created.clear();
      prefetched.clear();
    };
  };
  MOUNTS['collapse-memory'] = function () {
    const sections = [
      ['#hierarchy-media-toggle', '#hierarchy-media-content'],
      ['#edit-tags-toggle', '#edit-tags-content'],
      ['#suggested-tags-toggle', '#suggested-tags-content'],
    ];
    const handlers = [];
    sections.forEach(([bs, ps]) => {
      const button = document.querySelector(bs), panel = document.querySelector(ps);
      if (!button || !panel) return;
      const saved = get('collapse.' + ps, null);
      if (saved === 'closed' && getComputedStyle(panel).display !== 'none') button.click();
      if (saved === 'open' && getComputedStyle(panel).display === 'none') button.click();
      const fn = () => setTimeout(() => set('collapse.' + ps, getComputedStyle(panel).display === 'none' ? 'closed' : 'open'), 0);
      button.addEventListener('click', fn); handlers.push([button, fn]);
    });
    return () => handlers.forEach(([b, f]) => b.removeEventListener('click', f));
  };
  MOUNTS['sticky-sidebar'] = function () {
    if (!isMedia()) return () => {};
    const info = document.getElementById('media-info-content');
    const column = info && info.parentElement && info.parentElement.parentElement;
    if (!column) return () => {};
    column.classList.add('bbtp-sidebar');
    const style = addStyle('bbtp-sticky-style', '@media(min-width:1024px){.bbtp-sidebar{position:sticky;top:57px;align-self:start}}');
    return () => { style.remove(); column.classList.remove('bbtp-sidebar'); };
  };
  MOUNTS['copy-tools'] = function () {
    const info = document.getElementById('media-info-content');
    if (!info) return () => {};
    const id = mediaId();
    const row = document.createElement('div');
    row.id = 'bbtp-copy-row';
    row.style.cssText = 'display:flex;gap:4px;margin-top:8px';
    row.innerHTML = '<button type="button" class="btn" data-copy="tags">Copy tags</button>' +
      '<button type="button" class="btn" data-copy="source">Copy source</button>' +
      '<button type="button" class="btn" data-copy="filename">Copy filename</button>';
    row.addEventListener('click', async (e) => {
      const b = e.target.closest && e.target.closest('[data-copy]');
      if (!b) return;
      let text = '';
      const data = id ? await api('/api/media/' + id).catch(() => null) : null;
      if (b.dataset.copy === 'tags') {
        text = data ? (data.tags || []).map((t) => t.name || t).join(' ') : '';
        if (!text) text = [...document.querySelectorAll('#tags-container .tag-list a')].map((a) => a.textContent.trim()).join(' ');
      } else if (b.dataset.copy === 'source') {
        const input = document.getElementById('source-input');
        text = (input && input.value) || (data && data.source) || '';
      } else {
        const dl = document.getElementById('download-btn');
        text = (dl && dl.getAttribute('download')) || (data && data.filename) || (id ? 'media-' + id : '');
      }
      if (!text) { toast('Nothing to copy', 'err'); return; }
      toast((await copyText(text)) ? 'Copied' : 'Copy failed', 'ok');
    });
    info.appendChild(row);
    return () => row.remove();
  };

  /* ---------------- admin toolkit tab API ---------------- */
  window.BlombooruToolkit = {
    features: features.map((f) => ({ id: f.id, label: f.label, group: f.group })),
    isOn,
    setOn,
    toggleFeature,
    applyFeature,
    getZoom,
    setZoom,
  };

  function boot() {
    if (!document.getElementById('gallery-grid') && !isMedia() && !document.getElementById('url-import-section')) {
      setTimeout(boot, 400); return;
    }
    features.forEach((f) => applyFeature(f.id));
    setInterval(() => features.forEach((f) => applyFeature(f.id)), 2500);
  }
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', boot);
  else boot();
})();

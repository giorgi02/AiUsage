const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const POP_W = 340;
const GAP = 8;

const col = document.getElementById('col');
const list = document.getElementById('list');
const pop = document.getElementById('pop');
const probe = document.getElementById('probe');
const handle = document.getElementById('handle');

let providers = [];
let live = false;     // a snapshot event has arrived (newer than the initial get_snapshot)
let hoverId = null;   // provider whose popup is wanted
let hoverEl = null;
let syncing = null;   // the sync() pass in flight
let dirty = false;    // something changed since that pass measured it
let listHtml = '';    // what #list and #pop currently show
let popHtml = '';
let stageKey = '';    // bar size, window size and direction the window was last given
let stageW = 0;       // that window size
let stageH = 0;
let shapeKey = '';    // the popup's rectangles last made visible
let collapseTimer = 0;
const heights = new Map(); // provider id → its popup's { html, h } as last measured
let horiz = false;    // icons in a row, popup above/below instead of beside
let ready = false;    // orientation known; don't size the window before that

const now = () => Date.now() / 1000;
const esc = (s) => String(s ?? '').replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]));
const color = (left) => (left >= 50 ? '#3ecf7a' : left >= 20 ? '#f5b041' : '#ff5f57');

function dur(sec) {
  if (sec < 60) return '<1m';
  const d = Math.floor(sec / 86400), h = Math.floor((sec % 86400) / 3600), m = Math.floor((sec % 3600) / 60);
  if (d) return `${d}d ${h}h`;
  if (h) return `${h}h ${m}m`;
  return `${m}m`;
}

function ago(t) {
  const s = now() - t;
  if (s < 60) return 'just now';
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  return `${Math.floor(s / 3600)}h ago`;
}

/** A window whose reset time has passed since the last good fetch (asleep, offline, signed
 *  out) has rolled over: it starts again from full instead of showing stale numbers. */
function cur(w) {
  return w.resetsAt && w.resetsAt <= now() ? { ...w, left: 100, resetsAt: null, rolled: true } : w;
}

/** Some window reset since the last good fetch, so its "full" is a guess. */
const rolledOver = (p) => p.groups.some((g) => g.windows.some((w) => w.resetsAt && w.resetsAt <= now()));

/** Lowest remaining window of a kind across all groups (drives the rings). */
function worst(p, kind) {
  let w = null;
  for (const g of p.groups) for (const x0 of g.windows) {
    const x = cur(x0);
    if (x.kind === kind && (!w || x.left < w.left)) w = x;
  }
  return w;
}

/** Fraction of the window's time still to go: being above it means you're under pace. */
function pace(w) {
  if (!w || !w.resetsAt || !w.windowSecs) return null;
  return Math.min(1, Math.max(0, (w.resetsAt - now()) / w.windowSecs));
}

function ring(r, w, full) {
  const sw = 3.4, c = 2 * Math.PI * r;
  let s = `<circle cx="23" cy="23" r="${r}" fill="none" stroke="rgba(255,255,255,.12)" stroke-width="${sw}"/>`;
  const left = full ? 100 : w ? w.left : null;
  if (left == null) return s;
  if (left > 0.5) {
    const len = (Math.min(100, left) / 100) * c;
    s += `<circle cx="23" cy="23" r="${r}" fill="none" stroke="${color(left)}" stroke-width="${sw}" stroke-linecap="round" stroke-dasharray="${len.toFixed(2)} ${c.toFixed(2)}" transform="rotate(-90 23 23)"/>`;
  }
  const f = full ? null : pace(w);
  if (f != null) {
    const a = (f * 360 - 90) * (Math.PI / 180), r1 = r - sw / 2 - 0.8, r2 = r + sw / 2 + 0.8;
    const x = (rr) => (23 + Math.cos(a) * rr).toFixed(2), y = (rr) => (23 + Math.sin(a) * rr).toFixed(2);
    s += `<line x1="${x(r1)}" y1="${y(r1)}" x2="${x(r2)}" y2="${y(r2)}" stroke="#fff" stroke-width="1.6" stroke-linecap="round"/>`;
  }
  return s;
}

/** Outer ring: 5-hour limit, inner ring: weekly. A provider with only one of them gets one ring. */
function rings(p) {
  if (!p.limitsSupported) return ring(20.5, null, true);
  const short = worst(p, '5h'), week = worst(p, 'weekly');
  return !short !== !week ? ring(20.5, short || week) : ring(20.5, short) + ring(15, week);
}

function renderList(force) {
  if (!ready) return;
  const shown = providers.filter((p) => p.enabled && p.installed);
  // Nothing picked (or none of the picked CLIs found): a "+" that opens the agents window.
  const html = !shown.length ? '<div class="prov add" title="Add agents">+</div>' : shown.map((p) => {
    // Failing with nothing current to show: no numbers yet, or numbers from before a reset.
    // A short outage with fresh numbers doesn't dim the icon.
    const err = p.error && (!p.groups.length || rolledOver(p)) ? ' err' : '';
    const dot = p.updateAvailable ? '<i class="dot"></i>' : '';
    return `<div class="prov${err}" data-id="${p.id}"><svg viewBox="0 0 46 46">${rings(p)}</svg><img src="icons/${p.id}.png" alt="">${dot}</div>`;
  }).join('');
  // Most snapshots and timer ticks change nothing you can see: leave the DOM alone then.
  if (html === listHtml && !force) return;
  listHtml = html;
  list.innerHTML = html;
  if (hoverId) {
    hoverEl = list.querySelector(`[data-id="${hoverId}"]`);
    if (!hoverEl) hidePop(); // the hovered provider is gone
  }
  sync(); // the bar may have a new size
}

function popOf(p) {
  let h = `<div class="ph"><img src="icons/${p.id}.png" alt=""><b>${esc(p.name)}</b>`;
  if (p.plan) h += `<span class="plan">${esc(p.plan)}</span>`;
  h += `<span class="ver">${p.version ? 'v' + esc(p.version) : ''}</span></div>`;

  if (!p.limitsSupported) {
    h += `<div class="note">Usage limits aren't available from the ${esc(p.name)} CLI yet.</div>`;
  } else if (p.loading && !p.groups.length) {
    h += `<div class="note">Loading…</div>`;
  }
  for (const g of p.groups) {
    if (g.name) h += `<div class="gname">${esc(g.name)}</div>`;
    for (const w0 of g.windows) {
      const w = cur(w0), l = Math.round(w.left), f = pace(w);
      const reset = w.rolled ? 'reset' : w.resetsAt ? dur(Math.max(0, w.resetsAt - now())) : '';
      const fill = l < 50 ? color(l) : '#e6e6e8';
      const tick = f != null ? `<s style="left:${(f * 100).toFixed(1)}%"></s>` : '';
      h += `<div class="row"><span class="lbl" title="${esc(w.label)}">${esc(w.label)}</span>`
        + `<div class="bar"><i style="width:${l}%;background:${fill}"></i>${tick}</div>`
        + `<span class="pct">${l}% left</span><span class="rst">${reset}</span></div>`;
    }
  }
  if (p.error) h += `<div class="err">${esc(p.error)}</div>`;
  if (p.updateError) h += `<div class="err">Update failed: ${esc(p.updateError)}</div>`;
  if (p.versionError) h += `<div class="err">Couldn't check for updates: ${esc(p.versionError)}</div>`;

  const updated = p.limitsSupported && p.updatedAt ? 'Updated ' + ago(p.updatedAt) : '';
  h += `<div class="foot"><span>${updated}</span>`;
  if (p.updating) h += `<button disabled>Updating…</button>`;
  else if (p.updateAvailable) h += `<button class="upd" data-act="update" data-id="${p.id}">Update to ${esc(p.latest)}</button>`;
  h += p.loading
    ? `<button class="ref spin" disabled title="Refreshing…"><span>⟳</span></button></div>`
    : `<button class="ref" data-act="refresh" title="Refresh now"><span>⟳</span></button></div>`;
  return h;
}

function renderPop() {
  const p = providers.find((x) => x.id === hoverId);
  if (!p) return;
  const h = popOf(p);
  if (h === popHtml) return;
  popHtml = h;
  pop.innerHTML = h;
}

/** How tall a provider's popup is, whether or not it is the one being shown. */
function popHeight(p) {
  const html = popOf(p), known = heights.get(p.id);
  if (known && known.html === html) return known.h;
  probe.innerHTML = html;
  const h = probe.offsetHeight;
  probe.innerHTML = '';
  heights.set(p.id, { html, h });
  return h;
}

/** Positions the popup in the window: beside the hovered icon's column, or above/below its row. */
function placePop() {
  const cls = document.body.classList, ph = pop.offsetHeight;
  if (horiz) {
    const colX = cls.contains('left') ? stageW - col.offsetWidth : 0;
    const x = colX + hoverEl.offsetLeft - 4;
    pop.style.left = `${Math.min(Math.max(0, x), stageW - POP_W)}px`;
    pop.style.top = `${cls.contains('up') ? stageH - col.offsetHeight - GAP - ph : col.offsetHeight + GAP}px`;
  } else {
    const colY = cls.contains('up') ? stageH - col.offsetHeight : 0;
    pop.style.left = '';
    pop.style.top = `${Math.min(Math.max(0, colY + hoverEl.offsetTop - 4), stageH - ph)}px`;
  }
}

/**
 * Sizes the window for the bar plus the tallest popup of all, not just the hovered one.
 * So hovering never moves or resizes the window, which would show for a frame: the old
 * picture stays at the window's top-left until the page has repainted, and a bar pinned
 * to the bottom or right edge would jump. The window changes only when the bar or the
 * tallest popup changes size, or after a move to a place where the popup must open the
 * other way.
 */
async function stage() {
  const bw = col.offsetWidth, bh = col.offsetHeight;
  let ph = 0;
  for (const p of providers) if (p.enabled && p.installed) ph = Math.max(ph, popHeight(p));
  const w = !ph ? bw : horiz ? Math.max(bw, POP_W) : bw + GAP + POP_W;
  const h = !ph ? bh : horiz ? bh + GAP + ph : Math.max(bh, ph);
  const size = { bw, bh, w, h };
  const [left, up] = await invoke('plan_stage', { stage: size });
  const key = [bw, bh, w, h, left, up].join();
  if (key === stageKey || dirty) return;
  // The bar keeps its place on screen: it sticks to the side the window doesn't extend to.
  const cls = document.body.classList;
  cls.toggle('left', left);
  cls.toggle('up', up);
  stageW = w;
  stageH = h;
  await invoke('set_stage', { stage: size, left, up });
  stageKey = key;
  shapeKey = ''; // set_stage leaves only the bar visible
}

/** The popup and the strip between it and the bar, which the mouse crosses to reach it. */
function popRects() {
  const b = col.getBoundingClientRect(), p = pop.getBoundingClientRect();
  const strip = horiz
    ? [Math.max(b.left, p.left), Math.min(b.bottom, p.bottom), Math.min(b.right, p.right), Math.max(b.top, p.top)]
    : [Math.min(b.right, p.right), Math.max(b.top, p.top), Math.max(b.left, p.left), Math.min(b.bottom, p.bottom)];
  return [[p.left, p.top, p.right, p.bottom], strip];
}

/** Makes the hovered icon's popup the visible part of the window next to the bar, or nothing. */
async function shape() {
  let rects = [];
  if (hoverId && hoverEl) {
    placePop();
    rects = popRects();
  }
  const key = rects.join();
  if (key === shapeKey) return;
  await invoke('set_shape', { rects });
  shapeKey = key;
}

/**
 * Brings the window in line with the bar, the popups and the hover state. Passes never
 * overlap: a change that arrives while one is waiting for the backend is handled by
 * another pass afterwards, so a stale measurement can't shape the window last. Resolves
 * once everything has settled.
 */
function sync() {
  dirty = true;
  syncing ??= (async () => {
    try {
      while (dirty) {
        dirty = false;
        if (!ready) continue;
        await stage();
        if (!dirty) await shape();
      }
    } finally {
      syncing = null;
    }
  })();
  return syncing;
}

function showPop(id, el) {
  clearTimeout(collapseTimer);
  if (id === hoverId) return;
  hoverId = id;
  hoverEl = el;
  renderPop();
  pop.hidden = false;
  placePop(); // at once; the pass that follows makes it visible there
  sync();
}

function hidePop() {
  clearTimeout(collapseTimer);
  hoverId = hoverEl = null;
  pop.hidden = true;
  return sync();
}

function setOrientation(h) {
  horiz = h;
  ready = true;
  document.body.classList.toggle('horiz', h);
  renderList(true);
}

list.addEventListener('mouseover', (e) => {
  const el = e.target.closest('.prov');
  if (el && !el.classList.contains('add')) showPop(el.dataset.id, el);
});
list.addEventListener('click', (e) => {
  if (e.target.closest('.add')) invoke('open_admin');
});
document.documentElement.addEventListener('mouseleave', () => {
  clearTimeout(collapseTimer);
  collapseTimer = setTimeout(hidePop, 220);
});
document.documentElement.addEventListener('mouseenter', () => clearTimeout(collapseTimer));

pop.addEventListener('click', (e) => {
  const b = e.target.closest('button[data-act]');
  if (!b) return;
  if (b.dataset.act === 'update') invoke('run_update', { id: b.dataset.id });
  else invoke('refresh');
});

handle.addEventListener('mousedown', async (e) => {
  if (e.button !== 0) return;
  await hidePop();
  invoke('start_drag');
});

document.addEventListener('contextmenu', (e) => e.preventDefault());
// No native drag: an icon is an <img>, which the webview would otherwise let the user drag
// out and drop on the desktop or into another app as a picture.
document.addEventListener('dragstart', (e) => e.preventDefault());

listen('snapshot', (e) => {
  live = true;
  providers = e.payload;
  renderList();
  if (hoverId) renderPop();
  sync(); // a popup may have a new height
});

// The window rests at a new place, where the popup may have to open the other way.
listen('moved', sync);

listen('orientation', async (e) => {
  await hidePop();
  setOrientation(e.payload);
});

Promise.all([invoke('get_horizontal'), invoke('get_snapshot')]).then(([h, ps]) => {
  if (!live) providers = ps;
  setOrientation(h);
});

// Countdowns and pace ticks move slowly; a cheap re-render now and then is enough.
setInterval(() => {
  renderList();
  if (hoverId) renderPop();
}, 60000);

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const POP_W = 340;
const GAP = 8;

const col = document.getElementById('col');
const list = document.getElementById('list');
const pop = document.getElementById('pop');
const handle = document.getElementById('handle');

let providers = [];
let hoverId = null;   // provider whose popup is open
let hoverEl = null;
let expanded = false;
let curH = 0;
let baseKey = '';
let collapseTimer = 0;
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

/** Lowest remaining window of a kind across all groups (drives the rings). */
function worst(p, kind) {
  let w = null;
  for (const g of p.groups) for (const x of g.windows) if (x.kind === kind && (!w || x.left < w.left)) w = x;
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

function renderList() {
  if (!ready) return;
  const shown = providers.filter((p) => p.installed);
  list.innerHTML = shown.map((p) => {
    const rings = p.limitsSupported
      ? ring(20.5, worst(p, '5h')) + ring(15, worst(p, 'weekly'))
      : ring(20.5, null, true);
    const err = p.error && !p.groups.length ? ' err' : '';
    const dot = p.updateAvailable ? '<i class="dot"></i>' : '';
    return `<div class="prov${err}" data-id="${p.id}"><svg viewBox="0 0 46 46">${rings}</svg><img src="icons/${p.id}.png" alt="">${dot}</div>`;
  }).join('');
  if (hoverId) hoverEl = list.querySelector(`[data-id="${hoverId}"]`);

  const w = Math.ceil(col.offsetWidth), h = Math.ceil(col.offsetHeight);
  const key = `${w}x${h}`;
  if (key !== baseKey) {
    baseKey = key;
    invoke('set_base', { w, h });
  }
}

function renderPop() {
  const p = providers.find((x) => x.id === hoverId);
  if (!p) return;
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
    for (const w of g.windows) {
      const l = Math.round(w.left), f = pace(w);
      const reset = w.resetsAt ? dur(Math.max(0, w.resetsAt - now())) : '';
      const fill = l < 50 ? color(l) : '#e6e6e8';
      const tick = f != null ? `<s style="left:${(f * 100).toFixed(1)}%"></s>` : '';
      h += `<div class="row"><span class="lbl" title="${esc(w.label)}">${esc(w.label)}</span>`
        + `<div class="bar"><i style="width:${l}%;background:${fill}"></i>${tick}</div>`
        + `<span class="pct">${l}% left</span><span class="rst">${reset}</span></div>`;
    }
  }
  if (p.error) h += `<div class="err">${esc(p.error)}</div>`;
  if (p.updateError) h += `<div class="err">Update failed: ${esc(p.updateError)}</div>`;

  const updated = p.limitsSupported && p.updatedAt ? 'Updated ' + ago(p.updatedAt) : '';
  h += `<div class="foot"><span>${updated}</span>`;
  if (p.updating) h += `<button disabled>Updating…</button>`;
  else if (p.updateAvailable) h += `<button class="upd" data-act="update" data-id="${p.id}">Update to ${esc(p.latest)}</button>`;
  h += `<button class="ref" data-act="refresh" title="Refresh now">⟳</button></div>`;
  pop.innerHTML = h;
}

/** Positions the popup in a W×H window: beside the column, or above/below the row. */
function placePop(W, H, ph) {
  const cls = document.body.classList;
  if (horiz) {
    const colX = cls.contains('left') ? W - col.offsetWidth : 0;
    const x = colX + hoverEl.offsetLeft - 4;
    pop.style.left = `${Math.min(Math.max(0, x), W - POP_W)}px`;
    pop.style.top = cls.contains('up') ? '0px' : `${col.offsetHeight + GAP}px`;
  } else {
    pop.style.left = '';
    pop.style.top = `${Math.min(Math.max(0, hoverEl.offsetTop - 4), H - ph)}px`;
  }
}

/** Sizes the window to fit the popup next to the hovered icon. */
async function layoutPop() {
  if (!hoverId || !hoverEl) return;
  pop.style.visibility = 'hidden';
  pop.hidden = false;
  const ph = pop.offsetHeight, baseW = col.offsetWidth, baseH = col.offsetHeight;
  const W = horiz ? Math.max(baseW, POP_W) : baseW + GAP + POP_W;
  const H = horiz ? baseH + GAP + ph : Math.max(baseH, ph);
  const cls = document.body.classList;
  if (!expanded) {
    expanded = true;
    const [left, up] = await invoke('plan_expand', { w: W, h: H });
    // While the window is still bar-sized these class changes are invisible.
    cls.toggle('left', left);
    cls.toggle('up', horiz && up);
    placePop(W, H, ph);
    await invoke('expand', { w: W, h: H, left, up: horiz && up });
    curH = H;
  } else {
    placePop(W, H, ph);
    if (H !== curH) {
      curH = H;
      await invoke('expand', { w: W, h: H, left: cls.contains('left'), up: cls.contains('up') });
    }
  }
  if (hoverId) pop.style.visibility = '';
}

function open(id, el) {
  clearTimeout(collapseTimer);
  if (id === hoverId && expanded) return;
  hoverId = id;
  hoverEl = el;
  renderPop();
  layoutPop();
}

async function collapse() {
  clearTimeout(collapseTimer);
  if (!expanded) return;
  pop.hidden = true;
  hoverId = hoverEl = null;
  expanded = false;
  curH = 0;
  await invoke('collapse');
  document.body.classList.remove('left', 'up');
}

function setOrientation(h) {
  horiz = h;
  ready = true;
  document.body.classList.toggle('horiz', h);
  renderList();
}

list.addEventListener('mouseover', (e) => {
  const el = e.target.closest('.prov');
  if (el) open(el.dataset.id, el);
});
document.documentElement.addEventListener('mouseleave', () => {
  clearTimeout(collapseTimer);
  collapseTimer = setTimeout(collapse, 220);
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
  if (expanded) await collapse();
  invoke('start_drag');
});

document.addEventListener('contextmenu', (e) => e.preventDefault());

listen('snapshot', (e) => {
  providers = e.payload;
  renderList();
  if (hoverId) {
    renderPop();
    layoutPop();
  }
});

listen('orientation', async (e) => {
  if (expanded) await collapse();
  setOrientation(e.payload);
});

Promise.all([invoke('get_horizontal'), invoke('get_snapshot')]).then(([h, ps]) => {
  providers = ps;
  setOrientation(h);
});

// Countdowns and pace ticks move slowly; a cheap re-render now and then is enough.
setInterval(() => {
  renderList();
  if (hoverId) renderPop();
}, 30000);

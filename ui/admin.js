const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const onEl = document.getElementById('on');
const offEl = document.getElementById('off');
const countEl = document.getElementById('count');
const GAP = 6; // .list gap in admin.css

let providers = []; // snapshot order: the widget's agents first, in order
let shownKey = '';  // what the lists currently show
let shownOn = null; // ids on the widget at the last render, to animate new arrivals
let drag = null;    // reorder in progress
let busy = false;   // a change is on its way to the backend

const esc = (s) => String(s ?? '').replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' }[c]));
const icon = (d) => `<svg viewBox="0 0 16 16" width="14" height="14" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="${d}"/></svg>`;
const UP = icon('M4 10l4-4 4 4');
const DOWN = icon('M4 6l4 4 4-4');
const REMOVE = icon('M4.5 4.5l7 7M11.5 4.5l-7 7');
const PLUS = icon('M8 3.5v9M3.5 8h9');
const GRIP = '<svg viewBox="0 0 10 16" width="10" height="16" fill="currentColor">'
  + [3, 8, 13].map((y) => `<circle cx="2.5" cy="${y}" r="1.4"/><circle cx="7.5" cy="${y}" r="1.4"/>`).join('') + '</svg>';

const enabledIds = () => providers.filter((p) => p.enabled).map((p) => p.id);

function sub(p) {
  if (!p.installed) {
    const t = p.enabled ? 'CLI not found: hidden until it is installed' : 'Not found on this PC';
    return `<span class="warn">${t}</span>`;
  }
  const bits = [p.version ? 'v' + p.version : 'Installed', p.plan].filter(Boolean);
  return `<span>${esc(bits.join(' · '))}</span>`;
}

function card(p, i, n) {
  const fresh = p.enabled && shownOn && !shownOn.has(p.id) ? ' new' : '';
  if (!p.enabled) {
    return `<div class="card off${p.installed ? '' : ' missing'}" data-id="${esc(p.id)}">`
      + `<div class="ico"><img src="icons/${esc(p.id)}.png" alt=""></div>`
      + `<div class="meta"><b>${esc(p.name)}</b>${sub(p)}</div>`
      + `<div class="acts"><button class="add" data-act="add">${PLUS}Add</button></div></div>`;
  }
  return `<div class="card${fresh}" data-id="${esc(p.id)}">`
    + `<div class="grip" title="Drag to reorder">${GRIP}</div>`
    + `<div class="ico"><img src="icons/${esc(p.id)}.png" alt=""></div>`
    + `<div class="meta"><b>${esc(p.name)}</b>${sub(p)}</div>`
    + `<div class="acts">`
    + `<button class="ib" data-act="up" title="Move up"${i === 0 ? ' disabled' : ''}>${UP}</button>`
    + `<button class="ib" data-act="down" title="Move down"${i === n - 1 ? ' disabled' : ''}>${DOWN}</button>`
    + `<button class="ib rm" data-act="remove" title="Remove from the widget">${REMOVE}</button>`
    + `</div></div>`;
}

function render() {
  if (drag) return; // redrawn when the drag ends
  // Snapshots arrive with every usage update; only redraw when something shown here changed.
  const key = JSON.stringify(providers.map((p) => [p.id, p.name, p.enabled, p.installed, p.version, p.plan]));
  if (key === shownKey) return;
  shownKey = key;
  const on = providers.filter((p) => p.enabled), off = providers.filter((p) => !p.enabled);
  onEl.innerHTML = on.length
    ? on.map((p, i) => card(p, i, on.length)).join('')
    : '<div class="empty">Nothing on the widget yet. Add an agent below.</div>';
  offEl.innerHTML = off.length
    ? off.map((p) => card(p)).join('')
    : '<div class="empty">All agents are on the widget.</div>';
  countEl.textContent = on.length;
  shownOn = new Set(on.map((p) => p.id));
}

async function save(ids, refocus) {
  busy = true;
  try {
    providers = await invoke('set_agents', { ids });
  } finally {
    busy = false;
    shownKey = '';
    render();
  }
  // Keep keyboard users on the button they pressed (the list was rebuilt).
  if (refocus) document.querySelector(`[data-id="${refocus.id}"] [data-act="${refocus.act}"]:not(:disabled)`)?.focus();
}

document.addEventListener('click', (e) => {
  const b = e.target.closest('button[data-act]');
  if (!b || busy || drag) return;
  const id = b.closest('.card').dataset.id, act = b.dataset.act;
  const ids = enabledIds(), i = ids.indexOf(id);
  const swap = (j) => { [ids[i], ids[j]] = [ids[j], ids[i]]; };
  if (act === 'add') ids.push(id);
  else if (act === 'remove') ids.splice(i, 1);
  else if (act === 'up' && i > 0) swap(i - 1);
  else if (act === 'down' && i < ids.length - 1) swap(i + 1);
  else return;
  save(ids, (act === 'up' || act === 'down') && { id, act });
});

// ---- drag to reorder: the card follows the pointer, the others slide out of its way.

onEl.addEventListener('pointerdown', (e) => {
  const grip = e.target.closest('.grip');
  if (!grip || e.button !== 0 || busy || drag) return;
  e.preventDefault();
  const el = grip.closest('.card'), cards = [...onEl.querySelectorAll('.card')];
  const from = cards.indexOf(el);
  drag = { el, cards, from, to: from, y0: e.clientY, step: el.offsetHeight + GAP, pointer: e.pointerId };
  grip.setPointerCapture(e.pointerId);
  el.classList.add('drag');
  onEl.classList.add('sorting');
});

onEl.addEventListener('pointermove', (e) => {
  if (!drag || e.pointerId !== drag.pointer) return;
  const { el, cards, from, step } = drag;
  const dy = Math.min((cards.length - 1 - from) * step, Math.max(-from * step, e.clientY - drag.y0));
  el.style.transform = `translateY(${dy}px)`;
  const to = from + Math.round(dy / step);
  drag.to = to;
  cards.forEach((c, i) => {
    if (c === el) return;
    const shift = i > from && i <= to ? -step : i < from && i >= to ? step : 0;
    c.style.transform = shift ? `translateY(${shift}px)` : '';
  });
});

function endDrag(e) {
  if (!drag || e.pointerId !== drag.pointer) return;
  const { el, cards, from, to, step } = drag;
  // Glide into the slot, then save (which redraws the list in the new order).
  el.classList.remove('drag');
  el.style.transform = to === from ? '' : `translateY(${(to - from) * step}px)`;
  onEl.classList.remove('sorting');
  const ids = cards.map((c) => c.dataset.id);
  ids.splice(to, 0, ids.splice(from, 1)[0]);
  setTimeout(() => {
    drag = null;
    if (to !== from) save(ids);
    else render();
  }, 160);
}
onEl.addEventListener('pointerup', endDrag);
onEl.addEventListener('pointercancel', endDrag);

document.addEventListener('contextmenu', (e) => e.preventDefault());
// No native drag: an icon is an <img>, which the webview would otherwise let the user drag
// out and drop on the desktop or into another app as a picture.
document.addEventListener('dragstart', (e) => e.preventDefault());

// ---- the widget's switches (show, on top, layout, self-updates)

const switches = [...document.querySelectorAll('#settings .sw')];
const fold = document.getElementById('fold');
const foldHead = document.getElementById('foldHead');
const foldBody = document.getElementById('foldBody');
const foldSum = document.getElementById('foldSum');

// Folded by default; the choice is kept for the next time the window opens.
function setOpen(open) {
  fold.classList.toggle('open', open);
  foldHead.setAttribute('aria-expanded', open);
  foldBody.inert = !open;
  try { localStorage.setItem('settingsOpen', open ? '1' : ''); } catch {}
}
setOpen(!!localStorage.getItem('settingsOpen'));

foldHead.addEventListener('click', () => setOpen(!fold.classList.contains('open')));
// Once unfolded, bring the switches into view if the window is too short for them.
foldBody.addEventListener('transitionend', (e) => {
  if (e.target === foldBody && fold.classList.contains('open')) fold.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
});

function showSettings(s) {
  for (const sw of switches) {
    sw.checked = !!s[sw.dataset.key];
    sw.disabled = false;
  }
  // The folded header tells what is set without opening it.
  const bits = [
    s.visible ? 'Shown' : 'Hidden',
    s.onTop ? 'On top' : 'On the desktop',
    s.horizontal ? 'Horizontal' : 'Vertical',
    s.autostart && 'Starts with Windows',
    s.autoUpdate && 'Auto-update',
  ].filter(Boolean);
  foldSum.textContent = bits.join(' · ');
  foldSum.classList.toggle('warn', !s.visible);
}

document.getElementById('settings').addEventListener('change', async (e) => {
  const sw = e.target.closest('.sw');
  if (!sw) return;
  // One change at a time; the answer is the backend's state, which the switches then show.
  switches.forEach((x) => { x.disabled = true; });
  try {
    showSettings(await invoke('set_setting', { key: sw.dataset.key, on: sw.checked }));
  } catch {
    showSettings(await invoke('get_settings'));
  }
});

invoke('get_settings').then((s) => {
  showSettings(s);
  requestAnimationFrame(() => requestAnimationFrame(() => fold.classList.add('ready')));
});

listen('snapshot', (e) => {
  if (busy) return; // set_agents answers with the newest list itself
  providers = e.payload;
  render();
});

invoke('get_snapshot').then((ps) => {
  providers = ps;
  render();
});

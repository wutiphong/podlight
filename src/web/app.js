// podlight web UI. Plain JS, no build step: the server embeds this file.
// Cluster data is only ever put into the page as text (textContent / attributes),
// never as HTML.
'use strict';

const $ = (id) => document.getElementById(id);

const FAVORITES = [
  'pods', 'deployments.apps', 'statefulsets.apps', 'daemonsets.apps', 'replicasets.apps',
  'jobs.batch', 'cronjobs.batch', 'services', 'ingresses.networking.k8s.io', 'configmaps',
  'secrets', 'persistentvolumeclaims', 'nodes', 'namespaces',
];
const TOOLS = [
  ['events', 'Events'],
  ['doctor', 'Doctor'],
  ['cost', 'Cost'],
  ['history', 'History'],
];
const RESTARTABLE = ['Deployment', 'StatefulSet', 'DaemonSet'];
const SCALABLE = ['Deployment', 'StatefulSet', 'ReplicaSet', 'ReplicationController'];
const WITH_LOGS = ['Pod', 'Deployment', 'StatefulSet', 'DaemonSet', 'ReplicaSet', 'Job', 'Service', 'ReplicationController'];
const BAD = /CrashLoopBackOff|Error|Failed|ImagePull|ErrImage|OOMKilled|Evicted|NotReady|Unknown|Terminating|ContainerCannotRun|Pending|Lost/;
const MAX_LOG_LINES = 20000;
const REFRESH_MS = 5000;

const state = {
  info: null,
  resources: [],
  ns: 'all',
  view: null, // {type: 'res', res} | {type: 'tool', tool}
  table: null,
  sort: null, // {col, dir}
  selected: null, // row key
  drawer: null, // {res, ns, name, tab, ...}
  extra: {}, // per-tool options: events.warnings, doctor.weight, cost.byNs, history.kind
  timer: null,
  seq: 0, // the newest load; older answers are dropped
  inflight: false,
  logs: null, // {source, lines, ended}
};

// ---------- helpers ----------

function el(tag, props = {}, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (v === false || v == null) continue;
    if (k === 'class') e.className = v;
    else if (k === 'text') e.textContent = v;
    else if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else e.setAttribute(k, v === true ? '' : v);
  }
  for (const k of kids.flat()) {
    if (k == null || k === false) continue;
    e.append(k instanceof Node ? k : String(k));
  }
  return e;
}

function qs(params) {
  const u = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v !== null && v !== undefined && v !== '' && v !== false) u.set(k, v === true ? 'true' : v);
  }
  return u.toString();
}

async function api(path, params = {}) {
  const r = await fetch(`${path}?${qs(params)}`, { credentials: 'same-origin' });
  const body = await r.json().catch(() => ({ error: r.statusText }));
  if (!r.ok) throw new Error(body.error || r.statusText);
  return body;
}

async function post(path, body) {
  const r = await fetch(path, {
    method: 'POST',
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  });
  const out = await r.json().catch(() => ({ error: r.statusText }));
  if (!r.ok) throw new Error(out.error || r.statusText);
  return out;
}

function toast(text, kind = 'info') {
  const t = el('div', { class: kind, text });
  $('toast').append(t);
  setTimeout(() => t.remove(), kind === 'error' ? 8000 : 4000);
}

async function copy(text) {
  try {
    await navigator.clipboard.writeText(text);
    toast('Copied', 'ok');
  } catch (e) {
    toast(`Copy failed: ${e.message}`, 'error');
  }
}

function nsParam() {
  return state.ns === 'all' ? '' : state.ns;
}

function resource(name) {
  return state.resources.find((r) => r.name === name);
}

function resourceOfKind(kind) {
  return state.resources.find((r) => r.kind === kind && r.group === '')
    || state.resources.find((r) => r.kind === kind);
}

// "3d4h", "15m", "20s" → seconds, for sorting age columns.
function ageSecs(s) {
  const m = /^(?:(\d+)y)?(?:(\d+)d)?(?:(\d+)h)?(?:(\d+)m)?(?:(\d+)s)?$/.exec(s);
  if (!m || s === '') return null;
  const [, y, d, h, mi, se] = m.map((x) => +x || 0);
  return (((y * 365 + d) * 24 + h) * 60 + mi) * 60 + se;
}

function compare(a, b) {
  const aa = ageSecs(a);
  const bb = ageSecs(b);
  if (aa !== null && bb !== null) return aa - bb;
  return String(a).localeCompare(String(b), undefined, { numeric: true, sensitivity: 'base' });
}

// ---------- modal ----------

function modal(title, body, buttons) {
  const d = $('modal');
  d.replaceChildren();
  const close = () => d.close();
  const foot = el('div', { class: 'foot' });
  for (const b of buttons || [{ label: 'Close' }]) {
    foot.append(el('button', {
      class: b.class || (b.primary ? '' : 'ghost'),
      text: b.label,
      onclick: async () => {
        if (b.run && (await b.run()) === false) return;
        close();
      },
    }));
  }
  d.append(el('div', { class: 'dlg' }, el('h3', { text: title }), el('div', { class: 'body' }, body), foot));
  d.showModal();
  const first = d.querySelector('input, .foot button:last-child');
  if (first) first.focus();
}

function confirmAction(message, label, run) {
  modal('Confirm', el('p', { text: message }), [
    { label: 'Cancel' },
    { label, class: 'danger', run },
  ]);
}

// ---------- boot ----------

async function boot() {
  try {
    state.info = await api('/api/info');
  } catch (e) {
    $('empty').textContent = e.message;
    return;
  }
  const fromHash = parseHash();
  state.ns = fromHash.ns || state.info.namespace || 'all';
  renderHeader();
  await Promise.all([loadResources(), loadNamespaces()]);
  bindUI();
  navigate(fromHash.view || { type: 'res', res: 'pods' }, false);
}

function renderHeader() {
  const i = state.info;
  const ctx = $('ctx');
  ctx.replaceChildren(...i.contexts.map((c) => el('option', { value: c, text: c, selected: c === i.context })));
  $('ro').hidden = !i.readonly;
  $('cluster').textContent = `${i.cluster} · ${i.server_version} · podlight ${i.version}`;
}

async function loadResources() {
  try {
    state.resources = await api('/api/resources');
  } catch (e) {
    toast(`Resources: ${e.message}`, 'error');
  }
  renderSide();
}

async function loadNamespaces() {
  let names = [];
  try {
    names = await api('/api/namespaces');
  } catch (e) {
    toast(`Namespaces: ${e.message}`, 'error');
  }
  if (state.ns !== 'all' && !names.includes(state.ns)) names.unshift(state.ns);
  const sel = $('ns');
  sel.replaceChildren(
    el('option', { value: 'all', text: 'all namespaces', selected: state.ns === 'all' }),
    ...names.map((n) => el('option', { value: n, text: n, selected: n === state.ns })),
  );
}

function renderSide() {
  const q = $('resFilter').value.trim().toLowerCase();
  const match = (r) => !q || r.name.includes(q) || r.kind.toLowerCase().includes(q) || r.short.includes(q);
  const cur = state.view;
  const item = (label, hint, on, go) => el('li', { class: on ? 'on' : '', title: hint || label, onclick: go },
    el('span', { text: label }), hint ? el('span', { class: 'muted', text: hint }) : null);
  $('fav').replaceChildren(...FAVORITES.map(resource).filter((r) => r && match(r)).map((r) =>
    item(r.kind, r.short[0] || '', cur && cur.type === 'res' && cur.res === r.name, () => navigate({ type: 'res', res: r.name }))));
  $('tools').replaceChildren(...TOOLS.filter(([, l]) => !q || l.toLowerCase().includes(q)).map(([t, l]) =>
    item(l, '', cur && cur.type === 'tool' && cur.tool === t, () => navigate({ type: 'tool', tool: t }))));
  const all = state.resources.filter(match);
  $('resCount').textContent = `(${all.length})`;
  $('allres').replaceChildren(...all.map((r) =>
    item(r.plural, r.group || 'core', cur && cur.type === 'res' && cur.res === r.name, () => navigate({ type: 'res', res: r.name }))));
}

// ---------- routing ----------

function parseHash() {
  const h = decodeURIComponent(location.hash.slice(1));
  const [path, query] = h.split('?');
  const params = new URLSearchParams(query || '');
  const out = { ns: params.get('ns') };
  if (path.startsWith('tool/')) out.view = { type: 'tool', tool: path.slice(5) };
  else if (path) out.view = { type: 'res', res: path };
  return out;
}

function writeHash() {
  const v = state.view;
  const path = v.type === 'tool' ? `tool/${v.tool}` : v.res;
  const h = `#${path}?ns=${encodeURIComponent(state.ns)}`;
  if (location.hash !== h) history.replaceState(null, '', h);
}

function navigate(view, closeDrawer = true) {
  if (view.type === 'res' && !resource(view.res)) {
    const r = state.resources.find((x) => x.plural === view.res || x.short.includes(view.res));
    if (!r) {
      toast(`Unknown resource ${view.res}`, 'error');
      view = { type: 'res', res: 'pods' };
    } else {
      view = { type: 'res', res: r.name };
    }
  }
  state.view = view;
  state.table = null;
  state.sort = null;
  state.selected = null;
  $('filter').value = '';
  if (closeDrawer) closeDetail();
  writeHash();
  renderSide();
  renderExtra();
  load(false);
}

// ---------- the main table ----------

function title() {
  const v = state.view;
  if (v.type === 'tool') return TOOLS.find(([t]) => t === v.tool)?.[1] || v.tool;
  const r = resource(v.res);
  return r ? plural(r.kind) : v.res;
}

function plural(kind) {
  if (/[^aeiou]y$/.test(kind)) return `${kind.slice(0, -1)}ies`;
  if (/(s|x|ch|sh)$/.test(kind)) return `${kind}es`;
  return `${kind}s`;
}

// The RFC 3339 timestamp the API server puts first on each log line; lines
// without one sort as the line before them.
function logTime(line) {
  const sp = line.indexOf(' ');
  return sp > 0 && /^\d{4}-\d\d-\d\dT/.test(line) ? line.slice(0, sp) : null;
}

// Merge a batch into `lines` by timestamp, as the terminal UI does: streams of
// several pods arrive in any order.
function mergeLogLines(lines, batch) {
  let last = lines.length ? logTime(lines[lines.length - 1]) : null;
  const keyed = batch.map((l) => {
    const t = logTime(l);
    if (t) last = t;
    return [t || last || '', l];
  });
  keyed.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
  const first = keyed.length ? keyed[0][0] : '';
  // Lines already in place stay; only the tail newer than the batch's oldest line is merged.
  let lo = 0;
  let hi = lines.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if ((logTime(lines[mid]) || '') <= first) lo = mid + 1;
    else hi = mid;
  }
  const tail = lines.splice(lo).map((l) => [logTime(l) || '', l]);
  let i = 0;
  let j = 0;
  while (i < tail.length || j < keyed.length) {
    if (j >= keyed.length || (i < tail.length && tail[i][0] <= keyed[j][0])) lines.push(tail[i++][1]);
    else lines.push(keyed[j++][1]);
  }
}

async function load(quiet) {
  const v = state.view;
  if (!v || (quiet && state.inflight)) return;
  const seq = ++state.seq;
  const current = () => state.seq === seq && state.view === v;
  state.inflight = true;
  if (!quiet) {
    $('title').textContent = title();
    $('empty').textContent = 'Loading…';
    $('summary').replaceChildren();
    if (!state.table) $('grid').hidden = true;
  }
  try {
    let table;
    const summary = [];
    if (v.type === 'res') {
      table = await api('/api/list', { res: v.res, ns: nsParam(), quiet });
    } else if (v.tool === 'events') {
      table = await api('/api/events', { ns: nsParam(), warnings: state.extra.warnings, quiet });
    } else if (v.tool === 'history') {
      const out = await api('/api/history', { kind: state.extra.kind });
      table = out.table;
      summary.push(el('div', { class: 'note', text: out.file ? `Kept in ${out.file}` : 'Not written to a file (PODLIGHT_HISTORY=off)' }));
    } else if (v.tool === 'doctor') {
      const out = await api('/api/doctor', { ns: nsParam(), weight: state.extra.weight });
      table = out.table;
      summary.push(...doctorSummary(out.report));
    } else if (v.tool === 'cost') {
      const out = await api('/api/cost', { ns: nsParam(), by_namespace: state.extra.byNs });
      table = out.table;
      summary.push(...costSummary(out));
    }
    if (!current()) return;
    state.table = table;
    if (!quiet || summary.length) $('summary').replaceChildren(...summary);
    renderTable();
  } catch (e) {
    if (current()) {
      if (!quiet) {
        state.table = null;
        $('grid').hidden = true;
      }
      $('empty').textContent = `Error: ${e.message}`;
    }
  } finally {
    if (state.seq === seq) state.inflight = false;
  }
}

function doctorSummary(r) {
  const n = (s) => r.findings.filter((f) => f.severity === s).length;
  const gradeClass = r.grade === 'A' || r.grade === 'B' ? 'ok' : r.grade === 'C' ? 'warn' : 'bad';
  const out = [
    el('div', { class: `card grade ${gradeClass}` }, el('div', { class: 'k', text: 'Grade' }), el('div', { class: 'v', text: r.grade })),
    el('div', { class: 'card' }, el('div', { class: 'k', text: `Score (${r.weighting === 'objects' ? 'by object' : 'by kind'})` }), el('div', { class: 'v', text: `${Math.round(r.score)}%` })),
    el('div', { class: `card ${n('error') ? 'bad' : ''}` }, el('div', { class: 'k', text: 'Errors' }), el('div', { class: 'v', text: n('error') })),
    el('div', { class: `card ${n('warn') ? 'warn' : ''}` }, el('div', { class: 'k', text: 'Warnings' }), el('div', { class: 'v', text: n('warn') })),
    el('div', { class: 'card' }, el('div', { class: 'k', text: 'Info' }), el('div', { class: 'v', text: n('info') })),
    el('div', { class: 'card' }, el('div', { class: 'k', text: 'Kinds scanned' }), el('div', { class: 'v', text: r.kinds.length })),
  ];
  const notes = [];
  if (r.skipped.length) notes.push(`Not scanned: ${r.skipped.map(([k, why]) => `${k} (${why})`).join(', ')}`);
  if (r.hidden_system) notes.push(`${r.hidden_system} info findings hidden in system namespaces (pick that namespace to see them).`);
  if (notes.length) out.push(el('div', { class: 'note', text: notes.join(' · ') }));
  return out;
}

function costSummary(c) {
  const s = c.summary;
  const card = (k, v) => el('div', { class: 'card' }, el('div', { class: 'k', text: k }), el('div', { class: 'v', text: v }));
  const out = [
    card('Monthly (in scope)', s.total),
    card('Node capacity', s.capacity),
    card('Requested', s.requested),
    card('Used', s.used ?? 'n/a'),
    card('Nodes', s.nodes),
    el('div', { class: 'note', text: `Usage: ${s.basis}` }),
  ];
  if (c.skipped.length) out.push(el('div', { class: 'note', text: `Skipped: ${c.skipped.map(([k, w]) => `${k} (${w})`).join(', ')}` }));
  return out;
}

function renderExtra() {
  const v = state.view;
  const x = $('extra');
  x.replaceChildren();
  const seg = (options, current, set) => el('span', { class: 'seg' }, ...options.map(([val, label]) =>
    el('button', { class: (current ?? '') === val ? 'on' : '', text: label, onclick: () => { set(val); renderExtra(); load(false); } })));
  if (v.type !== 'tool') return;
  if (v.tool === 'events') {
    x.append(seg([['', 'All'], ['true', 'Warnings']], state.extra.warnings, (val) => { state.extra.warnings = val; }));
  } else if (v.tool === 'history') {
    x.append(seg([['', 'All'], ['read', 'Reads'], ['write', 'Writes'], ['command', 'Commands']], state.extra.kind, (val) => { state.extra.kind = val; }));
  } else if (v.tool === 'doctor') {
    x.append(seg([['', 'By kind'], ['objects', 'By object']], state.extra.weight, (val) => { state.extra.weight = val; }));
  } else if (v.tool === 'cost') {
    x.append(seg([['', 'Workloads'], ['true', 'Namespaces']], state.extra.byNs, (val) => { state.extra.byNs = val; }));
  }
}

function rowKey(r) {
  return `${r.namespace || ''}/${r.name}`;
}

function visibleColumns(t) {
  const wide = $('wide').checked;
  return t.columns.map((c, i) => [c, i]).filter(([c]) => wide || c.priority === 0);
}

function visibleRows(t) {
  const f = $('filter').value.trim().toLowerCase();
  let rows = t.rows;
  if (f) {
    const neg = f.startsWith('!');
    const needle = neg ? f.slice(1) : f;
    rows = rows.filter((r) => {
      const hit = r.cells.some((c) => c.toLowerCase().includes(needle)) || r.name.toLowerCase().includes(needle);
      return neg ? !hit : hit;
    });
  }
  if (state.sort) {
    const { col, dir } = state.sort;
    rows = [...rows].sort((a, b) => dir * compare(a.cells[col] ?? '', b.cells[col] ?? ''));
  }
  return rows;
}

function rowClass(t, r) {
  const v = state.view;
  if (v.type === 'tool' && (v.tool === 'doctor' || v.tool === 'history' || v.tool === 'cost')) return '';
  if (v.type === 'tool' && v.tool === 'events') {
    const i = t.columns.findIndex((c) => c.name === 'TYPE');
    return r.cells[i] === 'Warning' ? 'warn' : '';
  }
  const st = t.columns.findIndex((c) => c.name === 'STATUS');
  if (st >= 0 && BAD.test(r.cells[st] || '')) return 'bad';
  const ready = t.columns.findIndex((c) => c.name === 'READY');
  if (ready >= 0) {
    const m = /^(\d+)\/(\d+)$/.exec(r.cells[ready] || '');
    if (m && m[1] !== m[2] && !(st >= 0 && /Completed|Succeeded/.test(r.cells[st]))) return 'warn';
  }
  return '';
}

function renderTable() {
  const t = state.table;
  if (!t) return;
  const cols = visibleColumns(t);
  const rows = visibleRows(t);
  const grid = $('grid');
  grid.hidden = false;
  grid.tHead.replaceChildren(el('tr', {}, ...cols.map(([c, i]) => {
    const sorted = state.sort && state.sort.col === i;
    const arrow = sorted ? (state.sort.dir > 0 ? ' ▲' : ' ▼') : '';
    return el('th', {
      class: sorted ? 'sorted' : '',
      text: c.name + arrow,
      onclick: () => {
        state.sort = sorted && state.sort.dir > 0 ? { col: i, dir: -1 } : sorted ? null : { col: i, dir: 1 };
        renderTable();
      },
    });
  })));
  const body = el('tbody');
  for (const r of rows) {
    const key = rowKey(r);
    const tr = el('tr', {
      class: [rowClass(t, r), state.selected === key ? 'sel' : ''].join(' ').trim(),
      onclick: () => openRow(r),
    });
    for (const [c, i] of cols) {
      const v = r.cells[i] ?? '';
      const cls = [];
      if (c.name === 'NAME' || c.name === 'WORKLOAD') cls.push('name');
      if (c.name === 'LEVEL') cls.push(`lv-${v}`);
      if (c.name === 'TYPE' && v === 'Warning') cls.push('ty-Warning');
      if (c.name === 'MESSAGE' || c.name === 'DETAIL') cls.push('wrap');
      if (c.name === 'STATUS') cls.push('st');
      tr.append(el('td', { class: cls.join(' '), title: v, text: v }));
    }
    body.append(tr);
  }
  grid.tBodies[0].replaceWith(body);
  $('count').textContent = rows.length === t.rows.length ? `${t.rows.length}` : `${rows.length} of ${t.rows.length}`;
  $('empty').textContent = rows.length ? '' : (t.rows.length ? 'No rows match the filter.' : 'Nothing here.');
}

function moveSelection(step) {
  const t = state.table;
  if (!t) return;
  const rows = visibleRows(t);
  if (!rows.length) return;
  let i = rows.findIndex((r) => rowKey(r) === state.selected);
  i = Math.max(0, Math.min(rows.length - 1, i + step));
  state.selected = rowKey(rows[i]);
  renderTable();
  document.querySelector('tbody tr.sel')?.scrollIntoView({ block: 'nearest' });
}

function selectedRow() {
  const t = state.table;
  return t && visibleRows(t).find((r) => rowKey(r) === state.selected);
}

// What a row opens: an object in the drawer, or a history entry.
function openRow(r) {
  state.selected = rowKey(r);
  renderTable();
  const v = state.view;
  const t = state.table;
  const cell = (name) => r.cells[t.columns.findIndex((c) => c.name === name)];
  if (v.type === 'res') {
    openDetail({ res: v.res, ns: r.namespace || '', name: r.name });
  } else if (v.tool === 'events') {
    const [kind, name] = (cell('OBJECT') || '').split('/');
    const res = resourceOfKind(kind);
    if (res && name) openDetail({ res: res.name, ns: r.namespace || nsParam(), name });
  } else if (v.tool === 'doctor') {
    const res = resourceOfKind(cell('KIND'));
    if (res) openDetail({ res: res.name, ns: r.namespace || '', name: r.name });
  } else if (v.tool === 'cost') {
    const kind = cell('KIND');
    const name = cell('WORKLOAD');
    const res = kind && resourceOfKind(kind);
    if (res && name) openDetail({ res: res.name, ns: cell('NAMESPACE'), name });
    else if (cell('NAMESPACE') && !kind) {
      state.ns = cell('NAMESPACE');
      $('ns').value = state.ns;
      state.extra.byNs = '';
      renderExtra();
      writeHash();
      load(false);
    }
  } else if (v.tool === 'history') {
    const cols = t.columns.map((c) => c.name);
    modal('History entry', el('dl', { class: 'keys' }, ...cols.flatMap((c, i) => [el('dt', { text: c }), el('dd', { text: r.cells[i] })])), [
      { label: 'Copy detail', run: () => { copy(cell('DETAIL')); return false; } },
      { label: 'Close', primary: true },
    ]);
  }
}

// ---------- the detail drawer ----------

function openDetail(d) {
  const res = resource(d.res);
  if (!res) return;
  stopLogs();
  state.drawer = { ...d, kind: res.kind, tab: state.drawer && state.drawer.res === d.res ? state.drawer.tab : 'yaml' };
  if (state.drawer.tab === 'logs' && !WITH_LOGS.includes(res.kind)) state.drawer.tab = 'yaml';
  $('drawer').hidden = false;
  $('dkind').textContent = `${res.kind}${d.ns ? ` · ${d.ns}` : ''}`;
  $('dname').textContent = d.name;
  renderActions(res);
  renderTabs(res);
  showTab();
}

function closeDetail() {
  stopLogs();
  state.drawer = null;
  $('drawer').hidden = true;
}

function renderActions(res) {
  const a = $('dactions');
  a.replaceChildren();
  if (state.info.readonly) return;
  const d = state.drawer;
  const what = `${res.kind} ${d.ns ? `${d.ns}/` : ''}${d.name}`;
  const act = async (body, ok) => {
    try {
      const out = await post('/api/action', { res: d.res, ns: d.ns, name: d.name, ...body });
      toast(out.message || ok, 'ok');
      load(true);
    } catch (e) {
      toast(e.message, 'error');
    }
  };
  if (RESTARTABLE.includes(res.kind)) {
    a.append(el('button', { class: 'ghost small', text: 'Restart', onclick: () =>
      confirmAction(`Rolling restart of ${what}?`, 'Restart', () => act({ verb: 'restart' })) }));
  }
  if (SCALABLE.includes(res.kind)) {
    a.append(el('button', { class: 'ghost small', text: 'Scale', onclick: () => scaleDialog(what, act) }));
  }
  if (res.verbs.includes('delete')) {
    a.append(el('button', { class: 'danger small', text: 'Delete', onclick: () =>
      confirmAction(`Delete ${what}?`, 'Delete', async () => { await act({ verb: 'delete' }); closeDetail(); }) }));
  }
}

async function scaleDialog(what, act) {
  const d = state.drawer;
  let current = '';
  try {
    const obj = await api('/api/object', { res: d.res, ns: d.ns, name: d.name, view: 'json', quiet: true });
    current = obj.spec?.replicas ?? '';
  } catch { /* the field is only a hint */ }
  const input = el('input', { type: 'number', min: '0', value: String(current) });
  input.addEventListener('keydown', (e) => { if (e.key === 'Enter') $('modal').querySelector('.foot button:last-child').click(); });
  modal(`Scale ${what}`, el('p', {}, 'Replicas: ', input), [
    { label: 'Cancel' },
    {
      label: 'Scale',
      primary: true,
      run: () => {
        const n = Number(input.value);
        if (!Number.isInteger(n) || n < 0) {
          toast('Replicas must be a whole number, 0 or more', 'error');
          return false;
        }
        act({ verb: 'scale', replicas: n });
        return true;
      },
    },
  ]);
}

function renderTabs(res) {
  const tabs = [['yaml', 'YAML'], ['describe', 'Describe'], ['events', 'Events']];
  if (WITH_LOGS.includes(res.kind)) tabs.push(['logs', 'Logs']);
  $('dtabs').replaceChildren(...tabs.map(([t, label]) => el('button', {
    class: state.drawer.tab === t ? 'on' : '',
    text: label,
    onclick: () => {
      stopLogs();
      state.drawer.tab = t;
      renderTabs(res);
      showTab();
    },
  })));
}

async function showTab() {
  const d = state.drawer;
  const body = $('dbody');
  body.replaceChildren(el('div', { class: 'loading', text: 'Loading…' }));
  const params = { res: d.res, ns: d.ns, name: d.name };
  try {
    if (d.tab === 'yaml' || d.tab === 'describe') {
      const out = await api('/api/object', { ...params, view: d.tab });
      if (state.drawer !== d) return;
      textPane(body, out.text);
    } else if (d.tab === 'events') {
      const t = await api('/api/events', { ns: d.ns, kind: d.kind, name: d.name });
      if (state.drawer !== d) return;
      eventsPane(body, t);
    } else if (d.tab === 'logs') {
      await logsPane(body, d);
    }
  } catch (e) {
    if (state.drawer === d) body.replaceChildren(el('div', { class: 'err', text: e.message }));
  }
}

function textPane(body, text) {
  const pre = el('pre', { class: 'text', text });
  const find = el('input', { type: 'search', placeholder: 'Find in text' });
  find.addEventListener('input', () => highlight(pre, text, find.value));
  body.replaceChildren(
    el('div', { class: 'tools' }, find, el('span', { class: 'spacer' }),
      el('label', { class: 'chk' }, el('input', { type: 'checkbox', onchange: (e) => pre.classList.toggle('wrap', e.target.checked) }), 'wrap'),
      el('button', { class: 'ghost small', text: 'Copy', onclick: () => copy(text) })),
    pre,
  );
}

// Mark every match of `needle` in `pre`, built from text nodes only.
function highlight(pre, text, needle) {
  if (!needle) {
    pre.textContent = text;
    return;
  }
  const lower = text.toLowerCase();
  const n = needle.toLowerCase();
  const parts = [];
  let at = 0;
  for (let i = lower.indexOf(n); i >= 0; i = lower.indexOf(n, i + n.length)) {
    parts.push(text.slice(at, i), el('mark', { text: text.slice(i, i + n.length) }));
    at = i + n.length;
  }
  parts.push(text.slice(at));
  pre.replaceChildren(...parts);
  pre.querySelector('mark')?.scrollIntoView({ block: 'center' });
}

function eventsPane(body, t) {
  if (!t.rows.length) {
    body.replaceChildren(el('div', { class: 'loading', text: 'No events for this object.' }));
    return;
  }
  const table = el('table', {},
    el('thead', {}, el('tr', {}, ...t.columns.map((c) => el('th', { text: c.name })))),
    el('tbody', {}, ...t.rows.map((r) => el('tr', { class: r.cells.includes('Warning') ? 'warn' : '' },
      ...r.cells.map((v, i) => el('td', { class: t.columns[i].name === 'MESSAGE' ? 'wrap' : '', text: v }))))));
  body.replaceChildren(el('div', { class: 'tablewrap' }, table));
}

// ---------- logs ----------

function stopLogs() {
  if (state.logs && state.logs.source) state.logs.source.close();
  state.logs = null;
}

async function logsPane(body, d) {
  let containers = [];
  if (d.kind === 'Pod') {
    try {
      const pod = await api('/api/object', { res: d.res, ns: d.ns, name: d.name, view: 'json', quiet: true });
      containers = [...(pod.spec?.initContainers || []), ...(pod.spec?.containers || [])].map((c) => c.name);
    } catch { /* fall back to the default container */ }
  }
  if (state.drawer !== d) return;
  const opts = d.logOpts || (d.logOpts = { container: '', all: false, previous: false, since: '', ts: false, follow: true, wrap: false, grep: '' });
  const pre = el('pre', { class: `text ${opts.wrap ? 'wrap' : ''}` });
  const status = el('span', { class: 'muted small' });
  const restart = () => { stopLogs(); logsPane(body, d); };
  const check = (key, label, again) => el('label', { class: 'chk' },
    el('input', { type: 'checkbox', checked: opts[key], onchange: (e) => { opts[key] = e.target.checked; again ? restart() : render(); } }), label);
  const sel = containers.length > 1 ? el('select', { onchange: (e) => { opts.container = e.target.value; restart(); } },
    el('option', { value: '', text: 'default container' }),
    ...containers.map((c) => el('option', { value: c, text: c, selected: c === opts.container }))) : null;
  const since = el('select', { onchange: (e) => { opts.since = e.target.value; restart(); } },
    ...[['', 'last 500 lines'], ['300', '5 minutes'], ['3600', '1 hour'], ['86400', '24 hours']].map(([v, l]) =>
      el('option', { value: v, text: l, selected: v === opts.since })));
  const grep = el('input', { type: 'search', placeholder: 'Filter lines', value: opts.grep });
  grep.addEventListener('input', () => { opts.grep = grep.value; render(); });
  const logs = { lines: [], ended: false, source: null };
  state.logs = logs;

  function shown(line) {
    if (opts.ts) return line;
    const sp = line.indexOf(' ');
    return sp > 0 && /^\d{4}-\d\d-\d\dT/.test(line) ? line.slice(sp + 1) : line;
  }
  function render() {
    const g = opts.grep.toLowerCase();
    const lines = logs.lines.map(shown).filter((l) => !g || l.toLowerCase().includes(g));
    pre.textContent = lines.join('\n');
    pre.classList.toggle('wrap', opts.wrap);
    if (opts.follow) pre.scrollTop = pre.scrollHeight;
    status.textContent = `${logs.lines.length} lines${logs.ended ? ' · ended' : ' · streaming'}`;
  }

  body.replaceChildren(
    el('div', { class: 'tools' }, sel, since, grep,
      check('all', 'all containers', true), check('previous', 'previous', true),
      check('ts', 'timestamps'), check('wrap', 'wrap'), check('follow', 'follow'),
      el('span', { class: 'spacer' }), status,
      el('button', { class: 'ghost small', text: 'Copy', onclick: () => copy(logs.lines.map(shown).join('\n')) })),
    pre,
  );

  const src = new EventSource(`/api/logs?${qs({
    res: d.res, ns: d.ns, name: d.name, container: opts.container, all: opts.all, previous: opts.previous, since: opts.since,
  })}`);
  logs.source = src;
  let pending = false;
  src.addEventListener('lines', (e) => {
    mergeLogLines(logs.lines, JSON.parse(e.data));
    if (logs.lines.length > MAX_LOG_LINES) logs.lines.splice(0, logs.lines.length - MAX_LOG_LINES);
    if (!pending) {
      pending = true;
      requestAnimationFrame(() => { pending = false; render(); });
    }
  });
  const finish = (msg) => {
    src.close();
    logs.ended = true;
    if (msg) logs.lines.push(`-- ${msg} --`);
    render();
  };
  src.addEventListener('end', () => finish(''));
  src.addEventListener('failed', (e) => finish(e.data));
  // A dropped connection would make EventSource retry forever; stop instead.
  src.onerror = () => { if (!logs.ended) finish('stream closed'); };
  render();
}

// ---------- explain (ctrl-k) ----------

async function explain() {
  const v = state.view;
  const d = state.drawer;
  let params;
  if (d && d.tab !== 'events') {
    params = { what: d.tab, res: d.res, ns: d.ns, name: d.name, ...(d.tab === 'logs' && d.logOpts ? d.logOpts : {}) };
    delete params.ts; delete params.follow; delete params.wrap; delete params.grep;
  } else if (d) {
    params = { what: 'events', ns: d.ns, kind: d.kind, name: d.name };
  } else if (v.type === 'res') {
    const r = selectedRow();
    params = { what: 'list', res: v.res, ns: nsParam(), name: r ? r.name : '' };
    if (r && r.namespace) params.ns = r.namespace;
  } else {
    params = { what: v.tool, ns: nsParam(), warnings: state.extra.warnings };
  }
  try {
    const out = await api('/api/explain', params);
    const body = el('div', {}, ...out.items.map((i) => (i.cmd
      ? el('div', { class: 'cmd' }, el('code', { text: i.cmd }), el('button', { class: 'ghost small', text: 'Copy', onclick: () => copy(i.cmd) }))
      : el('p', { class: 'muted', text: i.note }))));
    modal(`How: ${out.title}`, body);
  } catch (e) {
    toast(e.message, 'error');
  }
}

// ---------- help ----------

function help() {
  const keys = [
    ['/', 'filter rows (start with ! to exclude)'],
    ['j / k, ↓ / ↑', 'move the selection'],
    ['enter', 'open the selected row'],
    ['esc', 'close the panel or dialog, clear the filter'],
    ['r', 'refresh'],
    ['w', 'wide: every column the API server offers'],
    ['ctrl-k', 'how this view gets its data: the kubectl command'],
    ['g then p / d / s / e', 'go to pods / deployments / services / events'],
    ['?', 'this help'],
  ];
  const body = el('div', { class: 'help' },
    el('p', { text: 'The web UI talks to the same API as the terminal UI, through a server on 127.0.0.1 that only answers requests carrying its token.' }),
    el('h4', { text: 'Keys' }),
    el('dl', { class: 'keys' }, ...keys.flatMap(([k, d]) => [el('dt', { text: k }), el('dd', { text: d })])),
    el('h4', { text: 'Views' }),
    el('dl', { class: 'keys' },
      el('dt', { text: 'Resources' }), el('dd', { text: 'any kind the cluster serves, CRDs included; click a row for YAML, describe, events and logs' }),
      el('dt', { text: 'Actions' }), el('dd', { text: 'restart, scale and delete in the panel (hidden in read-only mode)' }),
      el('dt', { text: 'Events' }), el('dd', { text: 'newest first; Warnings shows warnings only' }),
      el('dt', { text: 'Doctor' }), el('dd', { text: 'health scan with a grade; click a finding to open its object' }),
      el('dt', { text: 'Cost' }), el('dd', { text: 'monthly estimate per workload or namespace' }),
      el('dt', { text: 'History' }), el('dd', { text: 'what podlight read, wrote and ran, from the TUI and the web' })),
  );
  modal('Help', body);
}

// ---------- events ----------

function bindUI() {
  $('resFilter').addEventListener('input', renderSide);
  $('resFilter').addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
      const first = document.querySelector('.side li');
      if (first) first.click();
    }
  });
  $('filter').addEventListener('input', renderTable);
  $('wide').addEventListener('change', renderTable);
  $('refresh').addEventListener('click', () => load(false));
  $('explainBtn').addEventListener('click', explain);
  $('helpBtn').addEventListener('click', help);
  $('dclose').addEventListener('click', closeDetail);
  $('ns').addEventListener('change', (e) => {
    state.ns = e.target.value;
    writeHash();
    closeDetail();
    load(false);
  });
  $('ctx').addEventListener('change', async (e) => {
    const name = e.target.value;
    $('empty').textContent = `Switching to ${name}…`;
    try {
      await post('/api/context', { name });
      state.info = await api('/api/info');
      state.ns = state.info.default_namespace || 'all';
      renderHeader();
      await Promise.all([loadResources(), loadNamespaces()]);
      toast(`Context: ${name}`, 'ok');
      navigate(state.view.type === 'res' && !resource(state.view.res) ? { type: 'res', res: 'pods' } : state.view);
    } catch (err) {
      toast(err.message, 'error');
      e.target.value = state.info.context;
    }
  });
  window.addEventListener('hashchange', () => {
    const h = parseHash();
    if (h.ns && h.ns !== state.ns) {
      state.ns = h.ns;
      $('ns').value = h.ns;
    }
    if (h.view) navigate(h.view);
  });
  let goPrefix = false;
  document.addEventListener('keydown', (e) => {
    if ((e.ctrlKey || e.metaKey) && e.key === 'k') {
      e.preventDefault();
      explain();
      return;
    }
    if ($('modal').open) return;
    const typing = /INPUT|SELECT|TEXTAREA/.test(document.activeElement.tagName);
    if (e.key === 'Escape') {
      if (typing) {
        document.activeElement.blur();
        if (document.activeElement === $('filter') || $('filter').value) { $('filter').value = ''; renderTable(); }
      } else if (state.drawer) closeDetail();
      else if ($('filter').value) { $('filter').value = ''; renderTable(); }
      return;
    }
    if (typing || e.ctrlKey || e.metaKey || e.altKey) return;
    if (goPrefix) {
      goPrefix = false;
      const to = { p: 'pods', d: 'deployments.apps', s: 'services', n: 'nodes' }[e.key];
      if (to) navigate({ type: 'res', res: to });
      else if (e.key === 'e') navigate({ type: 'tool', tool: 'events' });
      return;
    }
    switch (e.key) {
      case '/': e.preventDefault(); $('filter').focus(); break;
      case '?': help(); break;
      case 'r': load(false); break;
      case 'w': $('wide').checked = !$('wide').checked; renderTable(); break;
      case 'j': case 'ArrowDown': e.preventDefault(); moveSelection(1); break;
      case 'k': case 'ArrowUp': e.preventDefault(); moveSelection(-1); break;
      case 'Enter': { const r = selectedRow(); if (r) openRow(r); break; }
      case 'g': goPrefix = true; break;
      default:
    }
  });
  state.timer = setInterval(() => {
    const v = state.view;
    const cheap = v && (v.type === 'res' || v.tool === 'events' || v.tool === 'history');
    if ($('auto').checked && cheap && !document.hidden) load(true);
  }, REFRESH_MS);
}

boot();

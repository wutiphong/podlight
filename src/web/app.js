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
  ['overview', 'Overview'],
  ['pulses', 'Pulses'],
  ['xray', 'Xray'],
  ['gitops', 'GitOps'],
  ['timeline', 'Timeline'],
  ['events', 'Events'],
  ['doctor', 'Doctor'],
  ['cost', 'Cost'],
  ['deprecations', 'Deprecated APIs'],
  ['rightsize', 'Right-size'],
  ['history', 'History'],
  ['forwards', 'Port-forwards'],
  ['helm', 'Helm releases'],
  ['helmrepos', 'Helm repositories'],
  ['metrics', 'Cluster metrics'],
  ['whocan', 'Who can'],
  ['local', 'Manifests'],
  ['config', 'Config'],
];
// Other words that find a tool in Find a resource.
const TOOL_WORDS = { config: 'theme themes skin aliases hotkeys plugins columns' };
const RBAC_TABS = { Role: 'Rules', ClusterRole: 'Rules', RoleBinding: 'Subjects', ClusterRoleBinding: 'Subjects', ServiceAccount: 'Policies' };
const PROM_KINDS = ['Pod', 'Deployment', 'StatefulSet', 'DaemonSet', 'ReplicaSet', 'Job', 'Namespace', 'Node'];
const PROM_RANGES = ['30m', '1h', '6h', '1d', '7d'];
const PULSE_HISTORY = 120; // samples kept for the trend lines (10 minutes at 5s)
const RESTARTABLE = ['Deployment', 'StatefulSet', 'DaemonSet'];
const SCALABLE = ['Deployment', 'StatefulSet', 'ReplicaSet', 'ReplicationController'];
const DATA_KINDS = ['ConfigMap', 'Secret']; // the Data tab
const EDITABLE = ['Pod', 'Deployment', 'StatefulSet', 'DaemonSet', 'ReplicaSet', 'CronJob']; // images and resources
const REVISION_KINDS = ['Deployment', 'StatefulSet', 'DaemonSet']; // the Revisions tab
const WHY_KINDS = ['Pod', 'Deployment', 'StatefulSet', 'DaemonSet', 'ReplicaSet', 'Job']; // the Why tab
const GITOPS = { Application: 'argoproj.io', Kustomization: 'kustomize.toolkit.fluxcd.io', HelmRelease: 'helm.toolkit.fluxcd.io' };
const gitopsKind = (res) => GITOPS[res.kind] === res.group;
const whyKind = (res) => (WHY_KINDS.includes(res.kind) && ['', 'apps', 'batch'].includes(res.group)) || gitopsKind(res)
  || (res.group === 'gateway.networking.k8s.io' && /^(Gateway|(HTTP|GRPC|TLS|TCP|UDP)Route)$/.test(res.kind))
  || (res.group === 'networking.k8s.io' && res.kind === 'Ingress')
  || (res.group === 'autoscaling' && res.kind === 'HorizontalPodAutoscaler') || (res.group === 'keda.sh' && res.kind === 'ScaledObject');
const WITH_LOGS = ['Pod', 'Deployment', 'StatefulSet', 'DaemonSet', 'ReplicaSet', 'Job', 'Service', 'ReplicationController'];
const BAD = /CrashLoopBackOff|Error|Failed|ImagePull|ErrImage|OOMKilled|Evicted|NotReady|Unknown|Terminating|ContainerCannotRun|Pending|Lost/;
const MAX_LOG_LINES = 20000;
const REFRESH_MS = 5000;

const state = {
  info: null,
  resources: [],
  ns: 'all',
  view: null, // {type: 'res', res} | {type: 'tool', tool}
  live: null, // the list's watch stream: {src, mode: 'live' | 'reconnecting'}
  table: null,
  sort: null, // {col, dir}
  selected: null, // row key
  drawer: null, // {res, ns, name, tab, ...}
  extra: {}, // per-tool options: events.warnings, doctor.weight, cost.byNs, history.kind
  timer: null,
  seq: 0, // the newest load; older answers are dropped
  inflight: false,
  logs: null, // {source, lines, ended}
  term: null, // {ws, xterm, observer}
  pulses: [], // pulses samples, oldest first
  chartTimer: null, // refreshes the drawer's Metrics tab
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

// A request's URL. It says which context this page shows: every tab shares the
// server's one connection, and a request is refused when another tab switched it.
function url(path, params = {}) {
  return `${path}?${qs({ ...params, ctx: state.info?.context })}`;
}

// A response's JSON; an error throws its message. `shown` is the context the
// page was on when it asked.
async function answer(r, shown) {
  const body = await r.json().catch(() => ({ error: r.statusText }));
  if (r.ok) {
    // The server answers for this page's context again (the other tab went back).
    if (shown === state.info?.context && !/^\/api\/(info|contexts?|config)\b/.test(new URL(r.url).pathname)) $('elsewhere').hidden = true;
    return body;
  }
  if (r.status === 409 && body.context) switchedElsewhere(body.context, shown);
  throw Object.assign(new Error(body.error || r.statusText), { status: r.status });
}

async function api(path, params = {}) {
  const shown = state.info?.context;
  return answer(await fetch(url(path, params), { credentials: 'same-origin' }), shown);
}

async function post(path, body, method = 'POST') {
  const shown = state.info?.context;
  const r = await fetch(url(path), {
    method,
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  });
  return answer(r, shown);
}

// Another tab moved the server to context `now`: say so until this page
// follows. What is open here (an edit, say) stays, and nothing it sends runs.
function switchedElsewhere(now, shown) {
  // While this page switches itself, or an answer from before it did.
  if (state.switching || shown !== state.info?.context) return;
  $('elsewhere').replaceChildren(
    el('span', { text: `Podlight's web UI is on context ${now} now: another tab switched it. This tab still shows ${shown}, and cannot refresh or change anything.` }),
    el('button', { class: 'small', text: `Show ${now}`, onclick: () => showContext().catch((e) => toast(e.message, 'error')) }));
  $('elsewhere').hidden = false;
}

// Draw the page for the context the server is on.
async function showContext() {
  state.info = await api('/api/info');
  state.ns = state.info.default_namespace || 'all';
  $('elsewhere').hidden = true;
  renderHeader();
  await Promise.all([loadResources(), loadNamespaces()]);
  toast(`Context: ${state.info.context}`, 'ok');
  navigate(state.view.type === 'res' && !resource(state.view.res) ? { type: 'res', res: 'pods' } : state.view);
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

// One namespace to create things in: the current one, the first of a set, or ''.
function oneNs() {
  return nsParam().split(',')[0].trim();
}

const MAX_NAMESPACES = 20;
// Pages that take one namespace or all, not several (as in the terminal UI).
const ONE_NS_TOOLS = ['events', 'doctor', 'cost', 'overview', 'pulses', 'xray', 'timeline', 'helm', 'whocan', 'deprecations', 'rightsize'];

// Several namespaces as typed (`a, b ,a`) made plain (`a,b`); throws on a bad one.
function nsSet(text) {
  const set = [];
  for (const n of text.split(',').map((x) => x.trim()).filter(Boolean)) if (!set.includes(n)) set.push(n);
  if (!set.length) throw new Error('no namespace given');
  if (set.length > MAX_NAMESPACES) throw new Error(`${set.length} namespaces; at most ${MAX_NAMESPACES} at once (or all of them)`);
  const bad = set.find((n) => n.startsWith('-') || /[/\s?#]/.test(n));
  if (bad) throw new Error(`"${bad}" is not a namespace`);
  return set.join(',');
}

// Show state.ns in the namespace box, adding it (a set, or one not listed) when missing.
function showNs() {
  const sel = $('ns');
  if (![...sel.options].some((o) => o.value === state.ns)) {
    sel.insertBefore(el('option', { value: state.ns, text: state.ns }), sel.options[1] || null);
  }
  sel.value = state.ns;
}

// The namespace box's "several…": a comma-separated set, listed together.
function severalNsDialog() {
  const input = el('input', { type: 'text', value: state.ns.includes(',') ? state.ns : '', placeholder: 'shop, shop-db' });
  const go = () => {
    let set;
    try { set = nsSet(input.value); } catch (e) { toast(e.message, 'error'); return false; }
    state.ns = set;
    showNs();
    state.pulses = [];
    writeHash();
    closeDetail();
    load(false);
  };
  input.addEventListener('keydown', (e) => { if (e.key === 'Enter' && go() !== false) $('modal').close(); });
  modal('Several namespaces', el('div', {},
    el('p', { class: 'muted', text: `Namespaces separated by commas (at most ${MAX_NAMESPACES}): lists show their objects together, with a NAMESPACE column. Events, Doctor, Cost, Overview, Pulses, Helm and Who can take one namespace or all.` }),
    input), [{ label: 'Cancel' }, { label: 'List them', primary: true, run: go }]);
  $('modal').addEventListener('close', showNs, { once: true });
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

// A Kubernetes quantity ("250m", "1.5", "64Mi", "1.2Gi", "1G") as one number
// (cores or bytes), or null: for sorting CPU/MEM columns and the resources form.
const QTY_UNITS = { '': 1, m: 1e-3, k: 1e3, M: 1e6, G: 1e9, T: 1e12, P: 1e15, E: 1e18,
  Ki: 2 ** 10, Mi: 2 ** 20, Gi: 2 ** 30, Ti: 2 ** 40, Pi: 2 ** 50, Ei: 2 ** 60 };
function quantity(s) {
  const m = /^(\d+\.?\d*|\.\d+)([A-Za-z]*)$/.exec(String(s ?? '').trim());
  return m && m[2] in QTY_UNITS ? parseFloat(m[1]) * QTY_UNITS[m[2]] : null;
}

// Compare two cells read as `how` ('age', 'qty' or 'text'), chosen for the
// whole column; without one, as the pair allows.
function compare(a, b, how) {
  if (how === 'age' || (!how && ageSecs(a) !== null && ageSecs(b) !== null)) return ageSecs(a) - ageSecs(b);
  if (how === 'qty' || (!how && quantity(a) !== null && quantity(b) !== null)) return quantity(a) - quantity(b);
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
      onclick: async (e) => {
        // One run at a time: a slow action (helm install) must not start twice.
        const btn = e.currentTarget;
        btn.disabled = true;
        try {
          if (b.run && (await b.run()) === false) return;
        } finally {
          btn.disabled = false;
        }
        close();
      },
    }));
  }
  d.append(el('div', { class: 'dlg' }, el('h3', { text: title }), el('div', { class: 'body' }, body), foot));
  // A dialog opened from another one's button replaces it in place.
  if (!d.open) d.showModal();
  const first = d.querySelector('input, .foot button:last-child');
  if (first) first.focus();
}

function confirmAction(message, label, run, note = null) {
  modal('Confirm', el('div', {}, el('p', { text: message }), note), [
    { label: 'Cancel' },
    { label, class: 'danger', run },
  ]);
}

// ---------- kubeconfig contexts ----------

// Rename, delete, set kubectl's default and add contexts. These edit the
// kubeconfig files (a backup is kept); read-only mode only lists them.
async function manageContexts() {
  let out;
  try {
    out = await api('/api/contexts');
  } catch (e) {
    toast(e.message, 'error');
    return;
  }
  const ro = out.readonly;
  const seen = (c) => ({ name: c.name, cluster: c.cluster, user: c.user, file: c.file });
  const back = () => { manageContexts(); return false; };
  // After a change: the server's message, the header's dropdown, this list again.
  const done = async (r) => {
    toast(r.message, 'ok');
    try {
      const info = await api('/api/info');
      if (info.context === state.info.context) {
        state.info = info;
        $('elsewhere').hidden = true;
        renderHeader();
      } else {
        // The server is on another context (this page's own renamed, or
        // another tab switched): draw the page for it, not just its header,
        // or rows read from the old cluster would be acted on in the new one.
        await showContext();
      }
    } catch (e) {
      toast(e.message, 'error');
    }
    return back();
  };
  const run = (path, body) => async () => {
    try {
      return await done(await post(path, body));
    } catch (e) {
      toast(e.message, 'error');
      return back();
    }
  };
  const rename = (c) => {
    const input = el('input', { type: 'text', value: c.name, 'aria-label': 'New name' });
    modal(`Rename context ${c.name}`, el('div', {}, el('p', { class: 'muted', text: `In ${c.file_short}` }), input), [
      { label: 'Cancel', run: back },
      { label: 'Rename', primary: true, run: () => run('/api/contexts/rename', { ...seen(c), to: input.value.trim() })() },
    ]);
  };
  const del = async (c) => {
    let plan;
    try {
      plan = await post('/api/contexts/delete', { ...seen(c), plan: true });
    } catch (e) {
      toast(e.message, 'error');
      return;
    }
    modal('Delete context', el('p', { text: plan.message }), [
      { label: 'Cancel', run: back },
      { label: 'Delete', class: 'danger', run: run('/api/contexts/delete', seen(c)) },
    ]);
  };
  const add = () => {
    const text = el('textarea', { class: 'mono', rows: '16', spellcheck: 'false', placeholder: 'apiVersion: v1\nkind: Config\nclusters: …\nusers: …\ncontexts: …' });
    modal('Add contexts from a kubeconfig', el('div', {},
      el('p', { class: 'muted', text: `Paste a kubeconfig: its contexts, clusters and users are copied into ${out.main_file}. A name already there with other content gets -2; file paths must be absolute.` }),
      text), [
      { label: 'Cancel', run: back },
      { label: 'Add…', primary: true, run: async () => {
        let plan;
        try {
          plan = await post('/api/contexts/add', { text: text.value, plan: true });
        } catch (e) {
          toast(e.message, 'error');
          return false;
        }
        if (!plan.count) { toast(plan.message, 'info'); return false; }
        const pasted = text.value;
        modal('Add contexts', el('p', { text: plan.message }), [
          { label: 'Cancel', run: back },
          { label: 'Add', primary: true, run: run('/api/contexts/add', { text: pasted }) },
        ]);
        return false;
      } },
    ]);
  };
  const how = async () => {
    try {
      const ex = await api('/api/explain', { what: 'contexts' });
      modal(`How: ${ex.title}`, el('div', {}, ...ex.items.map((i) => (i.cmd
        ? el('div', { class: 'cmd' }, el('code', { text: i.cmd }), el('button', { class: 'ghost small', text: 'Copy', onclick: () => copy(i.cmd) }))
        : el('p', { class: 'muted', text: i.note })))), [{ label: 'Back', run: back }]);
    } catch (e) {
      toast(e.message, 'error');
    }
    return false;
  };
  const head = ['NAME', 'CLUSTER', 'USER', 'NAMESPACE', 'DEFAULT', ...(out.several_files ? ['FILE'] : []), ...(ro ? [] : [''])];
  // `current` is the server's context: another tab may have switched it since
  // this page was drawn, so the page's own is the one it shows.
  const here = (c) => c.name === state.info.context;
  const server = out.contexts.find((c) => c.current);
  if (server && !here(server)) switchedElsewhere(server.name, state.info.context);
  const mark = (c) => {
    if (here(c)) return el('span', { class: 'badge ok', text: 'this page', title: 'The context this page shows' });
    if (c.current) return el('span', { class: 'badge', text: 'another tab', title: "Another tab switched podlight's web UI to this context" });
    return null;
  };
  const rows = out.contexts.map((c) => el('tr', {},
    el('td', {}, el('b', { text: c.name }), mark(c)),
    el('td', { text: c.cluster }),
    el('td', { text: c.user }),
    el('td', { text: c.namespace }),
    el('td', {}, c.default ? el('span', { class: 'badge', text: 'kubectl', title: "kubectl's current-context" }) : null),
    ...(out.several_files ? [el('td', { class: 'muted', text: c.file_short })] : []),
    ...(ro ? [] : [el('td', { class: 'ctxbtns' },
      el('button', { class: 'ghost small', text: 'Rename', onclick: () => rename(c) }),
      c.current || here(c) ? null : el('button', { class: 'ghost small', text: 'Delete', onclick: () => del(c) }),
      c.default ? null : el('button', { class: 'ghost small', text: 'Set as default', title: 'kubectl config use-context', onclick: () => run('/api/contexts/default', seen(c))() }))]),
  ));
  modal('Contexts', el('div', {},
    el('p', { class: 'muted', text: ro
      ? 'Read-only mode: the page lists the contexts but does not change the kubeconfig (the terminal UI\'s :ctx can).'
      : `From your kubeconfig${out.several_files ? ' files' : ` (${out.main_file})`}. Changes keep a backup of the file as it was (FILE.podlight-backup).` }),
    el('div', { class: 'tablewrap' }, el('table', { class: 'ctxtable' },
      el('thead', {}, el('tr', {}, ...head.map((h) => el('th', { text: h })))),
      el('tbody', {}, ...rows)))), [
    { label: 'How', run: how },
    ...(ro ? [] : [{ label: 'Add from kubeconfig…', run: () => { add(); return false; } }]),
    { label: 'Close' },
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
  await Promise.all([loadResources(), loadNamespaces(), loadConfig()]);
  bindUI();
  navigate(fromHash.view || { type: 'tool', tool: 'overview' }, false);
}

function renderHeader() {
  const i = state.info;
  const ctx = $('ctx');
  ctx.replaceChildren(...i.contexts.map((c) => el('option', { value: c, text: c, selected: c === i.context })));
  $('ro').hidden = !i.readonly;
  $('cluster').textContent = `${i.cluster} · ${i.server_version} · podlight ${i.version}`;
  if (i.update) {
    $('cluster').append(' ', el('a', { href: i.update.url, target: '_blank', rel: 'noopener', class: 'update', text: `⬆ ${i.update.version}`, title: `A newer podlight is out: ${i.update.hint}. Click for its release notes.` }));
  } else if (!state.updateAsked) {
    // The server's update check may still be waiting on GitHub (up to 5 s): ask once more.
    state.updateAsked = true;
    setTimeout(async () => {
      try {
        const again = await api('/api/info');
        if (again.update) { state.info.update = again.update; renderHeader(); }
      } catch { /* the header stays as it is */ }
    }, 8000);
  }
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
    el('option', { value: '__several', text: 'several…' }),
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
  $('tools').replaceChildren(...TOOLS.filter(([t, l]) => !q || `${l} ${TOOL_WORDS[t] || ''}`.toLowerCase().includes(q)).map(([t, l]) =>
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
  if (!state.view || state.view.type !== view.type || state.view.tool !== view.tool) state.pulses = [];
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

// The refresh button (r) scans anew; opening a view reuses a recent report.
let freshLoad = false;
const fresh = () => { const f = freshLoad; freshLoad = false; return f; };

async function load(quiet) {
  // Taken first, so a refresh never carries over to a later load of another view.
  const freshNow = fresh();
  const v = state.view;
  if (!v || (quiet && state.inflight)) return;
  // A new list (another view, namespace, or r) replaces the watch of the last one.
  if (!quiet) {
    stopLive();
    state.resumeLive = false;
  }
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
    if (v.type === 'tool' && ONE_NS_TOOLS.includes(v.tool) && state.ns.includes(',')) {
      table = null;
      summary.push(el('div', { class: 'note', text: `One namespace or all here, not several (${state.ns}): pick one in Namespace.` }));
    } else if (v.type === 'res') {
      table = await api('/api/list', { res: v.res, ns: nsParam(), quiet });
      if (!quiet && table.failed && table.failed.length) toast(`Left out ${table.failed.join('; ')}`, 'error');
      // A hidden tab starts it when shown again.
      if (!quiet && current()) {
        if (document.hidden) state.resumeLive = true;
        else startLive(v);
      }
    } else if (v.tool === 'events') {
      table = await api('/api/events', { ns: nsParam(), warnings: state.extra.warnings, quiet });
    } else if (v.tool === 'history') {
      const out = await api('/api/history', { kind: state.extra.kind });
      table = out.table;
      summary.push(el('div', { class: 'note', text: out.file ? `Kept in ${out.file}` : 'Not written to a file (PODLIGHT_HISTORY=off)' }));
    } else if (v.tool === 'doctor') {
      const out = await api('/api/doctor', { ns: nsParam(), weight: state.extra.weight, fresh: freshNow });
      table = out.table;
      summary.push(...doctorSummary(out.report));
    } else if (v.tool === 'cost') {
      const out = await api('/api/cost', { ns: nsParam(), by_namespace: state.extra.byNs, fresh: freshNow });
      table = out.table;
      summary.push(...costSummary(out));
    } else if (v.tool === 'timeline') {
      const out = await api('/api/timeline', { ns: nsParam(), window: state.extra.since || '' });
      table = timelineTable(out, state.extra.what);
      for (const n of out.notes) summary.push(el('div', { class: 'note', text: n }));
    } else if (v.tool === 'gitops') {
      const out = await api('/api/gitops', { ns: nsParam(), quiet });
      table = out.table;
      for (const f of out.failed) summary.push(el('div', { class: 'note', text: `Not listed: ${f}` }));
    } else if (v.tool === 'deprecations') {
      const out = await api('/api/deprecations', { ns: nsParam(), target: state.extra.target || '' });
      table = out.table;
      // Each row keeps its finding, to open the release or the object.
      table.rows.forEach((r, i) => { r.finding = out.report.findings[i]; });
      summary.push(el('div', { class: 'note', text: out.title }));
      for (const line of out.summary) summary.push(el('div', { class: 'note', text: line }));
    } else if (v.tool === 'rightsize') {
      const out = await api('/api/rightsize', { ns: nsParam(), window: state.extra.window || '' });
      table = out.table;
      // Each row keeps its line, for Apply….
      table.rows.forEach((r, i) => { r.line = out.report.rows[i]; });
      state.extra.rsSource = out.report.basis.source;
      summary.push(el('div', { class: 'note', text: out.title }));
      for (const line of out.summary) summary.push(el('div', { class: 'note', text: line }));
    } else if (v.tool === 'overview') {
      const out = await api('/api/overview', { ns: nsParam(), weight: state.extra.weight, fresh: freshNow });
      table = out.problems;
      summary.push(...overviewSummary(out));
    } else if (v.tool === 'pulses') {
      const out = await api('/api/pulses', { ns: nsParam(), quiet: state.pulses.length > 0 });
      state.pulses.push(out);
      if (state.pulses.length > PULSE_HISTORY) state.pulses.shift();
      table = null;
      summary.push(...pulsesSummary());
    } else if (v.tool === 'xray') {
      const out = await api('/api/xray', { ns: nsParam(), kind: state.extra.xkind || '', quiet });
      table = null;
      summary.push(...xrayPage(out));
    } else if (v.tool === 'forwards') {
      table = forwardsTable(await api('/api/forwards'));
    } else if (v.tool === 'helm') {
      table = await api('/api/helm', { ns: nsParam(), quiet });
    } else if (v.tool === 'helmrepos') {
      table = await api('/api/helm/repos');
      if (!table.rows.length) summary.push(el('div', { class: 'note', text: 'No repositories yet: Add repository… adds one (helm repo add).' }));
    } else if (v.tool === 'config') {
      table = null;
      await loadConfig();
      summary.push(configPage());
    } else if (v.tool === 'whocan') {
      const x = state.extra;
      if (!x.verb || !x.resource) {
        table = null;
        summary.push(el('div', { class: 'note', text: 'Give a verb and a resource (pods, deployments.apps, pods/log, secrets…), then Check.' }));
      } else {
        const out = await api('/api/rbac', { view: 'who-can', verb: x.verb, resource: x.resource, ns: nsParam() });
        table = out.table;
        summary.push(el('div', { class: 'note', text: `${out.title}: subjects granted it by a Role or ClusterRole binding. Click one for everything it may do.` }));
      }
    } else if (v.tool === 'local') {
      const out = await api('/api/local/dir', { path: state.extra.dir });
      state.extra.dir = out.path;
      table = out.table;
      summary.push(el('div', { class: 'note', text: `${out.path} — manifests on this machine; click a file or a kustomize directory to view, diff or apply it.` }));
      if (out.kustomize) {
        summary.push(el('div', { class: 'note' }, 'This directory is a kustomization. ',
          el('button', { class: 'small', text: 'Build, diff or apply it…', onclick: () => openLocal({ path: out.path, kustomize: true }) })));
      }
    } else if (v.tool === 'metrics') {
      const out = await api('/api/metrics', { kind: 'cluster', quiet });
      table = null;
      summary.push(...clusterCharts(out));
    }
    if (!current()) return;
    state.table = table;
    if (!quiet || summary.length) $('summary').replaceChildren(...summary);
    if (table) {
      renderTable();
    } else {
      $('grid').hidden = true;
      $('count').textContent = '';
      $('empty').textContent = '';
    }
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

// ---------- live lists ----------
// A resource list is kept live by /api/list/watch: the server watches it and
// sends the rows again when they change. When it cannot, the 5-second poll does.

function stopLive() {
  if (state.live) state.live.src.close();
  state.live = null;
  liveBadge();
}

function startLive(v) {
  stopLive();
  if (!$('auto').checked) return;
  const ns = nsParam();
  const src = new EventSource(url('/api/list/watch', { res: v.res, ns }));
  const live = { src, mode: 'live' };
  state.live = live;
  const mine = () => state.live === live && state.view === v && nsParam() === ns;
  src.addEventListener('table', (e) => {
    if (!mine()) return;
    live.mode = 'live';
    state.table = JSON.parse(e.data);
    renderTable();
    liveBadge();
  });
  src.addEventListener('reconnecting', () => {
    if (!mine()) return;
    live.mode = 'reconnecting';
    liveBadge();
  });
  const toPoll = (why) => {
    if (!mine()) return;
    stopLive();
    if (why) toast(`Not live (${why}): refreshing every 5 seconds instead`, 'error');
  };
  src.addEventListener('poll', (e) => toPoll(e.data));
  src.addEventListener('failed', (e) => toPoll(e.data));
  // Refused (it cannot be watched) or dropped: EventSource would retry forever; poll instead.
  src.onerror = () => toPoll('');
  liveBadge();
}

function liveBadge() {
  const b = $('live');
  const mode = state.live?.mode;
  b.hidden = !mode;
  b.textContent = mode === 'reconnecting' ? 'reconnecting…' : '● live';
  b.className = `live ${mode || ''}`;
  b.title = mode ? 'Kept up to date by watching the API server (kubectl get -w)' : '';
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
  if (v.type === 'res') {
    x.append(el('button', { class: 'small ghost', text: 'Columns…', title: 'Pick and order this list\'s columns (saved to the config file)', onclick: columnsDialog }));
    if (resource(v.res)?.kind === 'NetworkPolicy') {
      // Reach: may pod A reach pod B, worked out from the policies.
      const r = state.extra.reach || {};
      const from = el('input', { type: 'text', placeholder: 'pod A (ns/name or name)', value: r.from || '', class: 'short' });
      const to = el('input', { type: 'text', placeholder: 'pod B', value: r.to || '', class: 'short' });
      const port = el('input', { type: 'text', placeholder: 'port, e.g. 80, 53/udp', value: r.port || '', class: 'short' });
      const go = () => {
        state.extra.reach = { from: from.value.trim(), to: to.value.trim(), port: port.value.trim() };
        reachCheck(state.extra.reach.from, state.extra.reach.to, state.extra.reach.port);
      };
      for (const i of [from, to, port]) i.addEventListener('keydown', (e) => { if (e.key === 'Enter') go(); });
      x.append(el('span', { class: 'muted', text: 'Reach:' }), from, to, port,
        el('button', { class: 'small', text: 'Can A reach B?', title: 'Worked out from the NetworkPolicies, not tried', onclick: go }));
    }
    return;
  }
  if (v.tool === 'whocan') {
    const verb = el('input', { type: 'text', placeholder: 'verb, e.g. delete', value: state.extra.verb || '', class: 'short' });
    const resource = el('input', { type: 'text', placeholder: 'resource, e.g. pods', value: state.extra.resource || '', class: 'short' });
    const go = () => { state.extra.verb = verb.value.trim(); state.extra.resource = resource.value.trim(); load(false); };
    for (const i of [verb, resource]) i.addEventListener('keydown', (e) => { if (e.key === 'Enter') go(); });
    x.append(verb, resource, el('button', { class: 'small', text: 'Check', onclick: go }));
    return;
  }
  if (v.tool === 'deprecations') {
    const target = el('input', { type: 'text', placeholder: 'target, e.g. 1.34 (default: the next)', value: state.extra.target || '', class: 'short' });
    const go = () => { state.extra.target = target.value.trim(); load(false); };
    target.addEventListener('keydown', (e) => { if (e.key === 'Enter') go(); });
    x.append(target, el('button', { class: 'small', text: 'Check', onclick: go }));
    return;
  }
  if (v.tool === 'timeline') {
    x.append(...timelineInputs(() => load(false)));
    return;
  }
  if (v.tool === 'rightsize') {
    const win = el('input', { type: 'text', placeholder: 'window, e.g. 1d (default 7d; Prometheus)', value: state.extra.window || '', class: 'short' });
    const go = () => { state.extra.window = win.value.trim(); load(false); };
    win.addEventListener('keydown', (e) => { if (e.key === 'Enter') go(); });
    x.append(win, el('button', { class: 'small', text: 'Read', onclick: go }));
    return;
  }
  if (v.tool === 'local') {
    const path = el('input', { type: 'text', placeholder: 'directory', value: state.extra.dir || '', class: 'path' });
    path.addEventListener('keydown', (e) => { if (e.key === 'Enter') { state.extra.dir = path.value.trim(); load(false); } });
    x.append(path, el('button', { class: 'small', text: 'New from template…', onclick: newFromTemplate }));
    return;
  }
  if (v.tool === 'helm' && !state.info.readonly) {
    x.append(el('button', { class: 'small', text: 'Install chart…', onclick: () => chartSearchDialog('') }));
    return;
  }
  if (v.tool === 'helmrepos') {
    if (!state.info.readonly) x.append(el('button', { class: 'small', text: 'Add repository…', onclick: repoAddDialog }));
    x.append(el('button', { class: 'small ghost', text: 'Update indexes', onclick: () => helmAction({ verb: 'repo-update' }, 'Repository indexes updated') }));
    return;
  }
  if (v.tool === 'events') {
    x.append(seg([['', 'All'], ['true', 'Warnings']], state.extra.warnings, (val) => { state.extra.warnings = val; }));
  } else if (v.tool === 'history') {
    x.append(seg([['', 'All'], ['read', 'Reads'], ['write', 'Writes'], ['command', 'Commands']], state.extra.kind, (val) => { state.extra.kind = val; }));
  } else if (v.tool === 'doctor' || v.tool === 'overview') {
    x.append(seg([['', 'By kind'], ['objects', 'By object']], state.extra.weight, (val) => { state.extra.weight = val; }));
  } else if (v.tool === 'cost') {
    x.append(seg([['', 'Workloads'], ['true', 'Namespaces']], state.extra.byNs, (val) => { state.extra.byNs = val; }));
  } else if (v.tool === 'xray') {
    x.append(seg(XRAY_KINDS, state.extra.xkind, (val) => { state.extra.xkind = val; }));
    x.append(el('button', { class: 'small ghost', text: 'Open all', onclick: () => xrayOpenAll(true) }),
      el('button', { class: 'small ghost', text: 'Close all', onclick: () => xrayOpenAll(false) }));
  }
}

// Pick and order a list's columns, saved to the config file's columns: as
// the terminal UI's `O` does. NAMESPACE (several or all namespaces) stays first.
function columnsDialog() {
  const t = state.table;
  const v = state.view;
  if (!t || !t.all_columns || v.type !== 'res') { toast('No columns yet: wait for the list to load', 'info'); return; }
  const wide = $('wide').checked;
  // Shown columns in their order, then the rest.
  const items = t.columns.filter((c) => c.name !== 'NAMESPACE' && (t.columns_saved || wide || c.priority === 0))
    .map((c) => ({ name: c.name, on: true, wide: (t.all_columns.find((a) => a.name === c.name) || c).priority !== 0 }));
  for (const c of t.all_columns) {
    if (!items.some((i) => i.name === c.name)) items.push({ name: c.name, on: false, wide: c.priority !== 0 });
  }
  const list = el('div', { class: 'colpick' });
  const draw = () => {
    list.replaceChildren(...items.map((it, i) => el('div', { class: 'colrow' },
      el('label', { class: 'chk' }, el('input', { type: 'checkbox', checked: it.on, onchange: (e) => { it.on = e.target.checked; } }),
        it.name, it.wide ? el('span', { class: 'muted', text: ' (wide)' }) : null),
      el('button', { class: 'ghost small', text: '↑', title: 'Move up', disabled: i === 0,
        onclick: () => { [items[i - 1], items[i]] = [items[i], items[i - 1]]; draw(); } }),
      el('button', { class: 'ghost small', text: '↓', title: 'Move down', disabled: i === items.length - 1,
        onclick: () => { [items[i + 1], items[i]] = [items[i], items[i + 1]]; draw(); } }))));
  };
  draw();
  const save = async (columns) => {
    try {
      const out = await post('/api/config/columns', { resource: v.res, columns }, 'PUT');
      toast(out.message, 'ok');
      load(false);
    } catch (e) {
      toast(e.message, 'error');
      return false;
    }
  };
  modal(`Columns of ${v.res}`, el('div', {},
    el('p', { class: 'muted', text: `Saved to the config file as columns: ${t.columns_key}${t.columns_saved ? '' : ' (not set yet: kubectl\'s columns)'}. Reset goes back to kubectl's columns.` }),
    list), [
    { label: 'Cancel' },
    { label: 'Reset', run: () => save(null) },
    { label: 'Save', primary: true, run: () => {
      const on = items.filter((i) => i.on).map((i) => i.name);
      if (!on.length) { toast('Keep at least one column', 'error'); return false; }
      return save(on);
    } },
  ]);
}

function rowKey(r) {
  return `${r.namespace || ''}/${r.name}`;
}

function visibleColumns(t) {
  const wide = $('wide').checked;
  return t.columns.map((c, i) => [c, i]).filter(([c]) => wide || c.priority === 0);
}

// The last filter compiled: the table is filtered on every keystroke.
let filterRe = { src: null, re: null };

// What the filter box means, as in the terminal UI: a regex, any
// case (`!` in front for rows without a match). Text that is not a valid
// regex (`web-(`, half typed) is matched as written.
function rowFilter(text) {
  const raw = text.trim();
  const neg = raw.startsWith('!');
  const src = neg ? raw.slice(1) : raw;
  if (!src) return null;
  if (filterRe.src !== src) {
    let re;
    try { re = new RegExp(src, 'i'); } catch { re = new RegExp(src.replace(/[.*+?^${}()|[\]\\/]/g, '\\$&'), 'i'); }
    filterRe = { src, re };
  }
  const re = filterRe.re;
  return { neg, hit: (s) => re.test(s) };
}

function visibleRows(t) {
  const filter = rowFilter($('filter').value);
  let rows = t.rows;
  if (filter) {
    rows = rows.filter((r) => {
      const hit = r.cells.some(filter.hit) || filter.hit(r.name);
      return filter.neg ? !hit : hit;
    });
  }
  if (state.sort) {
    const { col, dir } = state.sort;
    // Cells with no figure (n/a, <none>, empty) go last in either direction.
    const blank = (v) => v === '' || v === 'n/a' || v === '<none>' || v === '<unknown>' || v === '<invalid>';
    // One way of reading the whole column, as in the terminal UI, so mixed
    // cells (1.9, 1.10, 1.9.1) still have one order.
    const full = rows.map((r) => r.cells[col] ?? '').filter((v) => !blank(v));
    const how = full.every((v) => ageSecs(v) !== null) ? 'age'
      : full.every((v) => quantity(v) !== null) ? 'qty' : 'text';
    rows = [...rows].sort((a, b) => {
      const x = a.cells[col] ?? '';
      const y = b.cells[col] ?? '';
      if (blank(x) || blank(y)) return blank(x) - blank(y);
      return dir * compare(x, y, how);
    });
  }
  return rows;
}

function rowClass(t, r) {
  const v = state.view;
  if (v.type === 'tool' && v.tool === 'forwards') return r.cells[6] && r.cells[6] !== '0' ? 'warn' : '';
  if (v.type === 'tool' && v.tool === 'timeline') return r.entry.what === 'warning' ? 'bad' : r.entry.what === 'info' ? 'muted' : '';
  if (v.type === 'tool' && v.tool === 'gitops') {
    const cell = (n) => r.cells[t.columns.findIndex((c) => c.name === n)];
    if (['Degraded', 'Missing'].includes(cell('HEALTH')) || (cell('MESSAGE') && cell('HEALTH') !== 'Progressing')) return 'bad';
    return cell('SYNC') === 'OutOfSync' || cell('HEALTH') !== 'Healthy' ? 'warn' : '';
  }
  if (v.type === 'tool' && v.tool !== 'events') return '';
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
  } else if (v.tool === 'forwards') {
    forwardDialog(r.forward);
  } else if (v.tool === 'whocan') {
    openSubject(cell('KIND'), r.name, r.namespace);
  } else if (v.tool === 'local') {
    const type = cell('OBJECTS');
    if (type === 'dir') { state.extra.dir = r.name; load(false); } else openLocal({ path: r.name, kustomize: type === 'kustomize' });
  } else if (v.tool === 'helm') {
    openHelm({ ns: r.namespace, name: r.name, revision: Number(cell('REVISION')) });
  } else if (v.tool === 'helmrepos') {
    repoDialog(r.name, cell('URL'));
  } else if (v.tool === 'timeline') {
    openEntry(r.entry);
  } else if (v.tool === 'gitops') {
    const kind = cell('KIND');
    openDetail({ res: `${kind.toLowerCase()}s.${GITOPS[kind]}`, ns: r.namespace || nsParam(), name: r.name, tab: 'why' });
  } else if (v.tool === 'rightsize') {
    if (r.line) rightsizeDialog(r.line);
  } else if (v.tool === 'deprecations') {
    const f = r.finding;
    if (f && f.source === 'helm' && f.release) openHelm({ ns: f.release[0], name: f.release[1], revision: f.revision });
    else if (f && f.source === 'applied' && resource(f.resource)) openDetail({ res: f.resource, ns: f.namespace || '', name: f.name });
  } else if (v.tool === 'doctor' || v.tool === 'overview') {
    const res = resourceOfKind(cell('KIND'));
    if (res) openDetail({ res: res.name, ns: r.namespace || '', name: r.name });
  } else if (v.tool === 'cost') {
    const kind = cell('KIND');
    const name = cell('WORKLOAD');
    const res = kind && resourceOfKind(kind);
    if (res && name) openDetail({ res: res.name, ns: cell('NAMESPACE'), name });
    else if (cell('NAMESPACE') && !kind) {
      state.ns = cell('NAMESPACE');
      showNs();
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
  const keep = state.drawer && !state.drawer.helm && state.drawer.res === d.res ? state.drawer.tab : 'yaml';
  state.drawer = { ...d, kind: res.kind, tab: d.tab || keep };
  stopTerm();
  if (state.drawer.tab === 'logs' && !WITH_LOGS.includes(res.kind)) state.drawer.tab = 'yaml';
  const tabOk = { terminal: res.kind === 'Pod' && !state.info.readonly, files: res.kind === 'Pod' && !state.info.readonly,
    data: DATA_KINDS.includes(res.kind) && res.group === '', edit: res.verbs.includes('update') && !state.info.readonly,
    metrics: res.kind === 'Pod' || res.kind === 'Node', prom: PROM_KINDS.includes(res.kind),
    rbac: !!RBAC_TABS[res.kind], vulns: EDITABLE.includes(res.kind), revisions: REVISION_KINDS.includes(res.kind), why: whyKind(res), managed: gitopsKind(res),
    network: res.kind === 'Pod' && res.group === '' };
  if (state.drawer.tab in tabOk && !tabOk[state.drawer.tab]) state.drawer.tab = 'yaml';
  $('drawer').hidden = false;
  $('dkind').textContent = `${res.kind}${d.ns ? ` · ${d.ns}` : ''}`;
  $('dname').textContent = d.name;
  renderActions(res);
  renderTabs(res);
  showTab();
}

function closeDetail() {
  stopLogs();
  stopTerm();
  state.drawer = null;
  $('drawer').hidden = true;
}

function renderActions(res) {
  const a = $('dactions');
  a.replaceChildren();
  const d = state.drawer;
  if (res.kind === 'Pod' || res.kind === 'Service') {
    a.append(el('button', { class: 'ghost small', text: 'Port-forward', onclick: () => startForwardDialog(d) }));
  }
  const plugins = pluginsFor(res).filter((p) => !(p.dangerous && state.info.readonly));
  if (plugins.length) a.append(el('button', { class: 'ghost small', text: 'Plugins…', onclick: () => pluginsDialog(res, d) }));
  const what = `${res.kind} ${d.ns ? `${d.ns}/` : ''}${d.name}`;
  if (state.info.readonly) {
    if (res.kind === 'Node') a.append(el('button', { class: 'ghost small', text: 'Drain check', onclick: () => drainDialog(d, what) }));
    return;
  }
  if (RESTARTABLE.includes(res.kind)) {
    a.append(el('button', { class: 'ghost small', text: 'Restart', onclick: () =>
      confirmVerb(d, 'restart', `Rolling restart of ${what}?`, 'Restart') }));
  }
  if (SCALABLE.includes(res.kind)) {
    a.append(el('button', { class: 'ghost small', text: 'Scale', onclick: () => scaleDialog(what) }));
  }
  if (moreActions(res).length) {
    a.append(el('button', { class: 'ghost small', text: 'More…', onclick: () => moreDialog(res, what) }));
  }
  if (res.verbs.includes('delete')) {
    a.append(el('button', { class: 'danger small', text: 'Delete', onclick: () =>
      confirmVerb(d, 'delete', `Delete ${what}?`, 'Delete', {}, () => closeDetail()) }));
  }
}

// Run an action on the drawer's object; the answer's message is toasted.
async function act(d, body) {
  try {
    const out = await post('/api/action', { res: d.res, ns: d.ns, name: d.name, ...body });
    toast(out.message || 'Done', out.warn ? 'error' : 'ok');
    load(true);
    return out;
  } catch (e) {
    toast(e.message, 'error');
    return null;
  }
}

// The kubectl command behind an action, as lines for its confirm.
async function verbCommands(d, verb) {
  try {
    const out = await api('/api/explain', { what: 'action', verb, res: d.res, ns: d.ns, name: d.name });
    return out.items.map((i) => (i.cmd ? el('code', { class: 'cmdline', text: i.cmd }) : el('p', { class: 'muted', text: i.note })));
  } catch {
    return [];
  }
}

// Who manages the object about to be changed (Argo CD or Flux) and what becomes
// of the change: filled in when the answer comes, absent when nobody does.
// Without `res`, a Helm release.
function managedNote(d, verb = '') {
  const p = el('p', { class: 'note warn', hidden: true });
  api('/api/manager', { res: d.helm ? '' : d.res, ns: d.ns, name: d.name, verb, quiet: true })
    .then((out) => { if (out.note) { p.textContent = out.note; p.hidden = false; } }).catch(() => {});
  return p;
}

// Sync, refresh, suspend and resume: the server says what it will do.
async function gitopsVerb(d, verb, label) {
  try {
    const out = await api('/api/gitops/ask', { kind: d.kind, ns: d.ns, name: d.name, verb });
    confirmVerb(d, verb, out.message, label, {}, () => showTab());
  } catch (e) {
    toast(e.message, 'error');
  }
}

// Confirm an action, showing the kubectl command that does the same, then run it.
async function confirmVerb(d, verb, message, label, body = {}, after) {
  const how = await verbCommands(d, verb);
  modal('Confirm', el('div', {}, el('p', { text: message }), managedNote(d, verb), ...(how.length ? [el('p', { class: 'muted', text: 'Same as:' }), ...how] : [])), [
    { label: 'Cancel' },
    { label, class: 'danger', run: async () => { const out = await act(d, { verb, ...body }); if (out && after) after(out); } },
  ]);
}

// The actions the More… menu offers for a kind: [verb, label, help].
function moreActions(res) {
  const k = res.kind;
  const out = [];
  if (k === 'Deployment') out.push(['rollback', 'Roll back', 'to the previous revision (rollout undo)']);
  if (k === 'ReplicaSet') out.push(['rollback', 'Roll back to this', 'give the owning Deployment this ReplicaSet\'s pod template']);
  if (EDITABLE.includes(k)) {
    out.push(['image', 'Set image…', 'change container images']);
    out.push(['resources', 'Resources…', k === 'Pod' ? 'CPU/memory requests and limits, resized in place' : 'CPU/memory requests and limits']);
  }
  if (k === 'Node') {
    out.push(['cordon', 'Cordon', 'mark unschedulable']);
    out.push(['uncordon', 'Uncordon', 'mark schedulable again']);
    out.push(['drain', 'Drain', 'cordon, then evict its pods (DaemonSet and static pods stay)']);
  }
  if (k === 'CronJob') {
    out.push(['trigger', 'Trigger now', 'create a Job from its template']);
    out.push(['suspend', 'Suspend', 'stop scheduling new runs']);
    out.push(['resume', 'Resume', 'schedule runs again']);
  }
  if (gitopsKind(res)) {
    out.push(['sync', k === 'Application' ? 'Sync' : 'Reconcile', 'apply what Git says now']);
    if (k === 'Application') out.push(['refresh', 'Refresh', 'compare with Git again']);
    out.push(['suspend', 'Suspend', 'stop applying changes in Git']);
    out.push(['resume', 'Resume', 'apply changes in Git again']);
  }
  if (k === 'ServiceAccount') out.push(['kubeconfig', 'Kubeconfig…', 'download a kubeconfig that signs in as it, with a short-lived token']);
  if (k === 'Pod' && res.verbs.includes('delete')) out.push(['kill', 'Kill', 'delete at once (grace period 0), for a pod stuck terminating']);
  if (res.verbs.includes('patch')) out.push(['finalize', 'Force finalize', 'remove the finalizers of an object stuck deleting']);
  return out;
}

function moreDialog(res, what) {
  const d = state.drawer;
  const run = (verb, label) => {
    $('modal').close();
    if (verb === 'image' || verb === 'resources') containersDialog(d, verb, what);
    else if (gitopsKind(res) && ['sync', 'refresh', 'suspend', 'resume'].includes(verb)) gitopsVerb(d, verb, label);
    else if (verb === 'kubeconfig') kubeconfigDialog(d, what);
    else if (verb === 'kill') {
      confirmVerb(d, verb, `Kill ${what}? It is deleted at once (grace period 0): its containers get no time to stop, and a StatefulSet may start a replacement while the old one still runs.`, label, {}, () => closeDetail());
    } else if (verb === 'finalize') {
      confirmVerb(d, verb, `Remove the finalizers of ${what}? Whatever they wait for (volumes, cloud resources, cleanup) is skipped. Only objects already being deleted.`, label);
    } else if (verb === 'drain') drainDialog(d, what);
    else confirmVerb(d, verb, `${label} ${what}?`, label);
  };
  modal(`Actions: ${what}`, el('div', { class: 'more' }, ...moreActions(res).map(([verb, label, help]) =>
    el('div', { class: 'moreitem' },
      el('button', { class: verb === 'drain' || verb === 'finalize' || verb === 'kill' ? 'danger small' : 'ghost small', text: label, onclick: () => run(verb, label) }),
      el('span', { class: 'muted', text: help })))));
}

// What a drain of the node would do, then (unless read-only) its confirm.
async function drainDialog(d, what) {
  const marks = { error: '✗', warn: '▲', info: '•', ok: '✓' };
  const box = el('div', {}, el('p', { class: 'muted', text: 'Checking what a drain would do…' }));
  const check = async () => {
    try {
      const out = await api('/api/drain', { name: d.name });
      const r = out.report;
      const row = (f) => el('tr', {}, el('td', { class: `whyt ${f.severity}`, text: `${marks[f.severity]} ${f.check}` }),
        el('td', { class: 'mono', text: f.object }), el('td', { text: f.text }));
      const notes = [`Stays: ${r.daemonset_pods} DaemonSet, ${r.static_pods} static.`,
        ...r.unchecked.map((u) => `Not checked: ${u}.`),
        'Room is worked out from requests, taints, node selectors and required node affinity; pod anti-affinity, topology spread and volume zones are not.'];
      box.replaceChildren(el('p', { class: `whyt ${out.severity}`, text: `${marks[out.severity]} ${out.verdict}` }),
        r.findings.length ? el('table', { class: 'rs-table' }, ...r.findings.map(row)) : '',
        ...notes.map((n) => el('p', { class: 'muted', text: n })));
    } catch (e) {
      box.replaceChildren(el('p', { class: 'err', text: `Not checked: ${e.message}` }));
    }
  };
  check();
  const buttons = [{ label: 'Cancel' }, { label: 'Check again', run: () => { check(); return false; } }];
  if (!state.info.readonly) {
    const how = await verbCommands(d, 'drain');
    buttons.push({ label: 'Drain', class: 'danger', run: async () => { await act(d, { verb: 'drain' }); } });
    modal(`Drain ${what}?`, el('div', {}, box, el('p', { class: 'muted', text: 'Same as:' }), ...how), buttons);
  } else modal(`Drain check: ${what}`, box, buttons);
}

async function scaleDialog(what) {
  const d = state.drawer;
  let current = '';
  try {
    const obj = await api('/api/object', { res: d.res, ns: d.ns, name: d.name, view: 'json', quiet: true });
    current = obj.spec?.replicas ?? '';
  } catch { /* the field is only a hint */ }
  const input = el('input', { type: 'number', min: '0', value: String(current) });
  input.addEventListener('keydown', (e) => { if (e.key === 'Enter') $('modal').querySelector('.foot button:last-child').click(); });
  const how = await verbCommands(d, 'scale');
  modal(`Scale ${what}`, el('div', {}, el('p', {}, 'Replicas: ', input), managedNote(d, 'scale'), ...how), [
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
        act(d, { verb: 'scale', replicas: n });
        return true;
      },
    },
  ]);
}

// Set image: the current images in the same form the terminal UI's prompt
// uses. Resources: a form, a row per container (resourcesDialog).
async function containersDialog(d, verb, what, prefill) {
  let out;
  try {
    out = await api('/api/containers', { verb, res: d.res, ns: d.ns, name: d.name });
  } catch (e) {
    toast(e.message, 'error');
    return;
  }
  if (verb === 'resources' && out.rows) return resourcesDialog(d, what, out, prefill);
  const input = el('textarea', { class: 'mono', rows: '4', spellcheck: 'false' });
  input.value = out.text.split(', ').join('\n');
  const how = await verbCommands(d, verb);
  modal(`Images: ${what}`, el('div', {},
    el('p', { class: 'muted', text: 'One container per line: name=image.' }), managedNote(d),
    input, ...how), [
    { label: 'Cancel' },
    {
      label: 'Apply',
      primary: true,
      run: async () => {
        const lines = input.value.split('\n').map((l) => l.trim()).filter(Boolean);
        return (await act(d, { verb, text: lines.join(', ') })) !== null;
      },
    },
  ]);
}

// CPU and memory: a card per container with a row each for CPU and memory, a
// stepper per request and limit, common values to click, "= request" for the
// limit, the value it opened with next to a changed one, and problems in place.
// `prefill`: { name, values } puts a container's suggested values in place,
// each beside the value it opened with (from the Right-size page).
function resourcesDialog(d, what, out, prefill) {
  const rows = out.rows.map((r) => ({ ...r }));
  const target = prefill && rows.find((r) => r.name === prefill.name);
  if (prefill && !target) toast(`No container ${prefill.name} in ${what}`, 'error');
  if (target) for (const [f, val] of Object.entries(prefill.values)) if (val) target[f] = val;
  const fields = [];
  let focused = null;
  const v = (x) => x.trim();
  const fieldProblem = (r, f) => {
    if (v(r[f]) && quantity(v(r[f])) === null) return 'not a quantity';
    if (f.endsWith('_lim')) {
      const req = f.replace('_lim', '_req');
      const a = quantity(v(r[req])); const b = quantity(v(r[f]));
      if (a !== null && b !== null && b < a) return `below the request ${v(r[req])}`;
    }
    return '';
  };
  const problems = () => fields.map(({ r, f, label }) => {
    const p = fieldProblem(r, f);
    return p && `${r.name}: ${label} ${v(r[f])} is ${p}`;
  }).filter(Boolean);
  const changed = () => fields.some(({ r, f, orig }) => v(r[f]) !== v(orig));
  const summary = el('div', { class: 'res-summary' });
  const cmd = el('code', { class: 'cmdline' });
  // The server's kubectl line for the kind (context and quoting included), with
  // the changed containers' values in place of its placeholders.
  let template = '';
  const command = () => {
    const changedRows = rows.filter((r) => {
      const o = out.rows.find((x) => x.name === r.name);
      return ['cpu_req', 'cpu_lim', 'mem_req', 'mem_lim'].some((f) => v(r[f]) !== v(o[f]));
    });
    if (!template || !changedRows.length) return '';
    const pair = (cpu, mem) => [cpu && `cpu=${cpu}`, mem && `memory=${mem}`].filter(Boolean).join(',');
    if (template.includes('--subresource resize')) {
      const obj = (cpu, mem) => ({ ...(cpu && { cpu }), ...(mem && { memory: mem }) });
      const containers = changedRows.map((r) => ({ name: r.name, resources: {
        requests: obj(v(r.cpu_req), v(r.mem_req)), limits: obj(v(r.cpu_lim), v(r.mem_lim)) } }));
      return template.replace(/\[\{"name":"CONTAINER".*\}\]/, JSON.stringify(containers));
    }
    return changedRows.map((r) => {
      const req = pair(v(r.cpu_req), v(r.mem_req)); const lim = pair(v(r.cpu_lim), v(r.mem_lim));
      return template.replace(/-c CONTAINER.*$/, `-c ${r.name}${req ? ` --requests=${req}` : ''}${lim ? ` --limits=${lim}` : ''}`);
    }).join('\n');
  };
  const refresh = () => {
    for (const x of fields) {
      if (x.input !== document.activeElement || x.input.value !== x.r[x.f]) x.input.value = x.r[x.f];
      const p = fieldProblem(x.r, x.f);
      const ch = v(x.r[x.f]) !== v(x.orig);
      x.box.classList.toggle('changed', ch);
      x.box.classList.toggle('bad', !!p);
      x.note.textContent = p || (ch ? `was ${v(x.orig) || 'not set'}` : '');
    }
    const p = problems();
    const n = fields.filter(({ r, f, orig }) => v(r[f]) !== v(orig)).length;
    summary.className = `res-summary ${p.length ? 'bad' : n ? 'ok' : ''}`;
    summary.textContent = p.length ? p[0] + (p.length > 1 ? ` (and ${p.length - 1} more)` : '')
      : n ? `${n} value${n > 1 ? 's' : ''} changed` : 'No changes yet';
    const c = !p.length && command();
    cmd.textContent = c || '';
    cmd.hidden = !c;
  };
  const step = (x, up) => {
    const steps = out.steps[x.kind]; const vals = steps.map(quantity); const now = quantity(v(x.r[x.f]));
    let i;
    if (now === null) i = up ? 0 : steps.length - 1;
    else if (up) { i = vals.findIndex((q) => q > now * 1.000001); if (i < 0) i = steps.length - 1; }
    else { i = vals.map((q) => q < now * 0.999999).lastIndexOf(true); if (i < 0) i = 0; }
    x.r[x.f] = steps[i];
    refresh();
  };
  // Clicking a common value sets the field that had focus (the request by default).
  const presets = (r, kind) => el('div', { class: 'res-presets' },
    el('span', { class: 'muted small', text: 'Common:' }),
    ...out.steps[kind].map((s) => el('button', {
      class: 'chip', text: s, title: 'Set the focused field (or the request) to this',
      onmousedown: (e) => e.preventDefault(),
      onclick: () => {
        const x = focused && focused.r === r && focused.kind === kind ? focused
          : fields.find((y) => y.r === r && y.f === `${kind}_req`);
        x.r[x.f] = s; refresh(); x.input.focus();
      },
    })));
  const field = (r, i, f, kind, label) => {
    const input = el('input', { type: 'text', placeholder: 'not set', spellcheck: 'false', autocomplete: 'off',
      'aria-label': `${r.name} ${label}` });
    const box = el('div', { class: 'res-step' });
    const note = el('div', { class: 'res-note' });
    const x = { r, f, kind, label, input, box, note, orig: out.rows[i][f] };
    input.oninput = () => { r[f] = input.value; refresh(); };
    input.onfocus = () => { focused = x; input.select(); };
    input.onkeydown = (e) => {
      if (e.key === 'ArrowUp' || e.key === 'ArrowDown') { e.preventDefault(); step(x, e.key === 'ArrowUp'); }
    };
    fields.push(x);
    box.append(
      el('button', { class: 'ghost', text: '−', title: 'Next smaller common value (↓)', tabindex: '-1', onclick: () => step(x, false) }),
      input,
      el('button', { class: 'ghost', text: '+', title: 'Next larger common value (↑)', tabindex: '-1', onclick: () => step(x, true) }));
    const kids = [box];
    if (f.endsWith('_lim')) {
      const req = f.replace('_lim', '_req');
      kids.push(el('button', { class: 'ghost small', text: '= request', title: 'Set the limit to the request',
        onclick: () => { r[f] = r[req]; refresh(); } }));
    }
    return el('div', { class: 'res-cell' }, el('div', { class: 'res-line' }, ...kids), note);
  };
  const cards = rows.map((r, i) => el('div', { class: 'res-card' },
    el('div', { class: 'res-name mono', text: r.name }),
    el('div', { class: 'res-grid' },
      el('div'), el('div', { class: 'res-head', text: 'Request' }), el('div', { class: 'res-head', text: 'Limit' }),
      el('div', { class: 'res-kind' }, 'CPU', el('div', { class: 'muted small', text: 'cores: 100m = 0.1' })),
      field(r, i, 'cpu_req', 'cpu', 'CPU request'), field(r, i, 'cpu_lim', 'cpu', 'CPU limit'),
      el('div'), el('div', { class: 'res-span' }, presets(r, 'cpu')),
      el('div', { class: 'res-kind' }, 'Memory', el('div', { class: 'muted small', text: 'Mi, Gi' })),
      field(r, i, 'mem_req', 'mem', 'memory request'), field(r, i, 'mem_lim', 'mem', 'memory limit'),
      el('div'), el('div', { class: 'res-span' }, presets(r, 'mem')))));
  const reset = el('button', { class: 'ghost small', text: 'Reset', title: 'Put back the values it opened with',
    onclick: () => { rows.forEach((r, i) => Object.assign(r, out.rows[i])); refresh(); } });
  refresh();
  api('/api/explain', { what: 'action', verb: 'resources', res: d.res, ns: d.ns, name: d.name })
    .then((x) => { template = (x.items.find((i) => i.cmd) || {}).cmd || ''; refresh(); }).catch(() => {});
  modal(`CPU and memory: ${what}`, el('div', { class: 'resform' },
    el('p', { class: 'muted', text: (d.res === 'pods' || what.startsWith('Pod')
      ? 'The pod is resized in place, without a restart where the runtime allows it.'
      : 'The pods are replaced with the new values, as a rolling update.')
      + ' Leave a field empty to unset it. ↑ and ↓ in a field step through the common values.' }),
    managedNote(d),
    out.whole ? el('p', { class: 'note', text: `The whole pod sets ${out.whole} (request/limit): its requests replace the sum of these, and its limits cap them all, under which each container's own limit still applies. Change it in YAML (Edit tab).` }) : null,
    ...cards,
    el('div', { class: 'res-foot' }, summary, reset),
    cmd), [
    { label: 'Cancel' },
    {
      label: 'Apply',
      primary: true,
      run: async () => {
        const p = problems();
        if (p.length) { toast(p[0], 'error'); return false; }
        if (!changed()) { toast('Nothing changed', 'ok'); return true; }
        const u = (x) => v(x) || '-';
        const text = rows.map((r) => `${r.name} cpu=${u(r.cpu_req)}/${u(r.cpu_lim)} mem=${u(r.mem_req)}/${u(r.mem_lim)}`).join('; ');
        return (await act(d, { verb: 'resources', text })) !== null;
      },
    },
  ]);
}

// A Right-size row: its usage and suggestion, and Apply… opening the
// CPU/memory form with the suggestion filled in.
function rightsizeDialog(l) {
  const res = resourceOfKind(l.kind);
  const what = `${l.kind} ${l.namespace}/${l.workload}`;
  const d = { res: res ? res.name : '', ns: l.namespace, name: l.workload };
  const cpu = (m) => (m == null ? '-' : `${Math.round(m)}m`);
  const mem = (b) => (b == null ? '-' : `${Math.round(b / 1048576)}Mi`);
  const s = l.suggestion; const c = l.current;
  const row = (label, now, used, next) => el('tr', {}, el('td', { text: label }), el('td', { text: now }), el('td', { text: used }), el('td', { text: next }));
  // `ok` only for a resource that was measured.
  const ok = (used, pod) => (pod ? 'set by the pod' : used != null && (l.state === 'change' || l.state === 'ok') ? 'ok' : '-');
  const u = l.used || {};
  const table = el('table', { class: 'rs-table' },
    el('tr', {}, el('th', { text: '' }), el('th', { text: 'Now' }), el('th', { text: 'Used' }), el('th', { text: 'Suggested' })),
    row('CPU request', cpu(c.cpu_request), `${cpu(u.cpu)} p95`, s.cpu_request != null ? cpu(s.cpu_request) : ok(u.cpu, c.pod_cpu)),
    row('Memory request', mem(c.mem_request), `${mem(u.mem)} max`, s.mem_request != null ? mem(s.mem_request) : ok(u.mem, c.pod_mem)),
    row('Memory limit', mem(c.mem_limit), '', s.mem_limit != null ? mem(s.mem_limit) : (c.mem_limit != null ? 'kept' : '-')));
  const why = { waiting: 'No suggestion before 2 minutes of metrics-server samples.', 'no-data': 'No usage was measured for it.',
    'whole-pod': 'Its pod sets CPU and memory for all its containers together: change it in YAML.',
    ok: 'Its requests are within 20% of the suggestion.' }[l.state];
  const notes = [why, ...l.notes, `Window: ${l.window}. Saving is per month for ${l.pods} pod${l.pods === 1 ? '' : 's'}.`].filter(Boolean);
  const values = { cpu_req: s.cpu_request != null ? cpu(s.cpu_request) : '',
    mem_req: s.mem_request != null ? mem(s.mem_request) : '', mem_lim: s.mem_limit != null ? mem(s.mem_limit) : '' };
  const buttons = [{ label: 'Close' }, { label: 'Open workload', run: () => { if (res) openDetail(d); } }];
  if (!state.info.readonly && res) {
    buttons.push({ label: 'Apply…', primary: true, run: async () => {
      await containersDialog(d, 'resources', what, { name: l.container, values });
      return false;
    } });
  }
  modal(`Right-size: ${what}, ${l.container}`, el('div', {}, table, ...notes.map((n) => el('p', { class: 'muted', text: n }))), buttons);
}

async function kubeconfigDialog(d, what) {
  const input = el('input', { type: 'number', min: '1', max: '8760', value: '24' });
  const how = await verbCommands(d, 'kubeconfig');
  modal(`Kubeconfig: ${what}`, el('div', {},
    el('p', {}, 'Token valid for (hours): ', input),
    el('p', { class: 'muted', text: 'The file holds a live token for this ServiceAccount: keep it like a password.' }), ...how), [
    { label: 'Cancel' },
    {
      label: 'Download',
      primary: true,
      run: async () => {
        const out = await act(d, { verb: 'kubeconfig', hours: Number(input.value) });
        if (out && out.yaml) saveFile(out.file, new Blob([out.yaml], { type: 'application/yaml' }));
        return out !== null;
      },
    },
  ]);
}

function saveFile(name, blob) {
  const url = URL.createObjectURL(blob);
  const link = el('a', { href: url, download: name });
  document.body.append(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(url), 10000);
}

function renderTabs(res) {
  const tabs = [['yaml', 'YAML'], ['describe', 'Describe'], ['events', 'Events'], ['relations', 'Relations']];
  if (WITH_LOGS.includes(res.kind)) tabs.push(['logs', 'Logs']);
  if (res.kind === 'Pod' && !state.info.readonly) tabs.push(['terminal', 'Terminal']);
  if (res.kind === 'Pod' && !state.info.readonly) tabs.push(['files', 'Files']);
  if (DATA_KINDS.includes(res.kind) && res.group === '') tabs.push(['data', 'Data']);
  if (RBAC_TABS[res.kind]) tabs.push(['rbac', RBAC_TABS[res.kind]]);
  if (EDITABLE.includes(res.kind)) tabs.push(['vulns', 'Vulns']);
  if (res.kind === 'Pod' || res.kind === 'Node') tabs.push(['metrics', 'Metrics']);
  if (PROM_KINDS.includes(res.kind)) tabs.push(['prom', 'History']);
  if (REVISION_KINDS.includes(res.kind)) tabs.push(['revisions', 'Revisions']);
  if (whyKind(res)) tabs.push(['why', 'Why']);
  if (gitopsKind(res)) tabs.push(['managed', 'Managed']);
  if (res.kind !== 'Namespace' && res.kind !== 'Event') tabs.push(['timeline', 'Timeline']);
  if (res.kind === 'Pod' && res.group === '') tabs.push(['network', 'Network']);
  if (res.verbs.includes('update') && !state.info.readonly) tabs.push(['edit', 'Edit']);
  $('dtabs').replaceChildren(...tabs.map(([t, label]) => el('button', {
    class: state.drawer.tab === t ? 'on' : '',
    text: label,
    onclick: () => {
      stopLogs();
      stopTerm();
      state.drawer.tab = t;
      renderTabs(res);
      showTab();
    },
  })));
}

// A new, empty body for the drawer's tab. Each load draws in its own, so a slow
// answer for a tab that was left cannot replace the one open now.
function newPane(loading = 'Loading…') {
  const body = el('div', { class: 'pane' }, el('div', { class: 'loading', text: loading }));
  $('dbody').replaceChildren(body);
  return body;
}

// Whether the drawer has moved on from this load: closed, another object, or
// another tab (or the same one again).
const left = (body, d) => state.drawer !== d || !body.isConnected;

async function showTab() {
  const d = state.drawer;
  const body = newPane();
  const params = { res: d.res, ns: d.ns, name: d.name };
  try {
    if (d.tab === 'yaml' || d.tab === 'describe') {
      const out = await api('/api/object', { ...params, view: d.tab });
      if (left(body, d)) return;
      textPane(body, out.text);
    } else if (d.tab === 'events') {
      const t = await api('/api/events', { ns: d.ns, kind: d.kind, name: d.name });
      if (left(body, d)) return;
      eventsPane(body, t);
    } else if (d.tab === 'logs') {
      await logsPane(body, d);
    } else if (d.tab === 'terminal') {
      await termPane(body, d);
    } else if (d.tab === 'data') {
      await dataPane(body, d, resource(d.res));
    } else if (d.tab === 'edit') {
      await editPane(body, d);
    } else if (d.tab === 'rbac') {
      await rbacPane(body, d);
    } else if (d.tab === 'vulns') {
      vulnsPane(body, d);
    } else if (d.tab === 'metrics') {
      await metricsPane(body, d);
    } else if (d.tab === 'prom') {
      await promPane(body, d);
    } else if (d.tab === 'files') {
      await filesPane(body, d);
    } else if (d.tab === 'revisions') {
      await revisionsPane(body, d, ...(d.diffOf || []));
    } else if (d.tab === 'why') {
      await whyPane(body, d);
    } else if (d.tab === 'timeline') {
      await timelinePane(body, d);
    } else if (d.tab === 'managed') {
      await managedPane(body, d);
    } else if (d.tab === 'network') {
      await networkPane(body, d);
    } else if (d.tab === 'relations') {
      const out = await api('/api/relations', params);
      if (left(body, d)) return;
      relationsPane(body, out);
    }
  } catch (e) {
    if (!left(body, d)) body.replaceChildren(el('div', { class: 'err', text: e.message }));
  }
}

// ---------- timeline ----------

// Each row keeps its entry; `what` keeps only changes or warnings.
function timelineTable(out, what) {
  out.table.rows.forEach((r, i) => { r.entry = out.entries[i]; });
  if (what) out.table.rows = out.table.rows.filter((r) => r.entry.what === what);
  return out.table;
}

function timelineInputs(go) {
  const win = el('input', { type: 'text', placeholder: 'window, e.g. 6h (default 1h)', value: state.extra.since || '', class: 'short' });
  const read = () => { state.extra.since = win.value.trim(); go(); };
  win.addEventListener('keydown', (e) => { if (e.key === 'Enter') read(); });
  const what = el('select', { onchange: (e) => { state.extra.what = e.target.value; read(); } },
    ...[['', 'everything'], ['change', 'changes'], ['warning', 'warnings']].map(([v, t]) => el('option', { value: v, text: t, selected: (state.extra.what || '') === v })));
  return [win, what, el('button', { class: 'small', text: 'Read', onclick: read })];
}

// The row's object, or its Helm release; for a row that made a revision, the diff.
function openEntry(e) {
  const [kind, ns, name] = e.object;
  if (!name) { toast('This row does not say which object it was'); return; }
  if (kind === 'HelmRelease.helm') { openHelm({ ns, name, revision: e.release }); return; }
  const res = state.resources.find((r) => r.kind === e.kind && r.group === e.group) || (e.group ? null : resourceOfKind(e.kind));
  if (res) openDetail({ res: res.name, ns, name, ...(e.revision && REVISION_KINDS.includes(kind) ? { tab: 'revisions', diffOf: e.revision } : {}) });
}

function timelineParams(d) {
  return { kind: d.kind, group: (resource(d.res) || {}).group || '', ns: d.ns, name: d.name, window: state.extra.since || '' };
}

async function timelinePane(body, d) {
  // The window stays there to be corrected when it is refused.
  const tools = el('div', { class: 'tools' }, ...timelineInputs(() => showTab()));
  body.replaceChildren(tools, el('p', { class: 'muted', text: 'Loading…' }));
  let out;
  try {
    out = await api('/api/timeline', timelineParams(d));
  } catch (e) {
    if (!left(body, d)) body.replaceChildren(tools, el('div', { class: 'err', text: e.message }));
    return;
  }
  if (left(body, d)) return;
  const rows = timelineTable(out, state.extra.what).rows.map((r) => el('tr', {
    class: r.entry.what === 'warning' ? 'bad' : r.entry.what === 'info' ? 'muted' : '', onclick: () => openEntry(r.entry),
  }, ...r.cells.map((c) => el('td', { text: c }))));
  body.replaceChildren(tools, ...out.notes.map((n) => el('p', { class: 'note', text: n })),
    rows.length ? el('div', { class: 'tablewrap' }, el('table', {},
      el('thead', {}, el('tr', {}, ...out.table.columns.map((c) => el('th', { text: c.name })))),
      el('tbody', {}, ...rows))) : el('p', { class: 'muted', text: 'Nothing in this window.' }));
}

// What an Argo CD or Flux object manages; a click opens the object.
async function managedPane(body, d) {
  const out = await api('/api/gitops/managed', { kind: d.kind, ns: d.ns, name: d.name });
  if (left(body, d)) return;
  const release = out.release && el('div', { class: 'tools' }, 'It installs the Helm release ',
    el('button', { class: 'ghost small', text: `${out.release.ns}/${out.release.name}`, onclick: () => openHelm(out.release) }));
  const rows = out.items.map((m) => {
    const res = !out.remote && state.resources.find((r) => r.kind === m.kind && r.group === m.group);
    const bad = ['Degraded', 'Missing'].includes(m.health);
    return el('tr', { class: bad ? 'bad' : '', onclick: res ? () => openDetail({ res: res.name, ns: m.namespace, name: m.name }) : false },
      ...[m.kind, m.namespace, m.name, m.sync || '-', m.health || '-', m.message].map((t) => el('td', { text: t })));
  });
  const remote = out.remote && el('p', { class: 'note warn', text: `These are in another cluster: ${out.remote}` });
  body.replaceChildren(release || '', remote || '', rows.length ? el('div', { class: 'tablewrap' }, el('table', {},
    el('thead', {}, el('tr', {}, ...['KIND', 'NAMESPACE', 'NAME', 'SYNC', 'HEALTH', 'MESSAGE'].map((t) => el('th', { text: t })))),
    el('tbody', {}, ...rows))) : el('p', { class: 'muted', text: 'It manages nothing yet.' }));
}

// Why the pod or workload is not running: each finding's title in its
// severity's color, the evidence, and the next step with the page's buttons.
async function whyPane(body, d) {
  const out = await api('/api/why', { kind: d.kind, ns: d.ns, name: d.name });
  if (left(body, d)) return;
  const marks = { error: '✗', warn: '▲', info: '•', ok: '✓' };
  let object = `${d.kind.toLowerCase()}/${d.name}`;
  const items = [];
  for (const f of out.findings) {
    if (f.object !== object) {
      object = f.object;
      items.push(el('div', { class: 'whyobj', text: `▸ ${object}` }));
    }
    items.push(el('div', { class: 'whyf' },
      el('div', { class: `whyt ${f.severity}`, text: `${marks[f.severity] || ''} ${f.title}` }),
      f.evidence.length ? el('pre', { class: 'whye', text: f.evidence.join('\n') }) : null,
      f.next ? el('div', { class: 'whyn', text: `→ ${f.next}` }) : null));
  }
  body.replaceChildren(el('div', { class: 'tools' }, el('b', { text: out.title }), el('span', { class: 'spacer' }),
    el('button', { class: 'ghost small', text: 'Check again', onclick: () => showTab() }),
    el('button', { class: 'ghost small', text: 'Copy', onclick: () => copy(out.text) })),
  el('div', { class: 'why' }, ...items));
}

// A NetworkPolicy answer (the terminal UI's text): what allows in the ok
// color, what denies in the bad one, warnings in the warn one, heads bold.
function netpolPre(text) {
  const pre = el('pre', { class: 'text netpol wrap' });
  for (const line of text.split('\n')) {
    const body = line.trimStart();
    const cls = body.startsWith('✓ ') ? 'ok' : body.startsWith('✗ ') ? 'bad' : body.startsWith('▲ ') ? 'warn'
      : line && !line.startsWith(' ') ? 'head' : '';
    pre.append(el('span', { class: cls, text: `${line}\n` }));
  }
  return pre;
}

// A pod's Network tab: the NetworkPolicies that select it, both ways.
async function networkPane(body, d) {
  const out = await api('/api/netpol', { ns: d.ns, name: d.name });
  if (left(body, d)) return;
  body.replaceChildren(el('div', { class: 'tools' }, el('b', { text: out.title }), el('span', { class: 'spacer' }),
    el('button', { class: 'ghost small', text: 'Check again', onclick: () => showTab() }),
    el('button', { class: 'ghost small', text: 'Copy', onclick: () => copy(out.text) })),
  netpolPre(out.text));
}

// The Reach form of the NetworkPolicies list: may pod A reach pod B on a port.
async function reachCheck(from, to, port) {
  const params = { ns: oneNs() || '', from, to, port };
  try {
    const out = await api('/api/reach', params);
    modal(out.title, el('div', {}, netpolPre(out.text)), [
      { label: 'kubectl…', run: () => { showExplain({ what: 'reach', ...params }); return false; } },
      { label: 'Close', primary: true },
    ]);
  } catch (e) {
    toast(e.message, 'error');
  }
}

// A unified diff: added lines in the ok color, removed in the bad one,
// headers and hunks muted.
function diffPre(text) {
  const pre = el('pre', { class: 'text diff' });
  for (const line of text.split('\n')) {
    const cls = /^(\+\+\+ |--- |@@)/.test(line) ? 'hunk' : line.startsWith('+') ? 'add' : line.startsWith('-') ? 'del' : '';
    pre.append(cls ? el('span', { class: cls, text: line }) : line, '\n');
  }
  return pre;
}

function diffTools(diff, pre) {
  return el('div', { class: 'tools' }, el('b', { text: diff.title }), el('span', { class: 'spacer' }),
    el('label', { class: 'chk' }, el('input', { type: 'checkbox', onchange: (e) => pre.classList.toggle('wrap', e.target.checked) }), 'wrap'),
    el('button', { class: 'ghost small', text: 'Copy', onclick: () => copy(diff.text) }));
}

// A workload's revisions, newest first, and a diff of two: each row's Diff
// compares it with the one before; two checked rows compare each other.
async function revisionsPane(body, d, from, to) {
  const out = await api('/api/diff', { kind: d.kind.toLowerCase(), ns: d.ns, name: d.name, from, to });
  if (left(body, d)) return;
  d.diffOpts = out.diff ? { from: out.diff.from, to: out.diff.to } : {};
  const checked = new Set();
  const compare = el('button', { class: 'ghost small', text: 'Diff the two checked', disabled: true, onclick: () => {
    const [a, b] = [...checked].sort((x, y) => x - y);
    revisionsPane(body, d, a, b).catch((e) => toast(e.message, 'error'));
  } });
  const rows = out.revisions.map((r, i) => {
    const prev = out.revisions[i + 1];
    const box = el('input', { type: 'checkbox', onchange: (e) => {
      if (e.target.checked) checked.add(r.number); else checked.delete(r.number);
      compare.disabled = checked.size !== 2;
    } });
    const btn = prev && el('button', { class: 'ghost small', text: 'Diff', onclick: () =>
      revisionsPane(body, d, prev.number, r.number).catch((e) => toast(e.message, 'error')) });
    const shown = out.diff && (r.number === out.diff.from || r.number === out.diff.to);
    return el('tr', { class: shown ? 'sel' : '' }, el('td', {}, box), el('td', { class: 'acts' }, btn),
      el('td', { text: `${r.number}${r.current ? ' (current)' : ''}` }), el('td', { text: r.age }),
      el('td', { class: 'wrap', text: r.cause }), el('td', { class: 'wrap', text: r.images }));
  });
  const table = el('div', { class: 'tablewrap revs' }, el('table', {},
    el('thead', {}, el('tr', {}, el('th'), el('th'), ...['REVISION', 'AGE', 'CHANGE-CAUSE', 'IMAGES'].map((c) => el('th', { text: c })))),
    el('tbody', {}, ...rows)));
  const parts = [el('div', { class: 'tools' }, compare), table];
  if (out.diff) {
    const pre = diffPre(out.diff.text);
    parts.push(diffTools(out.diff, pre), pre);
  } else {
    parts.push(el('div', { class: 'note', text: out.error || '' }));
  }
  body.replaceChildren(...parts);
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

// ---------- edit ----------

// The object's YAML in a text box; Save sends it back whole. The API server
// refuses it when the object changed since it was loaded (resourceVersion).
async function editPane(body, d) {
  const out = await api('/api/object', { res: d.res, ns: d.ns, name: d.name, view: 'yaml', quiet: true });
  if (left(body, d)) return;
  const area = el('textarea', { class: 'editor', spellcheck: 'false' });
  area.value = out.text;
  const original = out.text;
  const status = el('span', { class: 'muted', text: 'managedFields left out; status changes are ignored by the API server' });
  area.addEventListener('input', () => { status.textContent = area.value === original ? 'unchanged' : 'edited, not saved'; });
  const save = async () => {
    if (area.value === original) { toast('Nothing changed', 'info'); return; }
    const how = await verbCommands(d, 'apply');
    modal('Save', el('div', {}, el('p', { text: `Save your edit of ${d.kind} ${d.name}?` }), managedNote(d), ...how), [
      { label: 'Cancel' },
      {
        label: 'Save',
        class: 'danger',
        run: async () => {
          const ok = await act(d, { verb: 'apply', text: area.value });
          if (ok && !left(body, d)) showTab();
        },
      },
    ]);
  };
  body.replaceChildren(
    el('div', { class: 'tools' },
      el('button', { class: 'small', text: 'Save', onclick: save }),
      el('button', { class: 'ghost small', text: 'Reload', onclick: () => showTab() }),
      status),
    area,
  );
}

// ---------- data ----------

// "1 changed (a), 0 added, 0 removed", as the terminal UI says it.
function dataSummary(c) {
  const part = (n, v) => (v.length ? `${v.length} ${n} (${v.join(', ')})` : `0 ${n}`);
  return `${part('changed', c.changed)}, ${part('added', c.added)}, ${part('removed', c.removed)}`;
}

// A ConfigMap's or Secret's data as rows of key and value, editable unless
// read-only, immutable or not patchable; Save… sends only the changes.
async function dataPane(body, d, res) {
  const out = await api('/api/object', { res: d.res, ns: d.ns, name: d.name, view: 'data' });
  if (left(body, d)) return;
  const canEdit = !state.info.readonly && !out.immutable && res.verbs.includes('patch');
  const rows = Object.entries(out.text).map(([key, value]) => ({ key, value, old: key, gone: false }));
  const list = el('div', { class: 'datarows' });
  const status = el('span', { class: 'muted' });
  const why = state.info.readonly ? 'read-only mode' : out.immutable ? `this ${d.kind} is immutable` : !canEdit ? 'no patch permission' : '';
  const current = () => {
    // No prototype, so keys like `constructor` or `__proto__` are plain keys.
    const map = Object.create(null);
    for (const r of rows) if (!r.gone) map[r.key.trim()] = r.value;
    return map;
  };
  const changes = () => {
    const now = current();
    const c = { changed: [], added: [], removed: [] };
    for (const k of Object.keys(now).sort()) {
      if (!Object.hasOwn(out.text, k)) c.added.push(k);
      else if (out.text[k] !== now[k]) c.changed.push(k);
    }
    c.removed = Object.keys(out.text).filter((k) => !Object.hasOwn(now, k)).sort();
    return c;
  };
  const refresh = () => {
    const c = changes();
    const n = c.changed.length + c.added.length + c.removed.length;
    status.textContent = why ? `Read only: ${why}` : n ? `edited, not saved: ${dataSummary(c)}` : `${d.kind === 'Secret' ? 'values decoded; encoded again on save' : 'values are text'}`;
  };
  const sized = (area) => { area.rows = Math.min(12, Math.max(1, area.value.split('\n').length)); };
  const draw = () => {
    list.replaceChildren(
      ...rows.filter((r) => !r.gone).map((r) => {
        const key = el('input', { type: 'text', class: 'datakey', value: r.key, placeholder: 'key', readonly: !canEdit || r.old !== null,
          title: r.old !== null ? 'An existing key: delete it and add another to rename it' : 'letters, digits, -, _ and .' });
        key.addEventListener('input', () => { r.key = key.value; refresh(); });
        const val = el('textarea', { class: 'dataval', spellcheck: 'false', readonly: !canEdit });
        val.value = r.value;
        sized(val);
        val.addEventListener('input', () => { r.value = val.value; sized(val); refresh(); });
        return el('div', { class: 'datarow' }, key, val,
          canEdit ? el('button', { class: 'ghost small', text: '✕', title: `Delete ${r.key || 'this key'}`, onclick: () => { r.gone = true; draw(); refresh(); } }) : null);
      }),
      ...Object.entries(out.binary).map(([k, n]) => el('div', { class: 'datarow' },
        el('input', { type: 'text', class: 'datakey', value: k, readonly: true }),
        el('span', { class: 'muted', text: `binary, ${n} bytes: kept as it is` }))),
    );
    if (!list.children.length) list.append(el('p', { class: 'muted', text: 'No data.' }));
  };
  const save = async () => {
    const seen = new Set();
    for (const r of rows.filter((x) => !x.gone)) {
      const k = r.key.trim();
      if (!/^[A-Za-z0-9._-]+$/.test(k) || k.length > 253) { toast(`${k ? `"${k}"` : 'An empty key'} is not a valid key (letters, digits, -, _ and .)`, 'error'); return; }
      if (seen.has(k) || Object.hasOwn(out.binary, k)) { toast(`${k} is there twice`, 'error'); return; }
      seen.add(k);
    }
    const c = changes();
    if (!c.changed.length && !c.added.length && !c.removed.length) { toast('No change', 'info'); return; }
    const how = await verbCommands(d, 'edit-data');
    modal('Save data', el('div', {}, el('p', { text: `Save to ${d.kind} ${d.name}: ${dataSummary(c)}?` }), managedNote(d),
      ...(how.length ? [el('p', { class: 'muted', text: 'Same as:' }), ...how] : [])), [
      { label: 'Cancel' },
      { label: 'Save', class: 'danger', run: async () => {
        const ok = await act(d, { verb: 'edit-data', text: JSON.stringify(current()), version: out.resource_version });
        if (ok && !left(body, d)) showTab();
      } },
    ]);
  };
  draw();
  refresh();
  body.replaceChildren(
    el('div', { class: 'tools' },
      canEdit ? el('button', { class: 'small', text: 'Save…', onclick: save }) : null,
      canEdit ? el('button', { class: 'ghost small', text: 'Add key', onclick: () => {
        rows.push({ key: '', value: '', old: null, gone: false });
        draw();
        const keys = list.querySelectorAll('.datakey');
        if (keys.length) keys[rows.filter((r) => !r.gone).length - 1].focus();
      } }) : null,
      el('button', { class: 'ghost small', text: 'Reload', onclick: () => showTab() }),
      status),
    list,
  );
}

// ---------- files ----------

// Download or upload one file of a container, through the exec API.
async function filesPane(body, d) {
  let containers = [];
  try {
    const pod = await api('/api/object', { res: d.res, ns: d.ns, name: d.name, view: 'json', quiet: true });
    containers = (pod.spec?.containers || []).map((c) => c.name);
  } catch { /* the server picks the default container */ }
  if (left(body, d)) return;
  const o = d.fileOpts || (d.fileOpts = { container: containers[0] || '', path: '/' });
  const sel = el('select', { onchange: (e) => { o.container = e.target.value; } },
    ...containers.map((c) => el('option', { value: c, text: c, selected: c === o.container })));
  const path = el('input', { type: 'text', value: o.path, placeholder: '/path/in/container', class: 'path' });
  path.addEventListener('input', () => { o.path = path.value; });
  const file = el('input', { type: 'file' });
  const q = () => ({ ns: d.ns, pod: d.name, container: o.container, path: o.path });
  const download = async () => {
    try {
      const shown = state.info.context;
      const r = await fetch(url('/api/file', q()));
      if (!r.ok) await answer(r, shown);
      saveFile(o.path.split('/').pop() || 'download', await r.blob());
      toast(`Downloaded ${o.path}`, 'ok');
    } catch (e) {
      toast(e.message, 'error');
    }
  };
  const upload = () => {
    const f = file.files[0];
    if (!f) { toast('Pick a file to upload', 'error'); return; }
    let dest = o.path;
    if (!dest || dest.endsWith('/')) dest = `${dest || '/'}${f.name}`;
    confirmAction(`Upload ${f.name} (${f.size} bytes) to ${dest} in ${d.name}? An existing file there is replaced.`, 'Upload', async () => {
      try {
        const shown = state.info.context;
        const out = await answer(await fetch(url('/api/file/upload', { ...q(), path: dest }), { method: 'POST', body: f }), shown);
        toast(out.message, 'ok');
      } catch (e) {
        toast(e.message, 'error');
      }
    });
  };
  body.replaceChildren(el('div', { class: 'files' },
    el('p', { class: 'muted', text: 'One file at a time, up to 64 MiB. Downloads run cat in the container; uploads need sh, head and wc there.' }),
    el('div', { class: 'row' }, el('label', { text: 'Container' }), sel),
    el('div', { class: 'row' }, el('label', { text: 'Path' }), path),
    el('div', { class: 'row' }, el('span'), el('button', { class: 'small', text: 'Download', onclick: download })),
    el('h4', { text: 'Upload' }),
    el('div', { class: 'row' }, el('label', { text: 'File' }), file),
    el('div', { class: 'row' }, el('span'), el('button', { class: 'small', text: 'Upload to path', onclick: upload })),
    el('p', { class: 'muted', text: 'Upload goes to Path; a path ending in / gets the file\'s own name.' }),
  ));
}

// ---------- charts ----------

const fmtCpu = (m) => (m >= 10000 ? (m / 1000).toFixed(1) : `${Math.round(m)}m`); // millicores
function fmtBytes(b) {
  const units = ['B', 'Ki', 'Mi', 'Gi', 'Ti'];
  let v = b;
  let i = 0;
  while (Math.abs(v) >= 1024 && i < units.length - 1) { v /= 1024; i += 1; }
  return `${Math.abs(v) < 10 && i ? v.toFixed(1) : Math.round(v)}${units[i]}`;
}
const UNIT_FMT = {
  millicores: fmtCpu,
  cores: (v) => fmtCpu(v * 1000),
  bytes: fmtBytes,
  'bytes/s': (v) => `${fmtBytes(v)}/s`,
};

function clock(t, withDate) {
  const d = new Date(t * 1000);
  const hm = d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
  return withDate ? `${d.toLocaleDateString([], { month: 'short', day: 'numeric' })} ${hm}` : hm;
}

// A line chart: points [[unix seconds, value]], reference lines [{label, v}], over [start, end].
function lineChart(title, points, fmt, start, end, refs = []) {
  const NS = 'http://www.w3.org/2000/svg';
  const W = 560;
  const H = 150;
  const L = 58;
  const B = 20;
  const T = 8;
  const mk = (tag, attrs, text) => {
    const e = document.createElementNS(NS, tag);
    for (const [k, v] of Object.entries(attrs)) e.setAttribute(k, v);
    if (text !== undefined) e.textContent = text;
    return e;
  };
  const values = points.map((p) => p[1]);
  const refVals = refs.map((r) => r.v).filter((v) => v != null && v > 0);
  const max = Math.max(1e-9, ...values, ...refVals) * 1.1;
  const x = (t) => L + ((t - start) / Math.max(1, end - start)) * (W - L - 4);
  const y = (v) => T + (1 - v / max) * (H - T - B);
  const svg = mk('svg', { viewBox: `0 0 ${W} ${H}`, class: 'chart' });
  for (const f of [0, 0.5, 1]) {
    svg.append(mk('line', { x1: L, x2: W - 4, y1: y(max * f / 1.1), y2: y(max * f / 1.1), class: 'grid' }));
    svg.append(mk('text', { x: L - 6, y: y(max * f / 1.1) + 4, class: 'ylab' }, fmt(max * f / 1.1)));
  }
  const days = end - start > 86400;
  for (const f of [0, 0.5, 1]) {
    const t = start + (end - start) * f;
    svg.append(mk('text', { x: x(t), y: H - 4, class: `xlab ${f === 0 ? 'start' : f === 1 ? 'end' : ''}` }, clock(t, days)));
  }
  for (const r of refs) {
    if (r.v == null || r.v <= 0) continue;
    svg.append(mk('line', { x1: L, x2: W - 4, y1: y(r.v), y2: y(r.v), class: `ref ${r.label}` }));
    svg.append(mk('text', { x: W - 8, y: y(r.v) - 3, class: `reflab ${r.label}` }, `${r.label} ${fmt(r.v)}`));
  }
  if (points.length > 1) {
    const pts = points.map(([t, v]) => `${x(t).toFixed(1)},${y(v).toFixed(1)}`).join(' ');
    svg.append(mk('polygon', { points: `${x(points[0][0])},${y(0)} ${pts} ${x(points[points.length - 1][0])},${y(0)}`, class: 'area' }));
    svg.append(mk('polyline', { points: pts, class: 'line' }));
  }
  const last = points.length ? fmt(points[points.length - 1][1]) : 'no data';
  return el('div', { class: 'chartbox' },
    el('div', { class: 'charthead' }, el('span', { text: title }), el('span', { class: 'muted', text: last })),
    svg);
}

// CPU and memory from metrics-server samples, with reference lines.
function usageCharts(out, cpuTitle = 'CPU', memTitle = 'Memory') {
  if (out.available === false) return [el('div', { class: 'err', text: out.error || 'metrics-server is not available' })];
  const s = out.samples;
  const end = out.now;
  const start = Math.min(end - 300, s.length ? s[0].t : end - 300); // at least five minutes wide
  const ref = (key) => out.refs.map((r) => ({ label: r.label, v: r[key] }));
  return [
    lineChart(cpuTitle, s.map((x) => [x.t, x.cpu]), fmtCpu, start, end, ref('cpu')),
    lineChart(memTitle, s.map((x) => [x.t, x.mem]), fmtBytes, start, end, ref('mem')),
    el('p', { class: 'muted', text: `metrics-server every 5 seconds; ${s.length} samples kept by the web UI (up to 15 minutes).` }),
  ];
}

function clusterCharts(out) {
  return [el('div', { class: 'charts wide' }, ...usageCharts(out, 'Cluster CPU', 'Cluster memory'),
    el('p', { class: 'muted', text: 'Open a node or pod for its own Metrics tab; History charts need Prometheus.' }))];
}

async function metricsPane(body, d) {
  const kind = d.kind === 'Node' ? 'node' : 'pod';
  let first = true;
  const draw = async () => {
    try {
      const out = await api('/api/metrics', { kind, ns: d.ns, name: d.name, quiet: !first });
      first = false;
      if (left(body, d)) return;
      body.replaceChildren(el('div', { class: 'charts' }, ...usageCharts(out)));
    } catch (e) {
      if (!left(body, d)) body.replaceChildren(el('div', { class: 'err', text: e.message }));
    }
  };
  await draw();
  if (!left(body, d)) state.chartTimer = setInterval(draw, REFRESH_MS);
}

// Prometheus history over a range.
async function promPane(body, d) {
  const range = d.promRange || (d.promRange = '1h');
  const seg = el('span', { class: 'seg' }, ...PROM_RANGES.map((r) => el('button', {
    class: r === range ? 'on' : '', text: r, onclick: () => { d.promRange = r; showTab(); } })));
  body.replaceChildren(el('div', { class: 'tools' }, seg, el('span', { class: 'muted', text: 'Querying Prometheus…' })));
  const out = await api('/api/prom', { res_kind: d.kind, ns: d.ns, name: d.name, range });
  if (left(body, d)) return;
  const fmt = (u) => UNIT_FMT[u] || String;
  const charts = out.charts.map((c) => (c.error
    ? el('div', { class: 'chartbox' }, el('div', { class: 'charthead', text: c.title }), el('div', { class: 'err', text: c.error }))
    : lineChart(c.title, c.points, fmt(c.unit), out.start, out.end)));
  body.replaceChildren(
    el('div', { class: 'tools' }, seg, el('span', { class: 'muted', text: `${out.endpoint}, step ${out.step}s` })),
    el('div', { class: 'charts' }, ...charts, el('p', { class: 'muted', text: 'ctrl-k shows the PromQL behind each chart.' })),
  );
}

// ---------- rbac ----------

function rbacParams(d) {
  const view = { Role: 'rules', ClusterRole: 'rules', RoleBinding: 'binding', ClusterRoleBinding: 'binding', ServiceAccount: 'policies' }[d.kind];
  return { view, kind: d.kind, ns: d.ns, name: d.name };
}

function simpleTable(t, onRow) {
  return el('div', { class: 'tablewrap' }, el('table', {},
    el('thead', {}, el('tr', {}, ...t.columns.map((c) => el('th', { text: c.name })))),
    el('tbody', {}, ...t.rows.map((r) => el('tr', { class: onRow ? 'click' : '', onclick: onRow ? () => onRow(r) : null },
      ...r.cells.map((v) => el('td', { text: v })))))));
}

// A role's rules, a binding's role and subjects, a ServiceAccount's policies.
async function rbacPane(body, d) {
  const out = await api('/api/rbac', rbacParams(d));
  if (left(body, d)) return;
  const t = out.table;
  const col = (r, name) => r.cells[t.columns.findIndex((c) => c.name === name)];
  const onRow = {
    binding: (r) => (r.cells[0] === 'role' ? openRole(col(r, 'KIND'), r.name, r.namespace) : openSubject(col(r, 'KIND'), r.name, r.namespace)),
    policies: (r) => { const [kind, name] = (col(r, 'ROLE') || '').split('/'); if (name) openRole(kind, name, r.namespace); },
    rules: null,
  }[rbacParams(d).view];
  const hint = { binding: 'Click the role for its rules, a subject for everything it may do.', policies: 'Each row is a role bound to this ServiceAccount; click it for its rules.', rules: '' }[rbacParams(d).view];
  body.replaceChildren(el('div', { class: 'relations' },
    t.rows.length ? simpleTable(t, onRow) : el('p', { class: 'muted', text: 'Nothing.' }),
    hint ? el('p', { class: 'muted', text: hint }) : ''));
}

function openRole(kind, name, ns) {
  const res = resourceOfKind(kind);
  if (res) openDetail({ res: res.name, ns: kind === 'Role' ? ns || '' : '', name, tab: 'rbac' });
}

// A subject: a ServiceAccount opens in the panel; users and groups have no object, so a dialog.
async function openSubject(kind, name, ns) {
  if (kind === 'ServiceAccount') {
    const res = resourceOfKind('ServiceAccount');
    if (res) openDetail({ res: res.name, ns: ns || '', name, tab: 'rbac' });
    return;
  }
  try {
    const out = await api('/api/rbac', { view: 'policies', kind, name });
    modal(`What ${kind} ${name} may do`, el('div', { class: 'wide' }, simpleTable(out.table, null)));
  } catch (e) {
    toast(e.message, 'error');
  }
}

// ---------- vulnerabilities ----------

const SEVERITY_CLASS = { CRITICAL: 'bad', HIGH: 'bad', MEDIUM: 'warn', LOW: '', UNKNOWN: '' };

function vulnsPane(body, d) {
  const start = async () => {
    body.replaceChildren(el('div', { class: 'loading', text: 'Scanning (the scanner may pull each image and its database first; this can take minutes)…' }));
    try {
      const out = await api('/api/vulns', { res: d.res, ns: d.ns, name: d.name });
      if (left(body, d)) return;
      body.replaceChildren(el('div', { class: 'relations' }, el('p', { class: 'muted', text: `Scanned with ${out.scanner}.` }),
        ...out.images.flatMap((i) => imageVulns(i))));
    } catch (e) {
      if (!left(body, d)) body.replaceChildren(el('div', { class: 'err', text: e.message }));
    }
  };
  body.replaceChildren(el('div', { class: 'relations' },
    el('p', { class: 'muted', text: 'Scans the images of this object with trivy or grype on this machine (PODLIGHT_SCANNER picks one).' }),
    el('button', { class: 'small', text: 'Scan images', onclick: start })));
}

function imageVulns(i) {
  const head = el('h4', { text: i.image });
  if (i.error) return [head, el('div', { class: 'err', text: i.error })];
  const counts = {};
  for (const v of i.vulns) counts[v.severity] = (counts[v.severity] || 0) + 1;
  const summary = el('p', {}, ...['CRITICAL', 'HIGH', 'MEDIUM', 'LOW', 'UNKNOWN'].map((sv) =>
    el('span', { class: `sev ${counts[sv] ? SEVERITY_CLASS[sv] : ''}`, text: `${sv} ${counts[sv] || 0}` })));
  if (!i.vulns.length) return [head, summary];
  const table = el('div', { class: 'tablewrap' }, el('table', {},
    el('thead', {}, el('tr', {}, ...['SEVERITY', 'ID', 'PACKAGE', 'INSTALLED', 'FIXED', 'TITLE'].map((c) => el('th', { text: c })))),
    el('tbody', {}, ...i.vulns.map((v) => el('tr', { class: SEVERITY_CLASS[v.severity] === 'bad' ? 'bad' : '' },
      el('td', { text: v.severity }), el('td', { text: v.id }), el('td', { text: v.package }), el('td', { text: v.installed }),
      el('td', { text: v.fixed || '-' }), el('td', { class: 'wrap', text: v.title }))))));
  return [head, summary, table];
}

// ---------- local manifests ----------

// A manifest file ({path}), a kustomization directory ({path, kustomize}) or a
// template being written ({text, kind}).
function openLocal(m) {
  stopLogs();
  stopTerm();
  const tab = m.kustomize ? 'build' : m.path ? 'yaml' : 'edit';
  state.drawer = { local: true, path: m.path, text: m.text, kustomize: !!m.kustomize, tab };
  $('drawer').hidden = false;
  $('dkind').textContent = m.kustomize ? 'Kustomization' : m.path ? 'Local manifest' : `New ${m.kind}`;
  $('dname').textContent = m.path ? m.path.split('/').pop() : 'from template';
  renderLocal();
}

function renderLocal() {
  const d = state.drawer;
  const tabs = d.kustomize ? [['build', 'Build'], ['diff', 'Diff']]
    : d.path ? [['yaml', 'YAML'], ['diff', 'Diff']] : [['edit', 'Edit'], ['diff', 'Diff']];
  $('dtabs').replaceChildren(...tabs.map(([t, label]) => el('button', {
    class: d.tab === t ? 'on' : '', text: label, onclick: () => { d.tab = t; renderLocal(); } })));
  const a = $('dactions');
  a.replaceChildren();
  if (d.kustomize && d.path !== state.extra.dir) {
    a.append(el('button', { class: 'small', text: 'Open directory', onclick: () => { closeDetail(); state.extra.dir = d.path; load(false); } }));
  }
  if (!state.info.readonly) a.append(el('button', { class: 'danger small', text: 'Apply', onclick: () => localApply(d) }));
  showLocalTab(d);
}

function localBody(d) {
  return d.path ? { path: d.path } : { text: d.text };
}

async function showLocalTab(d) {
  const body = newPane({ diff: 'kubectl diff…', build: 'kubectl kustomize…' }[d.tab]);
  try {
    if (d.tab === 'build') {
      const out = await post('/api/local/run', { verb: 'build', path: d.path });
      if (left(body, d)) return;
      textPane(body, out.output);
      return;
    }
    if (d.tab === 'yaml') {
      const out = await api('/api/local/file', { path: d.path });
      if (left(body, d)) return;
      textPane(body, out.text);
      body.prepend(el('div', { class: 'note', text: `${out.path}: ${out.objects_error ? `objects not read: ${out.objects_error}` : out.objects.join(', ') || 'no objects'}` }));
    } else if (d.tab === 'edit') {
      const area = el('textarea', { class: 'editor', spellcheck: 'false' });
      area.value = d.text;
      area.addEventListener('input', () => { d.text = area.value; });
      body.replaceChildren(el('div', { class: 'tools' }, el('span', { class: 'muted', text: 'Edit, then Diff to compare with the cluster, or Apply. Nothing is saved to disk.' })), area);
    } else {
      const out = await post('/api/local/run', { verb: 'diff', ...localBody(d) });
      if (left(body, d)) return;
      textPane(body, out.output);
    }
  } catch (e) {
    if (!left(body, d)) body.replaceChildren(el('div', { class: 'err', text: e.message }));
  }
}

async function localApply(d) {
  let how = [];
  try {
    const out = await api('/api/explain', { what: 'local', verb: 'apply', path: d.path });
    how = out.items.filter((i) => i.cmd).map((i) => el('code', { class: 'cmdline', text: i.cmd }));
  } catch { /* only a hint */ }
  const what = d.kustomize ? `kustomization ${d.path}` : d.path || 'this manifest';
  modal('Apply', el('div', {}, el('p', { text: `Apply ${what} to ${state.info.context}?` }), ...how), [
    { label: 'Cancel' },
    {
      label: 'Apply',
      class: 'danger',
      run: async () => {
        try {
          const out = await post('/api/local/run', { verb: 'apply', ...localBody(d) });
          toast(out.output.trim().split('\n').join('; ') || 'Applied', 'ok');
        } catch (e) {
          toast(e.message, 'error');
        }
      },
    },
  ]);
}

async function newFromTemplate() {
  let kinds = [];
  try { kinds = (await api('/api/local/template')).kinds; } catch (e) { toast(e.message, 'error'); return; }
  const sel = el('select', {}, ...kinds.map((k) => el('option', { value: k, text: k })));
  modal('New from template', el('p', {}, 'Kind: ', sel), [
    { label: 'Cancel' },
    {
      label: 'Open',
      primary: true,
      run: async () => {
        try {
          const ns = oneNs() || state.info.default_namespace || 'default';
          const out = await api('/api/local/template', { kind: sel.value, ns });
          openLocal({ text: out.text, kind: sel.value });
        } catch (e) {
          toast(e.message, 'error');
        }
      },
    },
  ]);
}

// ---------- config file: aliases, hotkeys, plugins, theme and skin, columns ----------

state.config = { aliases: {}, hotkeys: {}, plugins: [], columns: {}, skin: {} };

async function loadConfig() {
  try {
    state.config = await api('/api/config');
  } catch (e) {
    state.config = { aliases: {}, hotkeys: {}, plugins: [], columns: {}, skin: {}, error: e.message };
  }
  applyTheme(state.config.theme);
}

// The page's CSS variables each theme color sets; `soft` ones also get a
// tinted background.
const THEME_VARS = {
  bg: '--bg', panel: '--panel', line: '--line', text: '--text', muted: '--muted',
  accent: '--accent', 'on-accent': '--on-accent', ok: '--ok', warn: '--warn', bad: '--bad',
  key: '--skin-key', label: '--skin-label', mark: '--skin-mark',
};
const THEME_SOFT = ['accent', 'ok', 'warn', 'bad'];
const PAGE_VARS = ['--bg', '--panel', '--line', '--text', '--muted', '--accent', '--on-accent', '--ok', '--warn', '--bad',
  '--accent-soft', '--ok-soft', '--warn-soft', '--bad-soft'];

// The CSS variables that draw a theme, for a sample of it: the page's own
// colors with the theme's (and the skin's) over them, as applyTheme sets them.
function themeVars(theme) {
  const vars = { ...(state.pageVars || {}) };
  // Unset skin colors fall back to the page's, as on the page itself.
  for (const k of ['key', 'label', 'mark']) vars[THEME_VARS[k]] = 'initial';
  const css = theme.css || {};
  for (const [k, v] of Object.entries(css)) if (THEME_VARS[k]) vars[THEME_VARS[k]] = v;
  for (const k of THEME_SOFT) {
    if (css[k]) vars[`--${k}-soft`] = `color-mix(in srgb, ${css[k]} 18%, ${css.panel || vars['--panel']})`;
  }
  return Object.entries(vars).map(([k, v]) => `${k}: ${v}`).join('; ');
}

// A small made-up page in a theme, built from the page's own classes (a
// pods table with the selected, warning and failing rows, keys, badges and a
// button), so it looks as the real pages will. Clicking it uses the theme.
function themeSample(theme, current, use) {
  const row = (cls, name, status, age) => el('tr', { class: cls }, el('td', { class: 'name', text: name }),
    el('td', { class: 'st', text: status }), el('td', { text: age }));
  return el('div', {
    class: `tsample${theme.name === current ? ' on' : ''}`, style: themeVars(theme), title: theme.about,
    role: 'button', tabindex: '0',
    onclick: () => use(theme.name),
    onkeydown: (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); use(theme.name); } },
  },
  el('div', { class: 'tsample-head' }, el('b', { text: theme.name }),
    theme.name === current ? el('span', { class: 'badge ok', text: 'in use' }) : el('span', { class: 'muted', text: theme.kind })),
  el('table', {},
    el('thead', {}, el('tr', {}, el('th', { text: 'NAME' }), el('th', { text: 'STATUS' }), el('th', { text: 'AGE' }))),
    el('tbody', {},
      row('', 'web-7d9f-x2k', 'Running', '3d'),
      row('sel', 'web-7d9f-q8n', 'Running', '3d'),
      row('warn', 'api-5c4b-m1z', 'Pending', '2h'),
      row('bad', 'pay-66f8-t7r', 'CrashLoopBackOff', '15m'))),
  el('div', { class: 'tsample-foot' }, el('kbd', { text: 'l' }), el('span', { class: 'muted', text: 'logs' }),
    el('span', { class: 'badge bad', text: '2 errors' }), el('span', { class: 'badge warn', text: '1 warn' }),
    el('span', { class: 'badge ok', text: 'B' }), el('button', { class: 'small', tabindex: '-1', text: 'Restart' })));
}

// A theme's colors (with the config's skin over them) over the page's. The
// terminal theme sets only the skin's, keeping the page's light and dark.
function applyTheme(name) {
  const root = document.documentElement.style;
  for (const v of Object.values(THEME_VARS)) root.removeProperty(v);
  for (const k of THEME_SOFT) root.removeProperty(`--${k}-soft`);
  // The page's own colors (light or dark as the system is), which terminal
  // themes keep: the theme samples start from these.
  const computed = getComputedStyle(document.documentElement);
  state.pageVars = Object.fromEntries(PAGE_VARS.map((v) => [v, computed.getPropertyValue(v).trim()]));
  const theme = (state.config.themes || []).find((t) => t.name === name);
  const css = theme ? theme.css : {};
  for (const [k, v] of Object.entries(css)) if (THEME_VARS[k]) root.setProperty(THEME_VARS[k], v);
  // The skin's accent applies under the terminal theme too.
  const accent = css.accent || (state.config.skin || {}).accent;
  if (accent) root.setProperty('--accent', accent);
  for (const k of THEME_SOFT) {
    const c = k === 'accent' ? accent : css[k];
    if (c) root.setProperty(`--${k}-soft`, `color-mix(in srgb, ${c} 18%, var(--panel))`);
  }
  // Form controls and scrollbars follow the theme, not the system.
  root.colorScheme = theme && theme.kind !== 'terminal' ? theme.kind : '';
}

// The theme picker: choosing one shows it at once and saves it as `theme:`
// in the config file (allowed in read-only mode: it changes no cluster).
function themeCard(c) {
  const use = async (name) => {
    applyTheme(name);
    try {
      state.config = await post('/api/config/theme', { name }, 'PUT');
      applyTheme(state.config.theme);
      toast(`Theme ${state.config.theme}, saved to the config file`, 'ok');
      load(false);
    } catch (e) {
      applyTheme(state.config.theme);
      select.value = state.config.theme;
      toast(e.message, 'error');
    }
  };
  const select = el('select', { onchange: () => use(select.value) });
  const groups = {};
  for (const t of c.themes || []) (groups[t.kind] ||= []).push(t);
  for (const [kind, list] of Object.entries(groups)) {
    select.append(el('optgroup', { label: kind }, ...list.map((t) => el('option', { value: t.name, text: `${t.name} · ${t.about}` }))));
  }
  select.value = c.theme || 'terminal';
  const skin = Object.entries(c.skin || {});
  return el('div', { class: 'card wide theme' }, el('h4', { text: 'Theme' }),
    c.theme_problem ? el('p', { style: 'color: var(--bad)', text: c.theme_problem }) : null,
    el('p', {}, select),
    el('p', { class: 'muted', text: 'The same themes as :theme in the terminal UI; both read theme: from the config file. "terminal" keeps this page\'s own light and dark colors.' }),
    skin.length
      ? el('p', {}, el('span', { class: 'muted', text: 'Skin over it: ' }), ...skin.map(([k, v]) => el('span', { class: 'swatch' }, el('i', { style: `background:${v}` }), `${k} ${v}`)))
      : '',
    el('details', { class: 'tsamples', open: true }, el('summary', { text: `Samples of every theme (${(c.themes || []).length}); click one to use it` }),
      ...Object.entries(groups).map(([kind, list]) => el('div', {},
        el('h5', { text: kind }),
        el('div', { class: 'tsample-grid' }, ...list.map((t) => themeSample(t, c.theme || 'terminal', use)))))));
}

const NS_ALL = ['all', '-A', '*'];

// A command as typed after `:` in the terminal: an alias, a tool, or a resource with a namespace.
function runCommand(input) {
  const first = input.trim().split(/\s+/)[0];
  const target = state.config.aliases[first];
  // `pods a, b` is the set `a,b`: spaces around commas are dropped.
  const line = (target ? `${target}${input.trim().slice(first.length)}` : input.trim()).replace(/\s*,\s*/g, ',');
  const [cmd, arg, ...rest] = line.split(/\s+/);
  const setNs = (ns) => {
    if (!ns) return;
    if (NS_ALL.includes(ns)) state.ns = 'all';
    else if (ns.includes(',')) {
      try { state.ns = nsSet(ns); } catch (e) { toast(e.message, 'error'); return; }
    } else state.ns = ns;
    showNs();
  };
  const tools = {
    overview: 'overview', home: 'overview', o: 'overview', pulses: 'pulses', pulse: 'pulses', xray: 'xray',
    gitops: 'gitops', timeline: 'timeline', events: 'events', event: 'events', ev: 'events', warnings: 'events', warn: 'events',
    doctor: 'doctor', dr: 'doctor', cost: 'cost', costs: 'cost', deprecations: 'deprecations', deprecated: 'deprecations', rightsize: 'rightsize', 'rs-suggest': 'rightsize', history: 'history', hist: 'history', audit: 'history',
    pf: 'forwards', forwards: 'forwards', 'port-forwards': 'forwards', helm: 'helm', releases: 'helm', hr: 'helm',
    repos: 'helmrepos', repo: 'helmrepos',
    top: 'metrics', 'who-can': 'whocan', whocan: 'whocan', can: 'whocan', dir: 'local', config: 'config',
    theme: 'config', themes: 'config', settings: 'config',
  };
  // `theme NAME` uses and saves a theme, as `:theme NAME` in the terminal;
  // `theme` alone opens the Config page with its theme picker.
  if ((cmd === 'theme' || cmd === 'themes') && arg) {
    post('/api/config/theme', { name: arg }, 'PUT').then((c) => {
      state.config = c;
      applyTheme(c.theme);
      toast(`Theme ${c.theme}, saved to the config file`, 'ok');
      // The Config page's picker shows the theme just chosen.
      if (state.view && state.view.tool === 'config') navigate({ type: 'tool', tool: 'config' });
    }, (e) => toast(e.message, 'error'));
    return true;
  }
  // `charts [term]` searches the repositories, as in the terminal.
  if (cmd === 'charts' || cmd === 'chart') {
    if (state.info.readonly) navigate({ type: 'tool', tool: 'helm' });
    else chartSearchDialog(arg || '');
    return true;
  }
  if (tools[cmd]) {
    const tool = tools[cmd];
    state.extra = {};
    if (tool === 'events' && cmd.startsWith('warn')) state.extra.warnings = 'true';
    if (tool === 'whocan') {
      state.extra.verb = arg || '';
      state.extra.resource = rest[0] || '';
      setNs(rest[1]);
    } else if (tool === 'local') {
      if (arg) state.extra.dir = arg;
    } else if (tool === 'rightsize') {
      // `rightsize [ns|all] [-w WINDOW]`, as in the terminal.
      const words = [arg, ...rest].filter(Boolean);
      const w = words.indexOf('-w');
      if (w >= 0) { state.extra.window = words[w + 1] || ''; words.splice(w, 2); }
      setNs(words[0]);
    } else if (tool === 'timeline') {
      // `timeline [ns|all] [-s WINDOW]`, as in the terminal.
      const words = [arg, ...rest].filter(Boolean);
      const w = words.indexOf('-s');
      state.extra.since = w >= 0 ? words[w + 1] || '' : '';
      if (w >= 0) words.splice(w, 2);
      setNs(words[0]);
    } else if (tool === 'deprecations' && /^v?\d+\.\d+/.test(arg || '')) {
      // `deprecations 1.34 [ns]`, as in the terminal.
      state.extra.target = arg;
      setNs(rest[0]);
    } else setNs(arg);
    navigate({ type: 'tool', tool });
    return true;
  }
  const lc = cmd.toLowerCase();
  const res = state.resources.find((r) => r.name === lc || r.plural === lc || r.singular === lc
    || r.kind.toLowerCase() === lc || r.short.includes(lc));
  if (!res) {
    toast(`Unknown command or resource ${cmd}`, 'error');
    return false;
  }
  setNs(arg);
  navigate({ type: 'res', res: res.name });
  return true;
}

// `ctrl-x`, `alt-x`, `f5` or one character, against a key event.
function keyMatches(spec, e) {
  const lower = spec.toLowerCase();
  let ctrl = false; let alt = false; let rest = spec;
  if (lower.startsWith('ctrl-')) { ctrl = true; rest = spec.slice(5); } else if (lower.startsWith('alt-')) { alt = true; rest = spec.slice(4); }
  if (ctrl !== e.ctrlKey || alt !== e.altKey || e.metaKey) return false;
  if (/^f\d{1,2}$/i.test(rest)) return e.key.toLowerCase() === rest.toLowerCase();
  if ([...rest].length !== 1) return false;
  // ctrl and alt keys ignore case, as the terminal reports them.
  return ctrl || alt ? e.key.toLowerCase() === rest.toLowerCase() : e.key === rest;
}

function configKey(e) {
  const c = state.config;
  const row = state.view && state.view.type === 'res' ? selectedRow() : null;
  if (row) {
    const res = resource(state.view.res);
    const p = pluginsFor(res).find((x) => keyMatches(x.key, e));
    if (p) {
      runPlugin(p, res, { ns: row.namespace || '', name: row.name });
      return true;
    }
  }
  const hot = Object.entries(c.hotkeys || {}).find(([k]) => keyMatches(k, e));
  if (hot) {
    runCommand(hot[1]);
    return true;
  }
  return false;
}

function pluginsFor(res) {
  if (!res) return [];
  const names = [res.name, res.plural, res.singular, res.kind.toLowerCase(), ...res.short].filter(Boolean);
  return (state.config.plugins || []).filter((p) => p.scopes.some((s) => s === 'all' || names.includes(s.toLowerCase())));
}

// The row a plugin runs on. The server reads its columns itself.
function pluginRow(res, obj) {
  return { res: res.name, ns: obj.ns || (state.ns !== 'all' && !state.ns.includes(',') ? state.ns : ''), object: obj.name };
}

async function runPlugin(p, res, obj) {
  if (p.dangerous && state.info.readonly) { toast(`${p.name} changes the cluster: refused in read-only mode`, 'error'); return; }
  const row = pluginRow(res, obj);
  // `planned`: the id of the command a confirm showed, so that one runs.
  const go = async (planned = '') => {
    toast(`Running ${p.name}…`);
    try {
      const out = await post('/api/plugin', { name: p.name, ...row, planned });
      const text = [out.stdout, out.stderr].filter((x) => x && x.trim()).join('\n') || '(no output)';
      if (p.background && out.ok) {
        toast(`${p.name}: ${text.split('\n').find((l) => l.trim()) || 'done'}`, 'ok');
      } else {
        const pre = el('pre', { class: 'output', text });
        modal(`${p.name} ${out.ok ? '' : `(exit ${out.status})`}`, el('div', { class: 'wide' }, el('code', { class: 'cmdline', text: out.command }), pre));
      }
    } catch (e) {
      toast(`${p.name}: ${e.message}`, 'error');
    }
  };
  if (!p.confirm && !p.dangerous) return go();
  let plan;
  const at = location.hash;
  toast(`Reading ${obj.name} for ${p.name}…`);
  try {
    plan = await post('/api/plugin', { name: p.name, ...row, plan: true });
  } catch (e) {
    toast(`${p.name}: ${e.message}`, 'error');
    return;
  }
  // Not over a dialog opened since, whose Enter would then run this.
  if ($('modal').open || location.hash !== at) {
    toast(`${p.name}: not run, as the page moved on meanwhile`);
    return;
  }
  modal(`Run ${p.name}?`, el('code', { class: 'cmdline', text: plan.command }), [{ label: 'Cancel' }, { label: 'Run', class: p.dangerous ? 'danger' : '', primary: true, run: () => go(plan.id) }]);
}

function pluginsDialog(res, d) {
  const list = pluginsFor(res).filter((p) => !(p.dangerous && state.info.readonly));
  modal(`Plugins: ${res.kind} ${d.name}`, el('div', { class: 'more' }, ...list.map((p) => el('div', { class: 'moreitem' },
    el('button', { class: p.dangerous ? 'danger small' : 'ghost small', text: p.name, onclick: () => { $('modal').close(); runPlugin(p, res, d); } }),
    el('span', { class: 'muted' }, el('kbd', { text: p.key }), ` ${[p.command, ...p.args].join(' ')}`))),
  el('p', { class: 'muted', text: 'Plugins run on this machine without a terminal; ones that need one belong in the terminal UI.' })));
}

// The Config page's MCP server card: turn each tool on or off, and MCP
// read-only. Saved to the file's mcp: section only; running MCP servers
// (here, in a terminal or headless) read it again within 2 seconds.
function mcpCard(m) {
  const ro = state.info.readonly;
  const on = new Set(m.enabled || []);
  const catalog = m.catalog || [];
  const save = async (readonly, names, what) => {
    try {
      state.config = await post('/api/config/mcp', { readonly, on: [...names] }, 'PUT');
      toast(`${what}: saved to the config file`, 'ok');
      load(false);
    } catch (e) {
      toast(e.message, 'error');
    }
  };
  const writes = catalog.filter((t) => t.write).map((t) => t.name);
  const anyWriteOn = writes.some((n) => on.has(n));
  const status = (t) => (!on.has(t.name) ? 'off' : t.write && m.readonly ? 'off: read-only' : 'on');
  const rows = catalog.map((t) => el('tr', {},
    el('td', {}, el('input', { type: 'checkbox', checked: on.has(t.name), disabled: ro, title: `Turn ${t.name} on or off`,
      onchange: (e) => {
        const next = new Set(on);
        if (e.target.checked) next.add(t.name); else next.delete(t.name);
        save(m.readonly, next, `${t.name} ${e.target.checked ? 'on' : 'off'}`);
      } })),
    el('td', { text: t.name }),
    el('td', { text: t.write ? 'write' : 'read' }),
    el('td', { class: status(t) === 'on' ? '' : 'muted', text: status(t) }),
    el('td', { text: t.description })));
  const tools = ro ? '' : el('div', { class: 'tools' },
    el('label', { class: 'chk' }, el('input', { type: 'checkbox', checked: !!m.readonly,
      onchange: (e) => save(e.target.checked, on, `MCP read-only ${e.target.checked ? 'on' : 'off'}`) }), 'Read-only (mcp.readonly)'),
    el('button', { class: 'small', text: anyWriteOn ? 'Write tools off' : 'Write tools on', onclick: () => {
      const next = new Set(on);
      writes.forEach((n) => (anyWriteOn ? next.delete(n) : next.add(n)));
      save(m.readonly, next, `Every write tool ${anyWriteOn ? 'off' : 'on'}`);
    } }),
    el('button', { class: 'small', text: 'All on', onclick: () => save(m.readonly, catalog.map((t) => t.name), 'Every tool on') }));
  return el('div', { class: 'card wide' }, el('h4', { text: 'MCP server tools (podlight mcp, :mcp)' }),
    el('p', { text: `${m.readonly ? 'Read-only: write tools are hidden' : 'Read-only only with --readonly or :mcp ro'}; port ${m.port || 7787}. ${on.size} of ${m.total || 0} tools on.` }),
    el('p', { class: 'muted', text: ro
      ? 'Read-only mode: the tools can be seen here, not changed.'
      : 'Changes are saved to the mcp: section of the config file. A running MCP server applies them within 2 seconds and tells its clients the tool list changed.' }),
    tools,
    el('div', { class: 'tablewrap' }, el('table', {},
      el('thead', {}, el('tr', {}, ...['ON', 'TOOL', 'ACCESS', 'STATUS', 'DESCRIPTION'].map((h) => el('th', { text: h })))),
      el('tbody', {}, ...rows))));
}

// The Config page: what the file sets, and the file to edit.
function configPage() {
  const c = state.config;
  const kv = (title, obj, keyLabel, valLabel) => {
    const rows = Object.entries(obj || {}).sort(([a], [b]) => a.localeCompare(b));
    return el('div', { class: 'card wide' }, el('h4', { text: title }), rows.length
      ? simpleTable({ columns: [{ name: keyLabel }, { name: valLabel }], rows: rows.map(([k, v]) => ({ cells: [k, Array.isArray(v) ? v.join(', ') : v] })) }, null)
      : el('p', { class: 'muted', text: 'none' }));
  };
  const plugins = el('div', { class: 'card wide' }, el('h4', { text: 'Plugins' }), (c.plugins || []).length
    ? simpleTable({ columns: ['NAME', 'KEY', 'SCOPES', 'COMMAND', 'FLAGS'].map((name) => ({ name })),
      rows: c.plugins.map((p) => ({ cells: [p.name, p.key, p.scopes.join(', '), [p.command, ...p.args].join(' '),
        ['confirm', 'background', 'dangerous'].filter((f) => p[f]).join(', ')] })) }, null)
    : el('p', { class: 'muted', text: 'none' }));
  const skin = themeCard(c);
  const mcp = mcpCard(c.mcp || {});
  const area = el('textarea', { class: 'editor', spellcheck: 'false' });
  area.value = c.text || '';
  const save = el('button', { class: 'small', text: 'Save', onclick: async () => {
    try {
      state.config = await post('/api/config', { text: area.value, base: c.text || '' }, 'PUT');
      applyTheme(state.config.theme);
      toast('Saved the config file', 'ok');
      load(false);
    } catch (e) {
      toast(e.message, 'error');
    }
  } });
  const editor = el('div', { class: 'card wide' },
    el('h4', { text: c.path ? `${c.path}${c.exists ? '' : ' (not created yet)'}` : 'No config path' }),
    el('p', { class: 'muted', text: state.info.readonly
      ? 'Read-only mode: the file can be read here, not saved.'
      : 'Checked before saving (the same check as the terminal UI). The terminal UI reads it when it starts.' }),
    area, state.info.readonly ? '' : el('div', { class: 'tools' }, save));
  return el('div', { class: 'cards config' },
    c.error ? el('div', { class: 'err', text: `The config file has an error, so none of it applies: ${c.error}` }) : '',
    kv('Aliases (type them in Find a resource)', c.aliases, 'ALIAS', 'COMMAND'),
    kv('Hotkeys', c.hotkeys, 'KEY', 'COMMAND'),
    plugins,
    kv('Columns', c.columns, 'RESOURCE', 'COLUMNS'),
    skin,
    mcp,
    editor);
}

// ---------- relations ----------

// Owner, used-by and xray, each only when the kind has it.
function relationsPane(body, out) {
  const d = state.drawer;
  const parts = [];
  const open = (kind, name) => {
    const res = resourceOfKind(kind);
    if (res) openDetail({ res: res.name, ns: d.ns, name, tab: 'relations' });
    else toast(`Unknown kind ${kind}`, 'error');
  };
  parts.push(el('h4', { text: 'Owner' }));
  parts.push(out.owner
    ? el('p', {}, el('a', { href: '#', text: `${out.owner.kind}/${out.owner.name}`, onclick: (e) => { e.preventDefault(); open(out.owner.kind, out.owner.name); } }))
    : el('p', { class: 'muted', text: `${d.kind} ${d.name} has no owner.` }));
  if (out.used_by) {
    parts.push(el('h4', { text: 'Used by' }));
    const t = out.used_by;
    if (t.error) parts.push(el('div', { class: 'err', text: t.error }));
    else if (!t.rows.length) parts.push(el('p', { class: 'muted', text: `No pod in ${d.ns} uses ${d.kind} ${d.name}.` }));
    else {
      parts.push(el('div', { class: 'tablewrap' }, el('table', {},
        el('thead', {}, el('tr', {}, ...t.columns.map((c) => el('th', { text: c.name })))),
        el('tbody', {}, ...t.rows.map((r) => el('tr', { class: 'click', onclick: () => open('Pod', r.name) },
          ...r.cells.map((v, i) => el('td', { class: i === 2 ? 'wrap' : '', text: v }))))))));
    }
  }
  if (out.xray) {
    parts.push(el('h4', { text: 'Xray' }));
    parts.push(out.xray.error
      ? el('div', { class: 'err', text: out.xray.error })
      : el('pre', { class: 'text xray', text: out.xray.text }));
  }
  body.replaceChildren(el('div', { class: 'relations' }, ...parts));
}

// ---------- helm ----------

function openHelm(h) {
  stopLogs();
  stopTerm();
  state.drawer = { helm: true, ns: h.ns, name: h.name, revision: h.revision, latest: h.revision, tab: 'history' };
  $('drawer').hidden = false;
  $('dkind').textContent = `Helm release · ${h.ns}`;
  $('dname').textContent = h.name;
  renderHelmActions();
  renderHelmTabs();
  showHelmTab();
}

async function helmAction(body, ok) {
  try {
    const out = await post('/api/helm/action', body);
    toast(out.message || ok, 'ok');
    load(true);
    return true;
  } catch (e) {
    toast(e.message, 'error');
    return false;
  }
}

function helmRollback(d, revision) {
  confirmAction(`Roll back release ${d.name} in ${d.ns} to revision ${revision}? This runs helm rollback.`, 'Roll back', async () => {
    if (await helmAction({ verb: 'rollback', ns: d.ns, name: d.name, revision }) && state.drawer === d) showHelmTab();
  }, managedNote(d));
}

function renderHelmActions() {
  const a = $('dactions');
  a.replaceChildren();
  const d = state.drawer;
  if (state.info.readonly) return;
  a.append(el('button', { class: 'ghost small', text: 'Edit values / upgrade', onclick: () => upgradeDialog(d) }));
  if (d.latest > 1) {
    a.append(el('button', { class: 'ghost small', text: 'Roll back', onclick: () => helmRollback(d, d.latest - 1) }));
  }
  a.append(el('button', { class: 'danger small', text: 'Uninstall', onclick: () =>
    confirmAction(`Uninstall release ${d.name} from ${d.ns}? This deletes everything it installed.`, 'Uninstall', async () => {
      if (await helmAction({ verb: 'uninstall', ns: d.ns, name: d.name })) closeDetail();
    }, managedNote(d)) }));
}

function renderHelmTabs() {
  const d = state.drawer;
  const tabs = [['history', 'History'], ['values', 'Values'], ['manifest', 'Manifest'], ['diff', 'Diff']];
  $('dtabs').replaceChildren(...tabs.map(([t, label]) => el('button', {
    class: d.tab === t ? 'on' : '',
    text: label,
    onclick: () => { d.tab = t; renderHelmTabs(); showHelmTab(); },
  })));
}

async function showHelmTab() {
  const d = state.drawer;
  const body = newPane();
  try {
    if (d.tab === 'history') {
      const t = await api('/api/helm/history', { ns: d.ns, name: d.name });
      if (left(body, d)) return;
      helmHistoryPane(body, d, t);
    } else if (d.tab === 'diff') {
      await helmDiffPane(body, d);
    } else {
      const out = await api('/api/helm/text', { ns: d.ns, name: d.name, revision: d.revision, part: d.tab });
      if (left(body, d)) return;
      textPane(body, out.text);
      body.prepend(el('div', { class: 'note', text: `Revision ${d.revision}${d.revision === d.latest ? ' (latest)' : ''}. Pick another in History.` }));
    }
  } catch (e) {
    if (!left(body, d)) body.replaceChildren(el('div', { class: 'err', text: e.message }));
  }
}

// A release revision (d.diffTo, else the latest) against the one before,
// values or manifest.
async function helmDiffPane(body, d) {
  d.diffPart = d.diffPart || 'values';
  const out = await api('/api/diff', { kind: 'helm', ns: d.ns, name: d.name, to: d.diffTo, part: d.diffPart });
  if (left(body, d)) return;
  const pre = diffPre(out.diff.text);
  const sw = el('select', { onchange: (e) => { d.diffPart = e.target.value; showHelmTab(); } },
    ...['values', 'manifest'].map((p) => el('option', { value: p, text: p, selected: p === d.diffPart })));
  body.replaceChildren(el('div', { class: 'tools' }, 'Compare ', sw, el('span', { class: 'muted', text: 'Pick another revision\'s Diff in History.' })),
    diffTools(out.diff, pre), pre);
}

function helmHistoryPane(body, d, t) {
  const revs = t.rows.map((r) => Number(r.name));
  if (revs.length) {
    d.latest = Math.max(...revs);
    d.revision = d.revision || d.latest;
    renderHelmActions();
  }
  const pick = (rev, tab) => { d.revision = rev; d.tab = tab; renderHelmTabs(); showHelmTab(); };
  const rows = t.rows.map((r) => {
    const rev = Number(r.name);
    const buttons = el('td', { class: 'acts' },
      el('button', { class: 'ghost small', text: 'Values', onclick: (e) => { e.stopPropagation(); pick(rev, 'values'); } }),
      el('button', { class: 'ghost small', text: 'Manifest', onclick: (e) => { e.stopPropagation(); pick(rev, 'manifest'); } }));
    if (revs.some((n) => n < rev)) {
      buttons.append(el('button', { class: 'ghost small', text: 'Diff', onclick: (e) => {
        e.stopPropagation();
        d.diffTo = rev;
        pick(rev, 'diff');
      } }));
    }
    if (!state.info.readonly && rev !== d.latest) {
      buttons.append(el('button', { class: 'ghost small', text: 'Roll back here', onclick: (e) => { e.stopPropagation(); helmRollback(d, rev); } }));
    }
    return el('tr', { class: `click ${rev === d.revision ? 'sel' : ''}`, onclick: () => pick(rev, 'values') },
      buttons, ...r.cells.map((v, i) => el('td', { class: t.columns[i].name === 'DESCRIPTION' ? 'wrap' : '', text: v })));
  });
  body.replaceChildren(el('div', { class: 'tablewrap' }, el('table', { class: 'helmrevs' },
    el('thead', {}, el('tr', {}, el('th'), ...t.columns.map((c) => el('th', { text: c.name })))),
    el('tbody', {}, ...rows))));
}

// Install and upgrade: the values are edited in the dialog, then the confirm
// shows the helm command the server will run (values passed on its stdin).
// Returns false, so the dialog stays: it now holds the confirm, or, on an
// error, the form to fix.
async function helmChange(body, label) {
  let command;
  try {
    command = (await post('/api/helm/action', { ...body, preview: true })).message;
  } catch (e) {
    toast(e.message, 'error');
    return false;
  }
  const extra = body.verb === 'upgrade' ? ' The values replace the current ones.' : '';
  confirmAction(`${command}${extra}`, label, async () => {
    toast(`${label === 'Install' ? 'Installing' : 'Upgrading'} ${body.name}…`);
    if (await helmAction(body) && state.drawer && state.drawer.helm && state.drawer.name === body.name) showHelmTab();
  }, body.verb === 'upgrade' ? managedNote({ helm: true, ns: body.ns, name: body.name }) : null);
  return false;
}

function chartSearchDialog(term) {
  const q = el('input', { type: 'text', placeholder: 'search charts (name or description)', value: term, class: 'path' });
  const list = el('div', { class: 'tablewrap' }, el('div', { class: 'muted', text: 'Searching…' }));
  const search = async () => {
    list.replaceChildren(el('div', { class: 'muted', text: 'Searching…' }));
    try {
      const t = await api('/api/helm/charts', { term: q.value.trim() });
      const rows = t.rows.map((r) => el('tr', { class: 'click', onclick: () => { $('modal').close(); installDialog(r.name, r.cells[1]); } },
        ...r.cells.map((v, i) => el('td', { class: i === 3 ? 'wrap' : '', text: v }))));
      list.replaceChildren(el('table', {},
        el('thead', {}, el('tr', {}, ...t.columns.map((c) => el('th', { text: c.name })))),
        el('tbody', {}, ...rows)));
    } catch (e) {
      list.replaceChildren(el('div', { class: 'err', text: e.message }));
    }
  };
  q.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); search(); } });
  modal('Install a chart', el('div', {}, el('div', { class: 'form' }, q, el('button', { class: 'small', text: 'Search', onclick: search })), list), [
    { label: 'Repositories…', run: () => { navigate({ type: 'tool', tool: 'helmrepos' }); } },
    { label: 'Close', primary: true },
  ]);
  search();
}

function installDialog(chart, version) {
  const short = chart.split('/').pop();
  const name = el('input', { type: 'text', value: short });
  const ns = el('input', { type: 'text', value: oneNs() || state.info.namespace || 'default' });
  const ver = el('input', { type: 'text', value: version, class: 'short' });
  const values = el('textarea', { class: 'mono', rows: '18', spellcheck: 'false' });
  values.value = '# loading the chart\'s default values…';
  // Values left as the chart's defaults are sent empty, so the release records no user-supplied values.
  let defaults = null;
  const loadValues = async () => {
    try {
      defaults = (await api('/api/helm/chart-values', { chart, version: ver.value.trim() })).text;
      values.value = defaults;
    } catch (e) {
      defaults = null;
      values.value = `# ${e.message}`;
    }
  };
  ver.addEventListener('change', loadValues);
  loadValues();
  modal(`Install ${chart}`, el('div', {},
    el('div', { class: 'form' }, el('label', {}, 'release ', name), el('label', {}, 'namespace ', ns), el('label', {}, 'version ', ver)),
    el('p', { class: 'muted', text: 'Values (the chart\'s defaults; edit what you need). The namespace is created if missing.' }),
    values), [
    { label: 'Cancel' },
    {
      label: 'Install…',
      primary: true,
      run: () => helmChange({ verb: 'install', ns: ns.value.trim(), name: name.value.trim(), chart, version: ver.value.trim(), values: values.value === defaults ? '' : values.value }, 'Install'),
    },
  ]);
}

async function upgradeDialog(d) {
  let rel;
  try {
    rel = await api('/api/helm/release-chart', { ns: d.ns, name: d.name });
  } catch (e) {
    toast(e.message, 'error');
    return;
  }
  if (/^pending-/.test(rel.status)) {
    toast(`${d.name} has an operation in progress (${rel.status})`, 'error');
    return;
  }
  const chart = el('input', { type: 'text', value: rel.refs.length === 1 ? rel.refs[0] : (rel.refs[0] || rel.chart), class: 'path' });
  const verBox = el('span', {});
  let ver = el('input', { type: 'text', value: rel.version, class: 'short' });
  verBox.append(ver);
  const loadVersions = async () => {
    try {
      const t = await api('/api/helm/versions', { chart: chart.value.trim(), current: rel.version });
      if (!t.rows.length) throw new Error('no versions');
      const sel = el('select', {}, ...t.rows.map((r) => el('option', { value: r.cells[1], text: `${r.cells[1]} (app ${r.cells[2]})${r.cells[3] ? ' · current' : ''}` })));
      // Never preselect another version: a current one the index lacks is added.
      if (!t.rows.some((r) => r.cells[1] === rel.version)) sel.prepend(el('option', { value: rel.version, text: `${rel.version} · current` }));
      sel.value = rel.version;
      ver = sel;
    } catch {
      // Not in a repository (oci://, a path): the version is typed.
      ver = el('input', { type: 'text', value: rel.version, class: 'short' });
    }
    verBox.replaceChildren(ver);
  };
  chart.addEventListener('change', loadVersions);
  loadVersions();
  const values = el('textarea', { class: 'mono', rows: '18', spellcheck: 'false' });
  values.value = rel.values;
  const why = rel.refs.length === 1 ? '' : rel.refs.length ? ` (found in several repositories: ${rel.refs.join(', ')})` : ' (in no added repository: give its reference)';
  modal(`Upgrade ${d.name}`, el('div', {},
    el('div', { class: 'form' }, el('label', {}, 'chart ', chart), el('label', {}, 'version ', verBox)),
    el('p', { class: 'muted', text: `Chart ${rel.chart} ${rel.version}${why}. The values below replace the release's user-supplied values.` }),
    values), [
    { label: 'Cancel' },
    {
      label: 'Upgrade…',
      primary: true,
      run: () => {
        const version = ver.value.trim();
        if (values.value === rel.values && version === rel.version) {
          toast('No change');
          return false;
        }
        return helmChange({ verb: 'upgrade', ns: d.ns, name: d.name, chart: chart.value.trim(), version, values: values.value }, 'Upgrade');
      },
    },
  ]);
}

function repoAddDialog() {
  const name = el('input', { type: 'text', placeholder: 'name' });
  const url = el('input', { type: 'text', placeholder: 'https://…', class: 'path' });
  modal('Add a chart repository', el('div', { class: 'form' }, el('label', {}, 'name ', name), el('label', {}, 'URL ', url)), [
    { label: 'Cancel' },
    { label: 'Add', primary: true, run: () => helmAction({ verb: 'repo-add', name: name.value.trim(), url: url.value.trim() }, 'Added') },
  ]);
}

function repoDialog(name, url) {
  const buttons = [{ label: 'Close', primary: true }];
  if (!state.info.readonly) {
    buttons.unshift({
      label: 'Remove',
      class: 'danger',
      run: () => { confirmAction(`Remove repository ${name}? This runs helm repo remove.`, 'Remove', () => helmAction({ verb: 'repo-remove', name }, 'Removed')); return false; },
    });
  }
  modal(`Repository ${name}`, el('p', { text: url }), buttons);
}

// ---------- logs ----------

// Stop what the drawer's tab streams: logs, and the Metrics tab's refresh.
function stopLogs() {
  if (state.logs && state.logs.source) state.logs.source.close();
  state.logs = null;
  clearInterval(state.chartTimer);
  state.chartTimer = null;
}

async function logsPane(body, d) {
  let containers = [];
  if (d.kind === 'Pod') {
    try {
      const pod = await api('/api/object', { res: d.res, ns: d.ns, name: d.name, view: 'json', quiet: true });
      containers = [...(pod.spec?.initContainers || []), ...(pod.spec?.containers || [])].map((c) => c.name);
    } catch { /* fall back to the default container */ }
  }
  if (left(body, d)) return;
  const opts = d.logOpts || (d.logOpts = { container: '', all: false, previous: false, since: '', ts: false, follow: true, wrap: false, grep: '', pretty: false, jq: '' });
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
  const grep = el('input', { type: 'search', placeholder: 'Filter lines (regex, !not)', value: opts.grep });
  grep.addEventListener('input', () => { opts.grep = grep.value; render(); });
  // The JSON view (pretty JSON, a jq filter) is shaped by the server, as in the terminal UI.
  const jqIn = el('input', { type: 'search', placeholder: 'jq: .msg, select(.level=="error")', value: opts.jq, title: 'A jq filter over each JSON line (enter applies it)' });
  const jqErr = el('div', { class: 'note jqerr' });
  jqIn.addEventListener('change', () => { opts.jq = jqIn.value.trim(); opts.badJq = null; jqErr.textContent = ''; render(); });
  const logs = { lines: [], ended: false, source: null };
  state.logs = logs;

  function shown(line) {
    if (opts.ts) return line;
    const sp = line.indexOf(' ');
    return sp > 0 && /^\d{4}-\d\d-\d\dT/.test(line) ? line.slice(sp + 1) : line;
  }
  // What Copy takes: the lines shown, as in the terminal UI.
  let copyText = '';
  // One /api/jq request at a time, at most a few a second; lines that arrive
  // meanwhile wait for the next. A reply for settings changed since is dropped.
  let shaping = false;
  let again = false;
  // A jq expression the server refused (opts.badJq): shown plain until it is changed.
  // Only a log of several containers or pods tags its lines with [container].
  const tagged = opts.all || d.kind !== 'Pod';
  const jqNow = () => (opts.jq && opts.jq !== opts.badJq ? opts.jq : '');
  const settings = () => JSON.stringify([opts.pretty, jqNow(), opts.grep]);
  async function shapeJson() {
    if (shaping) { again = true; return; }
    shaping = true;
    const asked = settings();
    const jq = jqNow();
    try {
      const out = await post('/api/jq', { lines: logs.lines.map(shown), tagged, pretty: opts.pretty, jq, filter: opts.grep });
      if (state.logs !== logs || asked !== settings()) return;
      if (!opts.badJq) jqErr.textContent = '';
      copyText = out.text;
      pre.textContent = logs.endMsg ? [out.text, `-- ${logs.endMsg} --`].join('\n') : out.text;
      pre.classList.toggle('wrap', opts.wrap);
      if (opts.follow) pre.scrollTop = pre.scrollHeight;
      let count = jq ? `${out.entries} outputs from ${logs.lines.length} lines`
        : opts.grep ? `${out.entries} of ${logs.lines.length} lines` : `${logs.lines.length} lines`;
      if (jq && out.not_json) count += ` · ${out.not_json} not JSON`;
      if (jq && out.errors) count += ` · ${out.errors} errors`;
      status.textContent = `${count}${logs.ended ? ' · ended' : ' · streaming'}`;
    } catch (e) {
      if (state.logs !== logs || asked !== settings()) return;
      jqErr.textContent = e.message;
      // The server refused the expression (wrong, or too slow): show the lines without it.
      // 429: it is only busy with others, so the same one is tried again.
      if (e.status === 429) again = true;
      else if (jq && e.message.startsWith('jq:')) { opts.badJq = jq; again = true; }
    } finally {
      await new Promise((r) => setTimeout(r, 250));
      shaping = false;
      if (again && state.logs === logs) { again = false; render(); }
    }
  }
  function render() {
    if (opts.pretty || jqNow()) return void shapeJson();
    // The same rules as the table filter: a regex, any case, `!` for lines without a match.
    const filter = rowFilter(opts.grep);
    const all = logs.lines.map(shown);
    const lines = filter ? all.filter((l) => filter.hit(l) !== filter.neg) : all;
    copyText = lines.join('\n');
    pre.textContent = logs.endMsg ? [...lines, `-- ${logs.endMsg} --`].join('\n') : copyText;
    pre.classList.toggle('wrap', opts.wrap);
    if (opts.follow) pre.scrollTop = pre.scrollHeight;
    const count = filter ? `${lines.length} of ${all.length} lines` : `${all.length} lines`;
    status.textContent = `${count}${logs.ended ? ' · ended' : ' · streaming'}`;
  }

  body.replaceChildren(
    el('div', { class: 'tools' }, sel, since, grep,
      check('all', 'all containers', true), check('previous', 'previous', true),
      check('ts', 'timestamps'), check('wrap', 'wrap'), check('follow', 'follow'), check('pretty', 'pretty JSON'), jqIn,
      el('span', { class: 'spacer' }), status,
      el('button', { class: 'ghost small', text: 'Copy', onclick: () => copy(copyText) })),
    jqErr,
    pre,
  );

  const src = new EventSource(url('/api/logs', {
    res: d.res, ns: d.ns, name: d.name, container: opts.container, all: opts.all, previous: opts.previous, since: opts.since,
  }));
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
    // Drawn after the lines, so a filter never hides why the stream ended.
    logs.endMsg = msg;
    render();
  };
  src.addEventListener('end', () => finish(''));
  src.addEventListener('failed', (e) => finish(e.data));
  // A dropped connection would make EventSource retry forever; stop instead.
  src.onerror = () => { if (!logs.ended) finish('stream closed'); };
  render();
}

// ---------- xray ----------

const XRAY_KINDS = [['', 'Workloads'], ['Deployment', 'Deployments'], ['StatefulSet', 'StatefulSets'],
  ['DaemonSet', 'DaemonSets'], ['CronJob', 'CronJobs'], ['Job', 'Jobs'], ['Service', 'Services'], ['Pod', 'Pods']];
// Open nodes by path, and every path seen: a new node with problems opens by itself.
// A node opens by itself when its problems begin, unless the user closed it.
const xray = { open: new Set(), closed: new Set(), troubled: new Set(), last: null };

// A node's path: its root's namespace, then kind/name at each level.
function xrayPaths(nodes, parent, fn) {
  for (const n of nodes) {
    const p = `${parent === null ? n.namespace || '' : parent}\u001f${n.kind ? `${n.kind}/${n.name}` : `#${n.status}`}`;
    fn(n, p);
    xrayPaths(n.children, p, fn);
  }
}

function xrayOpenAll(open) {
  if (!xray.last) return;
  xrayPaths(xray.last.roots, null, (n, p) => {
    if (!n.children.length) return;
    if (open) { xray.open.add(p); xray.closed.delete(p); } else { xray.open.delete(p); xray.closed.add(p); }
  });
  $('summary').replaceChildren(...xrayPage(xray.last));
}

function xrayPage(out) {
  xray.last = out;
  const now = new Set();
  const troubled = new Set();
  xrayPaths(out.roots, null, (n, p) => {
    now.add(p);
    if (n.problems > 0) {
      troubled.add(p);
      if (n.children.length && !xray.troubled.has(p) && !xray.closed.has(p)) xray.open.add(p);
    }
  });
  xray.troubled = troubled;
  // Forget the nodes that are gone, so the sets do not grow for ever.
  for (const s of [xray.open, xray.closed]) for (const p of [...s]) if (!now.has(p)) s.delete(p);
  const node = (n, p) => {
    const kids = n.children.length > 0;
    const open = kids && xray.open.has(p);
    const res = n.kind === 'Container' ? resourceOfKind('Pod') : resourceOfKind(n.kind);
    const label = n.kind ? `${n.kind} ${n.name}` : n.status;
    const status = n.kind ? [n.status, n.problems ? `${n.problems} problem${n.problems === 1 ? '' : 's'}` : ''].filter(Boolean).join(' · ') : '';
    const toggle = el('button', { class: 'ghost small xtoggle', text: kids ? (open ? '▾' : '▸') : '', disabled: !kids,
      onclick: () => {
        if (open) { xray.open.delete(p); xray.closed.add(p); } else { xray.open.add(p); xray.closed.delete(p); }
        $('summary').replaceChildren(...xrayPage(xray.last));
      } });
    const name = res && n.kind !== 'Namespace'
      ? el('a', { href: '#', text: label, onclick: (e) => {
        e.preventDefault();
        if (n.kind === 'Container') openDetail({ res: res.name, ns: n.namespace || '', name: n.pod, tab: 'logs' });
        else openDetail({ res: res.name, ns: n.namespace || '', name: n.name });
      } })
      : el('span', { text: label });
    const row = el('div', { class: 'xrow' }, toggle, el('span', { class: `xdot ${n.health}`, text: '●' }), name,
      el('span', { class: `xstatus ${n.health}`, text: status }));
    const box = el('div', { class: 'xnode' }, row);
    if (open) {
      const sub = el('div', { class: 'xkids' });
      for (const c of n.children) sub.append(node(c, `${p}\u001f${c.kind ? `${c.kind}/${c.name}` : `#${c.status}`}`));
      box.append(sub);
    }
    return box;
  };
  const tree = el('div', { class: 'xtree' }, ...out.roots.map((r) => node(r, `${r.namespace || ''}\u001f${r.kind ? `${r.kind}/${r.name}` : `#${r.status}`}`)));
  const notes = [el('div', { class: 'note', text: 'Workloads down to their pods and containers, the ConfigMaps, Secrets and PVCs they use, and the Services and Ingresses that reach them. Branches with problems open by themselves; click a node to open it.' })];
  if (out.no_access.length) notes.push(el('div', { class: 'note', text: `Not listed (no access): ${out.no_access.join(', ')}` }));
  if (!out.roots.length) notes.push(el('div', { class: 'note', text: 'Nothing here.' }));
  return [...notes, tree];
}

// ---------- overview & pulses ----------

function bar(pct) {
  const v = pct == null ? 0 : Math.max(0, Math.min(100, pct));
  const cls = pct == null ? '' : v >= 90 ? 'bad' : v >= 75 ? 'warn' : 'ok';
  const fill = el('span', { class: `fill ${cls}` });
  fill.style.width = `${v}%`;
  return el('span', { class: 'meter' }, fill);
}

function usageLine(label, u) {
  if (!u) return null;
  return el('div', { class: 'uline' }, el('span', { class: 'k', text: label }), bar(u.pct),
    el('span', { class: 'muted small', text: `${u.used} / ${u.total}${u.pct == null ? '' : ` · ${Math.round(u.pct)}%`}` }));
}

function overviewSummary(o) {
  const h = o.health;
  const c = o.cluster;
  const gradeClass = h.grade === 'A' || h.grade === 'B' ? 'ok' : h.grade === 'C' ? 'warn' : 'bad';
  const health = el('div', { class: 'card wide' },
    el('div', { class: 'k', text: `Health · ${state.ns === 'all' ? 'all namespaces' : state.ns}` }),
    el('div', { class: 'row' },
      el('span', { class: `grade ${gradeClass}`, text: h.grade }),
      el('span', { class: 'v', text: `${Math.round(h.score)}%` }),
      el('span', { class: 'bad-text', text: `${h.errors} errors` }),
      el('span', { class: 'warn-text', text: `${h.warnings} warnings` })),
    ...(h.weakest.length ? h.weakest.map((k) => el('div', { class: 'uline' },
      el('span', { class: 'k', text: k.kind }), bar(k.score),
      el('span', { class: 'muted small', text: `${Math.round(k.score)}% · ${k.error}E ${k.warn}W` })))
      : [el('div', { class: 'ok-text', text: 'every kind scores 100%' })]));
  const cluster = el('div', { class: 'card wide' },
    el('div', { class: 'k', text: `Cluster · ${state.info.context}` }),
    el('div', { class: 'row' },
      el('span', { class: 'v', text: c.nodes }), el('span', { class: 'muted', text: 'nodes' }),
      c.not_ready ? el('span', { class: 'bad-text', text: `${c.not_ready} not ready` }) : el('span', { class: 'ok-text', text: 'all ready' })),
    el('div', { class: 'row' },
      el('span', { class: 'v', text: c.pods }), el('span', { class: 'muted', text: 'pods' }),
      c.failing_pods ? el('span', { class: 'bad-text', text: `${c.failing_pods} failing` }) : el('span', { class: 'ok-text', text: 'none failing' })),
    c.usage.error ? el('div', { class: 'muted small', text: c.usage.error }) : null,
    usageLine('CPU', c.usage.cpu), usageLine('MEM', c.usage.mem));
  const cost = el('div', { class: 'card' },
    el('div', { class: 'k', text: 'Cost / month' }),
    el('div', { class: 'v', text: o.cost.total }),
    el('div', { class: 'muted small', text: o.cost.idle ? `${o.cost.idle} requested but idle` : '' }),
    el('div', { class: 'muted small', text: o.cost.basis }),
    el('button', { class: 'ghost small', text: 'Cost report', onclick: () => navigate({ type: 'tool', tool: 'cost' }) }));
  const out = [health, cluster, cost];
  if (o.nodes.length) {
    out.push(el('div', { class: 'card full' }, el('div', { class: 'k', text: 'Nodes' }),
      ...o.nodes.map((n) => el('div', { class: 'nodeline' },
        el('span', { class: 'name', text: n.name }), usageLine('CPU', n.cpu), usageLine('MEM', n.mem)))));
  }
  out.push(el('div', { class: 'note', text: 'Problems (errors and warnings from the doctor scan); click one to open its object.' }));
  return out;
}

// A sparkline of numbers, as an SVG built from DOM nodes.
function spark(values, cls) {
  const NS = 'http://www.w3.org/2000/svg';
  const w = 160;
  const h = 32;
  const svg = document.createElementNS(NS, 'svg');
  svg.setAttribute('viewBox', `0 0 ${w} ${h}`);
  svg.setAttribute('class', `spark ${cls}`);
  if (values.length > 1) {
    const max = Math.max(1, ...values);
    // Right-aligned: the newest sample at the right edge, 30 samples wide at least.
    const span = Math.max(values.length - 1, 29);
    const x0 = (span - (values.length - 1)) / span;
    const pts = values.map((v, i) => `${(x0 + i / span) * w},${h - 2 - (v / max) * (h - 4)}`);
    const line = document.createElementNS(NS, 'polyline');
    line.setAttribute('points', pts.join(' '));
    svg.append(line);
  }
  return svg;
}

function pulsesSummary() {
  const samples = state.pulses;
  const last = samples[samples.length - 1];
  const out = last.kinds.map((k, i) => {
    const trend = samples.map((s) => (s.kinds[i].total == null ? 0 : s.kinds[i].total - s.kinds[i].ok));
    if (k.total == null) {
      return el('div', { class: 'card pulse' }, el('div', { class: 'k', text: k.title }), el('div', { class: 'muted', text: 'not allowed' }));
    }
    const faults = k.total - k.ok;
    const cls = faults ? 'bad' : 'ok';
    const r = state.resources.find((x) => x.plural === k.res);
    return el('div', { class: `card pulse ${cls}`, title: 'Open the list', onclick: () => r && navigate({ type: 'res', res: r.name }) },
      el('div', { class: 'k', text: k.title }),
      el('div', { class: 'row' }, el('span', { class: 'v', text: `${k.ok}/${k.total}` }),
        el('span', { class: faults ? 'bad-text' : 'ok-text', text: faults ? `${faults} ${k.title === 'Events' ? 'recent warnings' : 'faulty'}` : 'all healthy' })),
      spark(trend, cls));
  });
  if (last.usage) {
    const cpu = samples.map((s) => (s.usage ? s.usage.cpu || 0 : 0));
    const mem = samples.map((s) => (s.usage ? s.usage.mem || 0 : 0));
    out.push(el('div', { class: 'card pulse' }, el('div', { class: 'k', text: 'Cluster CPU' }),
      el('div', { class: 'v', text: `${Math.round(last.usage.cpu ?? 0)}%` }), spark(cpu.map((v) => v), 'cpu')));
    out.push(el('div', { class: 'card pulse' }, el('div', { class: 'k', text: 'Cluster MEM' }),
      el('div', { class: 'v', text: `${Math.round(last.usage.mem ?? 0)}%` }), spark(mem, 'cpu')));
  }
  out.push(el('div', { class: 'note', text: `Sampled every 5s · ${samples.length} samples · trend lines show faults (CPU/MEM: percent used)` }));
  return out;
}

// ---------- port-forwards ----------

function forwardsTable(list) {
  const columns = ['TARGET', 'NAMESPACE', 'POD', 'LOCAL', 'REMOTE', 'STARTED', 'ERRORS'].map((name) => ({ name, priority: 0 }));
  const rows = list.map((f) => ({
    name: String(f.id),
    namespace: f.ns,
    forward: f,
    cells: [f.target, f.ns, f.pod, `127.0.0.1:${f.local}`, String(f.remote), new Date(f.started).toLocaleTimeString(), String(f.errors.length)],
  }));
  return { columns, rows };
}

function forwardLink(f) {
  // Built from numbers only.
  // The other loopback name than the page's own: a browser sends this page's
  // cookie (its token) to every port of the same host name, and the forwarded
  // app must not get it.
  const host = location.hostname === 'localhost' ? '127.0.0.1' : 'localhost';
  const url = `http://${host}:${Number(f.local)}/`;
  return el('a', { href: url, target: '_blank', rel: 'noopener noreferrer', text: url });
}

function startForwardDialog(d) {
  const input = el('input', { type: 'text', placeholder: '8080:80, :9090 (empty: annotation or first port)', size: '42' });
  modal(`Port-forward ${d.kind} ${d.ns}/${d.name}`, el('div', {},
    el('p', { text: 'Ports as LOCAL:REMOTE; :REMOTE picks a free local port. Empty uses the podlight.io/port-forwards annotation, else the first port.' }),
    el('p', {}, input)), [
    { label: 'Cancel' },
    {
      label: 'Forward',
      primary: true,
      run: async () => {
        try {
          const started = await post('/api/forward', { res: d.res, ns: d.ns, name: d.name, ports: input.value });
          setTimeout(() => modal('Port-forward started', el('div', {}, ...started.map((f) =>
            el('p', {}, `${f.target} :${f.remote} → `, forwardLink(f))),
          el('p', { class: 'muted', text: 'It runs until you stop it on the Port-forwards page, or the web UI stops.' }))), 0);
          if (state.view.tool === 'forwards') load(true);
        } catch (e) {
          toast(e.message, 'error');
          return false;
        }
        return true;
      },
    },
  ]);
}

function forwardDialog(f) {
  const n = el('input', { type: 'number', min: '1', value: '200' });
  const c = el('input', { type: 'number', min: '1', value: '10' });
  const m = el('select', {}, ...['GET', 'HEAD', 'POST'].map((x) => el('option', { value: x, text: x })));
  const p = el('input', { type: 'text', value: '/', size: '24' });
  const out = el('pre', { class: 'text bench', hidden: true });
  const body = el('div', {},
    el('p', {}, `${f.target} (pod ${f.pod}) :${f.remote} → `, forwardLink(f)),
    f.errors.length ? el('pre', { class: 'text bench', text: f.errors.join('\n') }) : null,
    el('h4', { text: 'HTTP benchmark' }),
    el('div', { class: 'form' }, el('label', {}, 'requests ', n), el('label', {}, 'concurrency ', c), el('label', {}, 'method ', m), el('label', {}, 'path ', p)),
    out);
  modal(`Port-forward ${f.target}`, body, [
    {
      label: 'Stop',
      class: 'danger',
      run: async () => {
        try {
          toast((await post('/api/forward/stop', { id: f.id })).message, 'ok');
          load(true);
        } catch (e) {
          toast(e.message, 'error');
        }
      },
    },
    {
      label: 'Run benchmark',
      run: async () => {
        out.hidden = false;
        out.textContent = 'Running…';
        try {
          const r = await post('/api/bench', { id: f.id, requests: Number(n.value), concurrency: Number(c.value), method: m.value, path: p.value });
          out.textContent = r.report;
        } catch (e) {
          out.textContent = e.message;
        }
        return false;
      },
    },
    { label: 'Close', primary: true },
  ]);
}

// ---------- terminal ----------

function stopTerm() {
  const t = state.term;
  if (!t) return;
  state.term = null;
  if (t.observer) t.observer.disconnect();
  if (t.ws && t.ws.readyState <= 1) t.ws.close();
  if (t.xterm) t.xterm.dispose();
}

async function termPane(body, d) {
  let containers = [];
  try {
    const pod = await api('/api/object', { res: d.res, ns: d.ns, name: d.name, view: 'json', quiet: true });
    containers = (pod.spec?.containers || []).map((c) => c.name);
  } catch { /* the server picks the default container */ }
  if (left(body, d)) return;
  const o = d.termOpts || (d.termOpts = { mode: 'shell', container: '', image: '' });
  const sel = el('select', { onchange: (e) => { o.container = e.target.value; } },
    el('option', { value: '', text: 'default container' }),
    ...containers.map((c) => el('option', { value: c, text: c, selected: c === o.container })));
  const defaultImage = state.info?.debug_image || 'busybox:1.37';
  const image = el('input', { type: 'text', placeholder: `debug image (${defaultImage})`, value: o.image, size: '22' });
  image.addEventListener('input', () => { o.image = image.value; });
  image.hidden = o.mode !== 'debug';
  const modes = el('span', { class: 'seg' }, ...[['shell', 'Shell'], ['attach', 'Attach'], ['debug', 'Debug']].map(([m, label]) =>
    el('button', { class: o.mode === m ? 'on' : '', text: label, onclick: (e) => {
      o.mode = m;
      modes.querySelectorAll('button').forEach((b) => b.classList.toggle('on', b === e.target));
      image.hidden = m !== 'debug';
    } })));
  const status = el('span', { class: 'muted small' });
  const screen = el('div', { class: 'term' });
  const connect = el('button', { class: 'small', text: 'Connect', onclick: () => {
    if (o.mode === 'debug') {
      confirmAction(`Add an ephemeral debug container (${o.image.trim() || defaultImage}) to ${d.name}? It stays in the pod until the pod is replaced.`, 'Add and attach', () => open());
    } else {
      open();
    }
  } });
  const disconnect = el('button', { class: 'ghost small', text: 'Disconnect', hidden: true, onclick: () => stopTerm() });
  body.replaceChildren(el('div', { class: 'tools' }, modes, sel, image, connect, disconnect, el('span', { class: 'spacer' }), status), screen);
  if (typeof Terminal === 'undefined') {
    screen.append(el('div', { class: 'err', text: 'The terminal library did not load.' }));
    connect.disabled = true;
    return;
  }

  function open() {
    stopTerm();
    screen.replaceChildren();
    const xterm = new Terminal({ cursorBlink: true, fontSize: 13, fontFamily: 'ui-monospace, SFMono-Regular, Menlo, monospace', theme: { background: '#0b0f14' }, scrollback: 5000 });
    const fit = new FitAddon.FitAddon();
    xterm.loadAddon(fit);
    xterm.open(screen);
    fit.fit();
    const path = url('/api/term', { mode: o.mode, ns: d.ns, pod: d.name, container: o.container, image: o.mode === 'debug' ? o.image : '' });
    const ws = new WebSocket(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}${path}`);
    ws.binaryType = 'arraybuffer';
    const t = { ws, xterm, observer: null };
    state.term = t;
    const sendSize = () => { if (ws.readyState === 1) ws.send(JSON.stringify({ t: 'resize', cols: xterm.cols, rows: xterm.rows })); };
    t.observer = new ResizeObserver(() => { try { fit.fit(); } catch { /* hidden */ } });
    t.observer.observe(screen);
    xterm.onResize(sendSize);
    xterm.onData((data) => { if (ws.readyState === 1) ws.send(JSON.stringify({ t: 'in', d: data })); });
    status.textContent = 'connecting…';
    connect.hidden = true;
    disconnect.hidden = false;
    ws.onopen = () => { status.textContent = `${o.mode} · connected`; sendSize(); xterm.focus(); };
    ws.onmessage = (e) => {
      if (typeof e.data === 'string') {
        const m = JSON.parse(e.data);
        xterm.write(`\r\n\x1b[2m-- ${m.msg} --\x1b[0m\r\n`);
        if (m.t !== 'info') status.textContent = m.msg;
      } else {
        xterm.write(new Uint8Array(e.data));
      }
    };
    ws.onclose = () => {
      if (status.textContent.endsWith('connected') || status.textContent === 'connecting…') status.textContent = 'closed';
      connect.hidden = false;
      disconnect.hidden = true;
    };
  }
}

// ---------- explain (ctrl-k) ----------

async function explain() {
  const v = state.view;
  const d = state.drawer;
  let params;
  if (d && d.local) {
    params = { what: 'local', verb: d.tab === 'diff' ? 'diff' : d.tab === 'build' ? 'build' : 'apply', path: d.path };
  } else if (d && d.tab === 'rbac') {
    params = { what: 'rbac', ...rbacParams(d) };
  } else if (d && d.helm && d.tab === 'diff') {
    params = { what: 'diff', kind: 'helm', ns: d.ns, name: d.name, to: d.diffTo, part: d.diffPart };
  } else if (d && d.helm) {
    params = d.tab === 'history'
      ? { what: 'helm', view: 'history', ns: d.ns, name: d.name }
      : { what: 'helm', view: 'text', ns: d.ns, name: d.name, revision: d.revision, part: d.tab };
  } else if (d && d.tab === 'why') {
    params = { what: 'why', kind: d.kind, ns: d.ns, name: d.name };
  } else if (d && d.tab === 'timeline') {
    params = { what: 'timeline', ...timelineParams(d) };
  } else if (d && d.tab === 'network') {
    params = { what: 'netpol', ns: d.ns, name: d.name };
  } else if (d && d.tab === 'revisions') {
    params = { what: 'diff', kind: d.kind.toLowerCase(), ns: d.ns, name: d.name, ...(d.diffOpts || {}) };
  } else if (d && d.tab === 'terminal') {
    const o = d.termOpts || {};
    params = { what: 'term', ns: d.ns, name: d.name, mode: o.mode || 'shell', container: o.container, image: o.image };
  } else if (d && d.tab !== 'events') {
    const lo = d.logOpts;
    params = { what: d.tab, res: d.res, ns: d.ns, name: d.name, ...(d.tab === 'logs' && lo ? { ...lo, jq: lo.jq === lo.badJq ? '' : lo.jq } : {}) };
    if (d.tab === 'files' && d.fileOpts) Object.assign(params, { container: d.fileOpts.container, path: d.fileOpts.path });
    if (d.tab === 'metrics') Object.assign(params, { kind: d.kind === 'Node' ? 'node' : 'pod' });
    delete params.ts; delete params.follow; delete params.wrap; delete params.grep;
  } else if (d) {
    params = { what: 'events', ns: d.ns, kind: d.kind, name: d.name };
  } else if (v.type === 'res') {
    const r = selectedRow();
    params = { what: 'list', res: v.res, ns: nsParam(), name: r ? r.name : '', live: state.live ? '1' : '' };
    if (r && r.namespace) params.ns = r.namespace;
  } else {
    params = { what: v.tool, ns: nsParam(), warnings: state.extra.warnings };
    if (v.tool === 'timeline') params.window = state.extra.since || '';
    if (v.tool === 'rightsize') Object.assign(params, { window: state.extra.window || '', source: state.extra.rsSource || '' });
    if (v.tool === 'whocan') params = { what: 'rbac', view: 'who-can', verb: state.extra.verb, resource: state.extra.resource, ns: nsParam() };
    if (v.tool === 'local') params = { what: 'local', verb: 'apply', path: state.extra.dir };
    if (v.tool === 'config') params = { what: 'config' };
    if (v.tool === 'helmrepos') params = { what: 'helm', view: 'repos' };
  }
  await showExplain(params);
}

async function showExplain(params) {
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
    ['/', 'filter rows: a regex, any case (\\b0/\\d+); !text for rows without a match'],
    ['j / k, ↓ / ↑', 'move the selection'],
    ['enter', 'open the selected row'],
    ['esc', 'close the panel or dialog, clear the filter'],
    ['r', 'refresh'],
    ['w', 'wide: every column the API server offers'],
    ['ctrl-k', 'how this view gets its data: the kubectl command'],
    ['g then o / p / d / s / e / f / h', 'go to overview / pods / deployments / services / events / port-forwards / helm'],
    ['?', 'this help'],
    ['theme [name]', 'in Find a resource: open the theme picker, or use and save a theme (e.g. theme nord)'],
    ['pods a,b', 'in Find a resource (or several… in Namespace): list several namespaces together'],
  ];
  const body = el('div', { class: 'help' },
    el('p', { text: 'The web UI talks to the same API as the terminal UI, through a server on 127.0.0.1 that only answers requests carrying its token.' }),
    el('h4', { text: 'Keys' }),
    el('dl', { class: 'keys' }, ...keys.flatMap(([k, d]) => [el('dt', { text: k }), el('dd', { text: d })])),
    el('h4', { text: 'Views' }),
    el('dl', { class: 'keys' },
      el('dt', { text: 'Resources' }), el('dd', { text: 'any kind the cluster serves, CRDs included; click a row for YAML, describe, events and logs' }),
      el('dt', { text: 'Columns' }), el('dd', { text: 'Columns… on a list picks and orders its columns, saved as columns: in the config file (the terminal UI\'s O); Reset goes back to kubectl\'s columns; allowed in read-only mode' }),
      el('dt', { text: 'Overview' }), el('dd', { text: 'health grade, cluster usage, nodes, cost and the problems to fix (the home page)' }),
      el('dt', { text: 'Pulses' }), el('dd', { text: 'live health per kind with fault trends, every 5 seconds' }),
      el('dt', { text: 'Xray' }), el('dd', { text: 'every workload of a namespace as a tree down to pods, containers and what they use, colored by health; broken branches open by themselves; click a node to open it; every 5 seconds' }),
      el('dt', { text: 'Actions' }), el('dd', { text: 'restart, scale and delete in the panel; More… has rollback, set image, resources, cordon/drain, CronJob trigger/suspend, force finalize and a ServiceAccount kubeconfig. Each confirm shows the kubectl command (hidden in read-only mode)' }),
      el('dt', { text: 'Edit' }), el('dd', { text: 'edit an object\'s YAML and save it; a change made meanwhile is refused' }),
      el('dt', { text: 'Files' }), el('dd', { text: 'a pod\'s Files tab downloads or uploads a file of a container' }),
      el('dt', { text: 'Data' }), el('dd', { text: 'a ConfigMap\'s or Secret\'s keys and values (a Secret\'s base64-decoded): edit, add or delete keys, then Save… sends only the changed keys; a change made meanwhile is refused (read-only in read-only mode)' }),
      el('dt', { text: 'Terminal' }), el('dd', { text: 'a pod\'s Terminal tab: shell, attach, or an ephemeral debug container (not in read-only mode)' }),
      el('dt', { text: 'Port-forwards' }), el('dd', { text: 'Port-forward on a pod or service; the Port-forwards page opens, benchmarks and stops them' }),
      el('dt', { text: 'Network' }), el('dd', { text: 'a pod\'s Network tab: the NetworkPolicies that select it, ingress and egress, with their rules; the NetworkPolicies list has a Reach form (pod A, pod B, port) that says whether A may reach B, worked out from the policies' }),
      el('dt', { text: 'Relations' }), el('dd', { text: 'an object\'s Relations tab: its owner, the pods that use a config, secret, claim or service account, and the xray tree of a workload' }),
      el('dt', { text: 'Right-size' }), el('dd', { text: 'CPU and memory requests suggested from measured usage (Prometheus over a window, else metrics-server sampled every 15 s while the page is open); click a row, then Apply… opens the CPU/memory form with the suggestion (not in read-only mode)' }),
      el('dt', { text: 'Deprecated APIs' }), el('dd', { text: 'before an upgrade: what the next Kubernetes (or the version given) removes that Helm releases, last-applied configuration or API clients still use; click a row for the release or the object' }),
      el('dt', { text: 'Helm releases' }), el('dd', { text: 'releases read from helm\'s storage Secrets: history, values, manifest; rollback, uninstall, Edit values / upgrade and Install chart… run helm (not in read-only mode)' }),
      el('dt', { text: 'Helm repositories' }), el('dd', { text: 'the chart repositories helm knows: add, remove (not in read-only mode) and update their indexes' }),
      el('dt', { text: 'Theme' }), el('dd', { text: 'the Config page\'s theme picker, and its samples of every theme (click one), shows a theme at once and saves it as theme: in the config file (the terminal UI\'s :theme uses the same file); allowed in read-only mode' }),
      el('dt', { text: 'Config' }), el('dd', { text: 'the config file: aliases (type one in Find a resource, Enter), hotkeys, plugins (Plugins… in the panel, or their key on a row), theme and skin colours, and columns; the Config page shows and edits it' }),
      el('dt', { text: 'RBAC' }), el('dd', { text: 'a role\'s Rules, a binding\'s Subjects, a ServiceAccount\'s Policies; Who can lists the subjects allowed a verb on a resource' }),
      el('dt', { text: 'Vulns' }), el('dd', { text: 'scan a workload\'s images with trivy or grype on this machine' }),
      el('dt', { text: 'Manifests' }), el('dd', { text: 'browse .yaml/.json files under the directory podlight started in (not hidden ones), diff or apply them with kubectl, or start from a template' }),
      el('dt', { text: 'Metrics' }), el('dd', { text: 'live CPU/MEM columns on pods and nodes; a pod or node\'s Metrics tab charts the last 15 minutes with requests, limits or allocatable; Cluster metrics charts the whole cluster' }),
      el('dt', { text: 'History' }), el('dd', { text: 'Prometheus charts (CPU, memory, network) of a pod, workload, namespace or node over 30m to 7d' }),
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
      const text = $('resFilter').value.trim();
      const first = document.querySelector('.side li');
      // An alias or a command with arguments runs as in the terminal's `:`; else the first match.
      if (text && (state.config.aliases[text.split(/\s+/)[0]] || /\s/.test(text) || !first)) {
        if (runCommand(text)) { $('resFilter').value = ''; renderSide(); }
      } else if (first) first.click();
    }
  });
  $('filter').addEventListener('input', renderTable);
  $('wide').addEventListener('change', renderTable);
  $('refresh').addEventListener('click', () => { freshLoad = true; load(false); });
  // A hidden tab stops its stream (as it stops polling) and lists again when shown.
  document.addEventListener('visibilitychange', () => {
    // Only a stream hiding stopped comes back: a page that polls on purpose stays polling.
    if (document.hidden) {
      if (state.live) state.resumeLive = true;
      stopLive();
    } else if (state.resumeLive) {
      state.resumeLive = false;
      if ($('auto').checked && state.view?.type === 'res') load(false);
    }
  });
  $('auto').addEventListener('change', () => {
    if (!$('auto').checked) stopLive();
    else if (state.view?.type === 'res') startLive(state.view);
  });
  $('explainBtn').addEventListener('click', explain);
  $('helpBtn').addEventListener('click', help);
  $('dclose').addEventListener('click', closeDetail);
  $('ns').addEventListener('change', (e) => {
    if (e.target.value === '__several') {
      severalNsDialog();
      return;
    }
    state.ns = e.target.value;
    state.pulses = [];
    writeHash();
    closeDetail();
    load(false);
  });
  $('ctxManage').addEventListener('click', manageContexts);
  $('ctx').addEventListener('change', async (e) => {
    const name = e.target.value;
    $('empty').textContent = `Switching to ${name}…`;
    state.switching = true;
    try {
      await post('/api/context', { name });
      await showContext();
    } catch (err) {
      toast(err.message, 'error');
      e.target.value = state.info.context;
    } finally {
      state.switching = false;
    }
  });
  window.addEventListener('hashchange', () => {
    const h = parseHash();
    if (h.ns && h.ns !== state.ns) {
      state.ns = h.ns;
      showNs();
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
    if (typing) return;
    // Hotkeys and plugin keys from the config come before the built-in keys, as in the terminal.
    if (!goPrefix && configKey(e)) { e.preventDefault(); return; }
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    if (goPrefix) {
      goPrefix = false;
      const to = { p: 'pods', d: 'deployments.apps', s: 'services', n: 'nodes' }[e.key];
      if (to) navigate({ type: 'res', res: to });
      else if (e.key === 'e') navigate({ type: 'tool', tool: 'events' });
      else if (e.key === 'o') navigate({ type: 'tool', tool: 'overview' });
      else if (e.key === 'f') navigate({ type: 'tool', tool: 'forwards' });
      else if (e.key === 'h') navigate({ type: 'tool', tool: 'helm' });
      return;
    }
    switch (e.key) {
      case '/': e.preventDefault(); $('filter').focus(); break;
      case '?': help(); break;
      case 'r': freshLoad = true; load(false); break;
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
    const cheap = v && (v.type === 'res' || ['events', 'history', 'pulses', 'xray', 'forwards', 'metrics'].includes(v.tool));
    // A watched list needs no poll.
    if ($('auto').checked && cheap && !document.hidden && !state.live) load(true);
    // Right-size from metrics-server: the server samples while the page asks.
    if (v && v.tool === 'rightsize' && state.extra.rsSource === 'metrics-server' && !document.hidden
      && Date.now() - (state.extra.rsAt || 0) >= 15000) { state.extra.rsAt = Date.now(); load(true); }
  }, REFRESH_MS);
}

boot();

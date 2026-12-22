/* global matcher, uniqueSlugs, searchIndex, hlCode */
// The active provider's payload and everything computed from it, replaced
// whole by `loadSource`: nothing derived from one provider can outlive it.
// Null until the first payload lands; #app is inert until then, so no
// handler below runs without one.
//   src       provider id
//   projects  index.json's projects, each with a unique `slug`
//   sessions  every session as {p, s, pi, si}, in index.json order — the
//             order search postings count in
//   models    model names, sorted
//   postings  search word → positions into `sessions`
//   words     the postings' words, sorted for prefix lookup
//   daily     per-day rollup: {p:[projects], m:[models], d:[days],
//             rows:[[day, project, model, in, out, cr, cw, cost], ...]}
//   agg       last dashboard aggregation, see computeDashAgg
let data = null;

// Where the user is. `cp`/`cs` are positions of the project and session in
// hand, null when there is none; the dashboard's scope is whatever they name.
let view = 'projects',
  cp = null,
  cs = null,
  // The search box. Two characters or more is a global search, except in a
  // transcript, which it narrows.
  q = '',
  // The {view, cp, cs, q} an open session was opened from, for `goBack`.
  from = null,
  sel = -1;
// The open session's messages, null `msgs` until they arrive. `groups` are
// what the view shows, in order, of which the first `drawn` are in the DOM.
let transcript = null;

// Pixels per j/k press in the scrolling views. The TUI advances three
// terminal rows per press (`move_down`), so this is three rendered lines
// at the message body's line-height — close enough that muscle memory
// carries between the two surfaces, and cheaper than measuring the
// computed line-height on every keypress.
const SCROLL_STEP = 66;
// Short label per MessageKind, used by both the filter buttons and the
// message-group tag. One map so the two can't drift into calling the
// same kind different things on the same screen. The order groups the
// primaries first and parks the two "noise" kinds together at the end.
const KIND_LABELS = Object.freeze({
  User: 'user',
  Assistant: 'ai',
  ToolUse: 'tool',
  Thinking: 'think',
  ToolResult: 'result',
  System: 'sys',
});
const KINDS = Object.keys(KIND_LABELS);
const hiddenKinds = new Set();
let detail = 'high',
  compact = false,
  dateFrom = '',
  dateTo = '',
  histMode = 'day',
  histLog = true,
  pieMode = 'model';
function setPieMode(m) {
  pieMode = m;
  render();
}
// Multi-select model filter: empty Set = "all models" (no filtering).
// Toggling via the dropdown adds/removes; clicking a model name elsewhere
// (row, pie slice) drills in to just that one. Reset clears the Set.
const modelFilters = new Set();
// Per-view sort state: every list view (projects, sessions, search,
// dashboard sub-tables) keeps its own (col, desc) so navigating away
// and back doesn't lose the user's chosen ordering. Default for time
// columns is descending ("most recent first"), descending for cost,
// ascending for identity (alphabetic).
// Defaults are kept frozen and reapplied (deep-copied) by resetAll.
const SORT_DEFAULTS = Object.freeze({
  projects: { col: 'date', desc: true },
  sessions: { col: 'date', desc: true },
  search: { col: 'date', desc: true },
  dashByModel: { col: 'cost', desc: true },
  dashBySession: { col: 'cost', desc: true },
  dashByProject: { col: 'cost', desc: true },
  // Session message viewer: default date-ascending (chronological,
  // matching the source JSONL). Click a header to re-sort by who/tokens.
  messages: { col: 'date', desc: false },
});
// Rows a table draws before its "more" chip, which adds as many again.
// Thousands of rows take longer to lay out than a keystroke may.
const ROW_LIMITS = Object.freeze({
  projects: 200,
  sessions: 200,
  search: 200,
  dashBySession: 12,
  dashByProject: 12,
  dashByModel: Infinity,
});
const sortState = freshSortState();
const rowLimit = { ...ROW_LIMITS };
function freshSortState() {
  const o = {};
  for (const k of Object.keys(SORT_DEFAULTS)) o[k] = { ...SORT_DEFAULTS[k] };
  return o;
}
// Tracks the view the previous render() painted so filter-only
// re-renders (same view) can preserve scroll instead of snapping to top.
let lastRenderedView = null;
function setHistMode(m) {
  histMode = m;
  render();
}
function toggleHistLog() {
  histLog = !histLog;
  render();
}
const $ = (s) => document.querySelector(s);
const M = $('#main'),
  S = $('#search'),
  B = $('#back'),
  DF = $('#dfrom'),
  DT = $('#dto'),
  BT = $('#btt'),
  MF = $('#mfilt'),
  SF = $('#sfilt'),
  CP = $('#crumb-p'),
  CS = $('#crumb-s');

// ── Provider selection ──
//
// The bundle ships one payload per provider under /{id}/. SRC_DEFAULT is
// the provider `ccaudit web` was invoked for: the app opens on it and
// `reset` returns to it, so switching in the browser never loses the
// entry point chosen on the command line. A non-default choice rides in
// the URL as ?src=<id>, so a pasted link to a Codex session still lands
// on Codex rather than resolving its slug against Claude Code's tree.
let SOURCES = [],
  SRC_DEFAULT = '',
  loadSeq = 0;
function knownSource(id) {
  return SOURCES.some((s) => s.id === id);
}
function srcLabel(id) {
  const e = SOURCES.find((s) => s.id === id);
  return e ? e.label : id;
}
// Absolute path: the SPA router puts us at arbitrary URLs, and a relative
// one would resolve against e.g. /p/foo/s/ instead of the site root.
async function fetchJson(src, name) {
  const r = await fetch('/' + src + '/' + name);
  if (!r.ok) throw new Error(r.status + ' for ' + r.url);
  return r.json();
}

// Make `id` the active provider. The outgoing one stays whole and usable
// until the new payload lands. False if it never does, or if a later call
// has asked for another provider by then.
async function loadSource(id) {
  const seq = ++loadSeq;
  if (data && data.src === id) return true;
  try {
    const [index, search] = await Promise.all([
      fetchJson(id, 'index.json'),
      fetchJson(id, 'search.json'),
    ]);
    if (seq !== loadSeq) return false;
    data = buildData(id, index, search);
  } catch (e) {
    if (seq === loadSeq) M.innerHTML = errorState('failed to load ' + srcLabel(id), String(e));
    return false;
  }
  for (const m of modelFilters) if (!data.models.includes(m)) modelFilters.delete(m);
  renderModelDrop();
  renderSourceDrop();
  return true;
}
function buildData(src, index, search) {
  const projects = index.projects;
  const slugs = uniqueSlugs(projects.map((p) => p.name));
  projects.forEach((p, pi) => (p.slug = slugs[pi]));
  const sessions = projects.flatMap((p, pi) => p.sessions.map((s, si) => ({ p, s, pi, si })));
  return {
    src,
    projects,
    sessions,
    models: [...new Set(sessions.map(({ s }) => modelOf(s)))].sort(),
    postings: search.w,
    words: Object.keys(search.w).sort(),
    daily: index.daily,
    agg: null,
  };
}
function modelOf(s) {
  return s.model || 'unknown';
}

// The manifest names the provider to open on, so it comes first.
$('#app').inert = true;
fetch('/sources.json')
  .then((r) => r.json())
  .then((man) => {
    SOURCES = man.sources || [];
    SRC_DEFAULT = man.default;
    return route();
  })
  .catch((e) => {
    M.innerHTML = errorState('failed to load index', String(e));
  });

// Switch providers. Positions are payload-local, so there is no meaningful
// "same place" to land on in the other provider's tree. Filters (date,
// model, search) are kept: they describe what the user is looking for,
// not which log directory it lives in.
async function setSource(id) {
  const switching = id !== data.src;
  if (!(await loadSource(id))) return;
  if (switching) {
    cp = cs = from = null;
    sel = -1;
    view = q.length >= 2 ? 'search' : 'projects';
  }
  render();
}

// ── URL routing ──
//
// URLs identify projects by slug and sessions by id, so a pasted link
// reads like the thing it points at (e.g. `/p/phonon-server/s/d50e7c15…`)
// rather than opaque numeric indices that can shuffle between builds.
// Routes:
//   /                                          → projects landing
//   /p/{project-slug}                          → project's session list
//   /p/{project-slug}/s/{session-id}           → session messages viewer
//   /dash                                      → universal dashboard
//   /dash/p/{project-slug}                     → project-scoped dashboard
//   /dash/p/{project-slug}/s/{session-id}      → session-scoped dashboard
//   /search?q=…                                → search results
// `?src=` is carried on every URL except the default provider's, so a
// copied link reopens the provider it was taken from.
const ROUTE = /^(\/dash)?(?:\/p\/([^/]+)(?:\/s\/([^/]+))?)?\/?$/;

// The view that shows what cp/cs name.
function scopeView() {
  return cs != null ? 'messages' : cp != null ? 'sessions' : 'projects';
}
function currentUrl() {
  let path = view === 'dash' ? '/dash' : '';
  if (view === 'search') path = '/search';
  else if (cp != null) {
    const p = data.projects[cp];
    path += '/p/' + p.slug;
    if (cs != null) path += '/s/' + encodeURIComponent(p.sessions[cs].id);
  }
  const url = new URL(path || '/', location.origin);
  if (view === 'search') url.searchParams.set('q', q);
  if (data.src !== SRC_DEFAULT) url.searchParams.set('src', data.src);
  return url;
}
function syncUrl() {
  const url = currentUrl();
  if (url.pathname + url.search === location.pathname + location.search) return;
  // A query being typed is one visit to the search page, not one per key.
  const typing = view === 'search' && location.pathname === '/search';
  history[typing ? 'replaceState' : 'pushState']({}, '', url);
}
// Set the navigation state to what the URL names, or to the landing page
// when it names nothing in this payload.
function applyPath() {
  cp = cs = from = null;
  sel = -1;
  q = '';
  view = 'projects';
  if (location.pathname === '/search') {
    q = new URLSearchParams(location.search).get('q') || '';
    if (q.length >= 2) view = 'search';
    return;
  }
  const [, dash, slug, id] = location.pathname.match(ROUTE) || [];
  if (slug) {
    const pi = data.projects.findIndex((p) => p.slug === slug);
    const si = id
      ? (data.projects[pi]?.sessions || []).findIndex((s) => encodeURIComponent(s.id) === id)
      : null;
    if (pi < 0 || si === -1) return;
    cp = pi;
    cs = si;
  }
  view = dash ? 'dash' : scopeView();
}
// Show what the URL names, loading its provider first when it isn't the
// active one: slugs and session ids only mean anything inside the provider
// whose index built them.
async function route() {
  const asked = new URLSearchParams(location.search).get('src');
  if (!(await loadSource(knownSource(asked) ? asked : SRC_DEFAULT))) return;
  $('#app').inert = false;
  applyPath();
  // In its canonical form, so that render() sees nothing to push: pushing
  // here would put an entry in front of the one Back just reached.
  history.replaceState({}, '', currentUrl());
  render();
}
window.addEventListener('popstate', route);

// ── Unified table renderer ──
//
// One column schema for every list/aggregate view. Each row passes a
// uniform record shape (date, identity, sessions, messages, tokens,
// cost, duration + breakdown fields for tooltips). Headers click to sort.
const UCOLS = [
  { key: 'date', label: 'Date', cls: 'col-date', align: 'l', def: 'desc' },
  { key: 'identity', label: '%LBL%', cls: 'col-ident', align: 'l', def: 'asc' },
  { key: 'sessions', label: 'Sessions', cls: 'col-sess', align: 'r', def: 'desc' },
  { key: 'messages', label: 'Messages', cls: 'col-msgs', align: 'r', def: 'desc' },
  { key: 'tokens', label: 'Tokens', cls: 'col-tok', align: 'r', def: 'desc' },
  { key: 'cost', label: 'Cost', cls: 'col-cost', align: 'r', def: 'desc' },
  { key: 'duration', label: 'Duration', cls: 'col-dur', align: 'r', def: 'desc' },
];
// Segmented button row used by the pie (model/tool) and histogram
// (day/project/hour) toggles. Each entry is [value, label, key]; the
// button matching `current` gets the `on` modifier. `handler` is the
// bare name of a globally-exposed setter (e.g. 'setPieMode'). The key
// rides in the tooltip so the binding is discoverable from the control
// it drives, not only from the `?` overlay.
function buildModeToggle(modes, current, handler) {
  return modes
    .map(
      ([v, lbl, key]) =>
        '<button class="pbtn' +
        (current === v ? ' on' : '') +
        '" title="' +
        esc(lbl) +
        ' (' +
        esc(key) +
        ')" onclick="' +
        handler +
        "('" +
        v +
        '\')">' +
        lbl +
        '</button>'
    )
    .join('');
}
// Sort `rows` in place per `view`'s sort state. Identity sorts as a
// case-insensitive string; everything else as numeric.
function sortRows(rows, view) {
  const ss = sortState[view];
  if (!ss) return rows;
  const k = ss.col,
    d = ss.desc ? -1 : 1;
  rows.sort((a, b) => {
    let av = a[k],
      bv = b[k];
    if (k === 'identity' || k === 'date') {
      av = String(av || '').toLowerCase();
      bv = String(bv || '').toLowerCase();
      if (av < bv) return -1 * d;
      if (av > bv) return 1 * d;
      return 0;
    }
    return ((+av || 0) - (+bv || 0)) * d;
  });
  return rows;
}
// Row record for one session. `withProject` leads with the project's name,
// for tables that mix projects.
function sessionRow({ p, s, pi, si }, withProject) {
  const nm = dn(s);
  const tp = tokenParts(s);
  return {
    date: s.started_at,
    identity: withProject ? p.name + ' / ' + nm : nm,
    identityHtml: () =>
      (withProject ? '<span class="search-proj">' + esc(p.name) + '</span> ' : '') +
      hl(nm.length > 90 ? nm.slice(0, 87) + '...' : nm, nameMatcher()),
    sessions: null,
    messages: s.msg_count,
    tokens: tp.sum,
    cost: s.cost || 0,
    duration: durMs(s),
    breakdown: tp,
    costBreakdown: costParts(s),
    click: 'oS(' + pi + ',' + si + ')',
    dataSess: pi + ':' + si,
  };
}

// Render the unified table for a given view.
//   view       — sortState key (e.g. 'projects', 'dashByModel')
//   identLbl   — human-readable identity-column label (e.g. 'Projects', 'Models')
//   rows       — array of row records (see UCOLS keys)
// Rows beyond rowLimit[view] wait behind a "more" expander row.
function buildTable(view, identLbl, rows) {
  sortRows(rows, view);
  const ss = sortState[view];
  const hidden = Math.max(0, rows.length - rowLimit[view]);
  const visible = rows.slice(0, rowLimit[view]);
  // Detect "degenerate" columns — every row passed null for this field.
  // Treated as label-only: no count in header, no sortable affordance,
  // dim em-dash cells. Lets a view (e.g. dashboard's by-session table)
  // declare a column meaningless without changing the column set.
  const dead = new Set();
  for (const c of UCOLS) {
    if (c.key === 'date' || c.key === 'identity') continue;
    if (visible.every((r) => r[c.key] == null)) dead.add(c.key);
  }
  // Header — plain labels. The active sort column gets the .active class
  // so the user can see which column is sorting; click-to-reverse is
  // implicit (no arrow chrome needed).
  // role="grid": one tab stop, arrows move inside. HTML-AAM remaps the
  // native tr/th/td roles under it, so cells need nothing of their own.
  let h = '<table class="utable" role="grid"><thead><tr>';
  for (const c of UCOLS) {
    let label = c.label;
    if (label === '%LBL%') label = identLbl;
    const sortable = !dead.has(c.key);
    const on = sortable && ss && ss.col === c.key;
    const active = on ? ' active' : '';
    const cls = c.cls + (c.align === 'r' ? ' r' : '') + (sortable ? ' sortable' : '') + active;
    // aria-sort announces the direction the accent color shows.
    const attrs = sortable
      ? ' data-sort="' +
        c.key +
        '" data-view="' +
        view +
        '" tabindex="0" aria-sort="' +
        (on ? (ss.desc ? 'descending' : 'ascending') : 'none') +
        '" title="sort by ' +
        esc(label) +
        '"'
      : '';
    h += '<th class="' + cls + '"' + attrs + '>' + esc(label) + '</th>';
  }
  h += '</tr></thead><tbody>';
  for (const r of visible) {
    const attrs =
      (r.click ? ' onclick="' + r.click + '"' : '') +
      (r.dataModel ? ' data-model="' + esc(r.dataModel) + '"' : '') +
      // Session rows carry their (pi, si) so keyboard actions can reach
      // the underlying session without re-deriving it from the onclick
      // payload, which is a code string, not data.
      (r.dataSess ? ' data-sess="' + esc(r.dataSess) + '"' : '');
    // Roving tabindex, see `retab`.
    h += '<tr class="clickable" tabindex="-1" aria-selected="false"' + attrs + '>';
    for (const c of UCOLS) {
      const align = c.align === 'r' ? ' r' : '';
      const dimCls =
        c.key === 'date' || c.key === 'sessions' || c.key === 'messages' || c.key === 'duration'
          ? ' dim'
          : '';
      if (dead.has(c.key)) {
        h += '<td class="' + c.cls + align + ' dim">—</td>';
        continue;
      }
      if (c.key === 'date') {
        h += '<td class="' + c.cls + align + dimCls + '">' + (r.date ? fd(r.date) : '') + '</td>';
        continue;
      }
      if (c.key === 'identity') {
        h +=
          '<td class="' +
          c.cls +
          '">' +
          (r.identityHtml ? r.identityHtml() : esc(r.identity)) +
          '</td>';
        continue;
      }
      if (c.key === 'sessions') {
        h += '<td class="' + c.cls + align + dimCls + '">' + ft(r.sessions || 0) + '</td>';
        continue;
      }
      if (c.key === 'messages') {
        h += '<td class="' + c.cls + align + dimCls + '">' + ft(r.messages || 0) + '</td>';
        continue;
      }
      if (c.key === 'tokens') {
        const tip = r.breakdown ? ' data-tip="' + esc(tokTip(r.breakdown)) + '"' : '';
        const cls = c.cls + align + dimCls + (tip ? ' tipcell' : '');
        h += '<td class="' + cls + '"' + tip + '>' + ft(r.tokens || 0) + '</td>';
        continue;
      }
      if (c.key === 'cost') {
        const tip =
          ' data-tip="' +
          esc(
            costTip(r.cost || 0, r.sessions || 0, r.messages || 0, r.tokens || 0, r.costBreakdown)
          ) +
          '"';
        h +=
          '<td class="' +
          c.cls +
          align +
          ' tipcell"' +
          tip +
          '><span class="cost-val">' +
          fc(r.cost || 0) +
          '</span></td>';
        continue;
      }
      if (c.key === 'duration') {
        h += '<td class="' + c.cls + align + dimCls + '">' + fdur(r.duration || 0) + '</td>';
        continue;
      }
    }
    h += '</tr>';
  }
  // Expander: a "▼ N more" chip extends the window by the view's limit,
  // "▾ All" jumps straight to fully expanded. "△ Collapse" appears once the
  // window has grown, even if every row already fits — so the user has a
  // round-trip back to the compact state.
  const expanded = rowLimit[view] > ROW_LIMITS[view];
  const chip = (action, label) =>
    '<button type="button" class="more-chip" data-rows="' +
    action +
    '" data-view="' +
    view +
    '">' +
    label +
    '</button>';
  if (hidden || expanded) {
    h += '<tr class="more-row"><td colspan="' + UCOLS.length + '">';
    if (hidden) h += chip('more', '▼ ' + ft(hidden) + ' more') + chip('all', '▾ All');
    if (expanded) h += chip('collapse', '△ Collapse');
    h += '</td></tr>';
  }
  h += '</tbody></table>';
  return h;
}
// Multi-select dropdown for the model filter. "All models" highlights
// when the Set is empty; individual rows highlight + show a checkmark
// (CSS) when present in the Set.
function renderModelDrop() {
  const opts = [{ v: '', l: 'all models' }, ...data.models.map((m) => ({ v: m, l: m }))];
  let h =
    '<button type="button" class="drop-btn" aria-haspopup="listbox" aria-expanded="false">' +
    esc(modelLabel()) +
    '<span class="drop-arr" aria-hidden="true">▾</span></button>';
  h +=
    '<div class="drop-menu hidden" role="listbox" aria-multiselectable="true" aria-label="filter by model">';
  for (const o of opts) {
    const isAll = o.v === '';
    const on = isAll ? modelFilters.size === 0 : modelFilters.has(o.v);
    h +=
      '<div class="drop-item' +
      (on ? ' on' : '') +
      '" role="option" tabindex="-1" aria-selected="' +
      (on ? 'true' : 'false') +
      '" data-v="' +
      esc(o.v) +
      '">' +
      esc(o.l) +
      '</div>';
  }
  h += '</div>';
  MF.innerHTML = h;
}
// Single-select dropdown for the provider. Always rendered, even when
// the machine only has one provider's logs — the control is what makes
// multi-provider support discoverable, and a row reading "no sessions"
// is more honest than a control that silently vanishes.
// The provider the bundle opened with is marked so `reset`'s destination
// is visible without pressing it.
function renderSourceDrop() {
  let h =
    '<button type="button" class="drop-btn" aria-haspopup="listbox" aria-expanded="false">' +
    esc(srcLabel(data.src)) +
    '<span class="drop-arr" aria-hidden="true">▾</span></button>';
  h += '<div class="drop-menu hidden" role="listbox" aria-label="provider">';
  for (const o of SOURCES) {
    const note = o.sessions
      ? o.sessions + (o.sessions === 1 ? ' session' : ' sessions')
      : 'no sessions';
    h +=
      '<div class="drop-item' +
      (o.id === data.src ? ' on' : '') +
      '" role="option" tabindex="-1" aria-selected="' +
      (o.id === data.src ? 'true' : 'false') +
      '" data-v="' +
      esc(o.id) +
      '">' +
      esc(o.label) +
      '<span class="drop-note">' +
      esc(note) +
      (o.id === SRC_DEFAULT ? ' · default' : '') +
      '</span></div>';
  }
  h += '</div>';
  SF.innerHTML = h;
}
function modelLabel() {
  if (modelFilters.size === 0) return 'all models';
  if (modelFilters.size === 1) return [...modelFilters][0];
  return modelFilters.size + ' models';
}
// Dropdown click: toggle (or, on the "all models" row, clear). Keep the
// menu open so users can pick several without reopening it each time.
function toggleModelFilter(m) {
  if (!m) modelFilters.clear();
  else if (!modelFilters.delete(m)) modelFilters.add(m);
  const hadFocus = dropHasFocus();
  renderModelDrop();
  openDrop(MF);
  // Rebuilt in place, so focus has to be put back.
  if (hadFocus) [...MF.querySelectorAll('.drop-item')].find((i) => i.dataset.v === m).focus();
  render();
}
// Drill-in click (row or pie slice): replace the filter with just this
// model. Closes the dropdown menu since this is a navigational action.
function setModelFilterOnly(m) {
  modelFilters.clear();
  modelFilters.add(m);
  renderModelDrop();
  render();
}
function setSingleDay(day) {
  dateFrom = day;
  dateTo = day;
  DF.value = day;
  DT.value = day;
  applyDateBounds();
  syncPresets();
  render();
}
// Back to baseline: every filter, sort, row limit, detail setting, the
// dashboard's scope and the provider.
function resetAll() {
  dateFrom = '';
  dateTo = '';
  DF.value = '';
  DT.value = '';
  applyDateBounds();
  syncPresets();
  modelFilters.clear();
  renderModelDrop();
  q = '';
  // A session opened from the results page highlights its query.
  if (from && from.view === 'search') from = null;
  if (view === 'search') view = scopeView();
  if (view === 'dash') cp = cs = null;
  hiddenKinds.clear();
  detail = 'high';
  compact = false;
  Object.assign(sortState, freshSortState());
  Object.assign(rowLimit, ROW_LIMITS);
  // Last: it renders, once the default provider's payload is in place.
  setSource(SRC_DEFAULT);
}
function inModel(s) {
  return !modelFilters.size || modelFilters.has(modelOf(s));
}

S.addEventListener('input', () => {
  q = S.value;
  // Switch on length alone, not on "did it match": gating on hits would
  // leave an unmatchable query showing the previous list with no feedback.
  if (view !== 'messages') {
    if (q.length >= 2) view = 'search';
    else if (view === 'search') view = scopeView();
  }
  render();
});

DF.addEventListener('change', (e) => {
  dateFrom = e.target.value;
  // Invariant: from ≤ to. If user picks a from later than the current
  // to, snap to = from so the range stays valid.
  if (dateFrom && dateTo && dateFrom > dateTo) {
    dateTo = dateFrom;
    DT.value = dateTo;
  }
  applyDateBounds();
  syncPresets();
  render();
});
DT.addEventListener('change', (e) => {
  dateTo = e.target.value;
  if (dateFrom && dateTo && dateTo < dateFrom) {
    dateFrom = dateTo;
    DF.value = dateFrom;
  }
  applyDateBounds();
  syncPresets();
  render();
});
M.addEventListener('scroll', () => {
  BT.classList.toggle('on', M.scrollTop > 400);
});

// Keep the native pickers in sync with the invariant so users can't
// even select an out-of-range date.
function applyDateBounds() {
  DF.max = dateTo || '';
  DT.min = dateFrom || '';
}

// Preset ranges: `days == null` clears the filter (shows everything).
// Highlights the matching preset pill; manual edits clear the highlight.
function setDateRange(days) {
  if (days == null) {
    dateFrom = '';
    dateTo = '';
  } else {
    const now = new Date();
    dateTo = now.toISOString().slice(0, 10);
    dateFrom = new Date(now.getTime() - days * 86400000).toISOString().slice(0, 10);
  }
  DF.value = dateFrom;
  DT.value = dateTo;
  applyDateBounds();
  syncPresets(days);
  render();
}
function syncPresets(activeDays) {
  document.querySelectorAll('.pbtn[data-days]').forEach((b) => {
    const d = b.dataset.days;
    const on =
      (activeDays === null && d === '0') || (activeDays != null && String(activeDays) === d);
    b.classList.toggle('on', !!on);
  });
}

// `[keys]` rebinds injected by web.rs: physical key -> the default key
// the handlers below are written against. Absent means defaults.
const REBIND = typeof CCAUDIT_REBIND === 'undefined' ? {} : CCAUDIT_REBIND;

// `e.key` alone reports Ctrl+K as plain `k`: without the chord prefix it
// would fire the bare `k` action, and Cmd+R would reset every filter on its
// way to reloading.
function nk(e) {
  if (e.altKey) return '';
  const chord = e.ctrlKey || e.metaKey;
  const spec = chord ? 'ctrl-' + e.key : e.key;
  if (Object.prototype.hasOwnProperty.call(REBIND, spec)) return REBIND[spec];
  return chord ? '' : e.key;
}

// Click targets that aren't <button>, so they get no activation free.
const ACTIVATABLE =
  'th.sortable, [data-msg-sort], .crumb, .drop-item, .utable tr.clickable, [data-day], [data-model]';
const COMPOSITE_KEYS = new Set([
  'ArrowUp',
  'ArrowDown',
  'ArrowLeft',
  'ArrowRight',
  'j',
  'k',
  'g',
  'G',
  'Home',
  'End',
  'Escape',
  'Tab',
]);

document.addEventListener('keydown', (e) => {
  if (!data) return;
  const key = nk(e);
  // Both overlays are modal.
  if ($('#palette')) {
    paletteKey(e, key);
    return;
  }
  if ($('#keyhelp')) {
    if (key === 'Escape' || key === '?') {
      toggleKeyHelp();
      e.preventDefault();
    }
    return;
  }
  if (key === 'Enter' || key === ' ') {
    const t = document.activeElement;
    if (t && t.matches && t.matches(ACTIVATABLE)) {
      t.click();
      e.preventDefault();
      return;
    }
  }
  // Open dropdowns and rove groups own the motion keys while focused,
  // but only those — `/`, `?` and the rest still work from inside one.
  if ((dropHasFocus() || roveAt(document.activeElement)) && COMPOSITE_KEYS.has(key)) return;
  if (key === '/' && document.activeElement !== S) {
    e.preventDefault();
    S.focus();
    return;
  }
  if (key === 'Escape') {
    if (document.activeElement === S) S.blur();
    goBack();
    e.preventDefault();
    return;
  }
  if (key === 'PageDown' || key === 'PageUp') {
    if (view === 'messages' || view === 'dash') {
      const page = Math.max(SCROLL_STEP, M.clientHeight * 0.9);
      M.scrollBy({ top: key === 'PageDown' ? page : -page });
      e.preventDefault();
      return;
    }
  }
  // n/N for match navigation in message view
  if (view === 'messages' && transcriptMatcher() && document.activeElement !== S) {
    if (key === 'n') {
      jumpMatch(1);
      e.preventDefault();
      return;
    }
    if (key === 'N') {
      jumpMatch(-1);
      e.preventDefault();
      return;
    }
  }
  if (document.activeElement === S) return;
  if (key === '?') {
    toggleKeyHelp();
    e.preventDefault();
    return;
  }
  if (key === ':') {
    togglePalette();
    e.preventDefault();
    return;
  }
  if (key === 'q') {
    goBack();
    e.preventDefault();
    return;
  }
  // `c` copies the resume command for the session in hand — the same
  // thing the resume button does, and the same key the TUI binds.
  if (key === 'c' && copyResume()) {
    e.preventDefault();
    return;
  }
  // Arrow navigation for list views. The dashboard scrolls by default,
  // but once the user has tabbed into one of its tables the same keys
  // belong to that table.
  const listView =
    view === 'projects' ||
    view === 'sessions' ||
    view === 'search' ||
    (view === 'dash' && rowFocused());
  if (listView) {
    if (key === 'ArrowDown' || key === 'j') {
      sel++;
      updateSel();
      e.preventDefault();
      return;
    }
    if (key === 'ArrowUp' || key === 'k') {
      sel--;
      updateSel();
      e.preventDefault();
      return;
    }
    // g/G jump to the ends of the list, matching the TUI's move_top /
    // move_bottom.
    if (key === 'g') {
      sel = 0;
      updateSel();
      e.preventDefault();
      return;
    }
    if (key === 'G') {
      sel = getRows().length - 1;
      updateSel();
      e.preventDefault();
      return;
    }
    if (key === 'ArrowRight' || key === 'Enter' || key === 'l') {
      activateSel();
      e.preventDefault();
      return;
    }
  }
  // Scrolling views (messages, dashboard) have no row selection, so the
  // same motion keys drive the pane instead — matching the TUI, where
  // j/k scroll and g/G jump to the ends in exactly these two views.
  if (view === 'messages' || view === 'dash') {
    if (key === 'ArrowDown' || key === 'j') {
      M.scrollBy({ top: SCROLL_STEP });
      e.preventDefault();
      return;
    }
    if (key === 'ArrowUp' || key === 'k') {
      M.scrollBy({ top: -SCROLL_STEP });
      e.preventDefault();
      return;
    }
    if (key === 'g') {
      M.scrollTo({ top: 0 });
      e.preventDefault();
      return;
    }
    if (key === 'G') {
      M.scrollTo({ top: M.scrollHeight });
      e.preventDefault();
      return;
    }
  }
  // h / ← is back in every view, with no exceptions — the TUI binds it
  // that way, and a motion key that means something else on one screen
  // is worse than a shifted mnemonic. The dashboard's own toggles moved
  // to H / L to make room.
  if (key === 'ArrowLeft' || key === 'h') {
    goBack();
    e.preventDefault();
    return;
  }
  // d toggles the dashboard. Entry view determines scope:
  //   landing → universal | sessions → that project | messages → that session
  // Pressing d again returns to the view we came from (so the toggle is
  // truly round-trip), preserving cp/cs.
  if (key === 'd') {
    toggleDash();
    e.preventDefault();
    return;
  }
  // Dashboard keys: y/p/H pick the histogram bucket, L toggles
  // log/linear, m/t switch the pie between by-model and by-tool.
  //
  // Hour and log are shifted because plain h/l are motion keys
  // everywhere else; shifting keeps both mnemonics intact where a third
  // letter would have thrown them away. y (not d) is day because `d` is
  // the dashboard toggle itself.
  if (view === 'dash') {
    if (key === 'H') {
      setHistMode('hour');
      e.preventDefault();
      return;
    }
    if (key === 'p') {
      setHistMode('project');
      e.preventDefault();
      return;
    }
    if (key === 'y') {
      setHistMode('day');
      e.preventDefault();
      return;
    }
    if (key === 'L') {
      toggleHistLog();
      e.preventDefault();
      return;
    }
    if (key === 'm') {
      setPieMode('model');
      e.preventDefault();
      return;
    }
    if (key === 't') {
      setPieMode('tool');
      e.preventDefault();
      return;
    }
  }
  // r resets all filters (from any view).
  if (key === 'r') {
    resetAll();
    e.preventDefault();
    return;
  }
});

// Data rows are `<tr class="clickable">`, which leaves out the `.more-row`
// expander. The j/k/arrow navigation + enter-to-open lookups all route
// through this.
function getRows() {
  return M.querySelectorAll('.utable tr.clickable');
}

function updateSel() {
  const rows = getRows();
  if (!rows.length) {
    sel = -1;
    return;
  }
  if (sel < 0) sel = 0;
  if (sel >= rows.length) sel = rows.length - 1;
  markSel(rows, sel);
  // A screen reader only announces the row focus lands on.
  rows[sel].focus({ preventScroll: true });
  rows[sel].scrollIntoView({ block: 'nearest' });
}

function markSel(rows, i) {
  rows.forEach((r, n) => {
    const on = n === i;
    r.classList.toggle('sel', on);
    r.setAttribute('aria-selected', on ? 'true' : 'false');
  });
  retab();
}

// One tab stop per grid and per rove group.
function retab() {
  M.querySelectorAll('.utable').forEach((t) => {
    const rs = [...t.querySelectorAll('tr.clickable')];
    if (!rs.length) return;
    const stop = t.querySelector('tr.clickable.sel') || rs[0];
    rs.forEach((r) => {
      r.tabIndex = r === stop ? 0 : -1;
    });
  });
  for (const [box, cell] of ROVE_GROUPS) {
    M.querySelectorAll(box).forEach((g) => {
      const cells = [...g.querySelectorAll(cell)];
      if (!cells.length || cells.some((c) => c.getAttribute('tabindex') === '0')) return;
      // Freshest day is the useful landing spot.
      const stop = box === '.heatmap' ? cells[cells.length - 1] : cells[0];
      cells.forEach((c) => c.setAttribute('tabindex', c === stop ? '0' : '-1'));
    });
  }
}

function rowFocused() {
  const a = document.activeElement;
  return !!(a && a.closest && a.closest('.utable tr.clickable'));
}

// Tab and j/k share one cursor.
M.addEventListener('focusin', (e) => {
  if (!e.target.closest) return;
  const tr = e.target.closest('.utable tr.clickable');
  if (!tr) return;
  const rows = [...getRows()];
  const i = rows.indexOf(tr);
  if (i >= 0 && i !== sel) {
    sel = i;
    markSel(rows, i);
  }
});

// Too big for per-cell tab stops: one stop each, arrows move within.
const ROVE_GROUPS = [
  ['.heatmap', '[data-day][tabindex]'],
  ['.hist-wrap', '[data-day][tabindex]'],
  ['.pie-wrap', '[data-model][tabindex]'],
];

function roveAt(el) {
  if (!el || !el.closest) return null;
  for (const [box, cell] of ROVE_GROUPS) {
    const g = el.closest(box);
    if (!g) continue;
    const cells = [...g.querySelectorAll(cell)];
    const at = cells.indexOf(el);
    if (at >= 0) return { cells, at };
  }
  return null;
}

document.addEventListener('keydown', (e) => {
  const key = nk(e);
  const r = roveAt(document.activeElement);
  if (!r) return;
  if (key === 'Escape') {
    document.activeElement.blur();
    e.preventDefault();
    return;
  }
  let to;
  if (key === 'ArrowRight' || key === 'ArrowDown' || key === 'j') to = r.at + 1;
  else if (key === 'ArrowLeft' || key === 'ArrowUp' || key === 'k') to = r.at - 1;
  else if (key === 'Home' || key === 'g') to = 0;
  else if (key === 'End' || key === 'G') to = r.cells.length - 1;
  else return;
  to = Math.max(0, Math.min(r.cells.length - 1, to));
  r.cells.forEach((c, i) => c.setAttribute('tabindex', i === to ? '0' : '-1'));
  r.cells[to].focus();
  e.preventDefault();
});

function dropHasFocus() {
  const a = document.activeElement;
  return !!(a && a.closest && a.closest('.drop'));
}

function closeDrops() {
  document.querySelectorAll('.drop-menu').forEach((m) => m.classList.add('hidden'));
  document.querySelectorAll('.drop-btn').forEach((b) => b.setAttribute('aria-expanded', 'false'));
}

function openDrop(drop) {
  closeDrops();
  const menu = drop.querySelector('.drop-menu');
  const btn = drop.querySelector('.drop-btn');
  if (menu) menu.classList.remove('hidden');
  if (btn) btn.setAttribute('aria-expanded', 'true');
}

// Listbox keys: open a menu, move within it, pick, close.
document.addEventListener('keydown', (e) => {
  const key = nk(e);
  if (!e.target.closest) return;
  const drop = e.target.closest('.drop');
  if (!drop) return;
  const btn = drop.querySelector('.drop-btn');
  const menu = drop.querySelector('.drop-menu');
  if (!menu) return;
  const items = [...menu.querySelectorAll('.drop-item')];
  const focusItem = (i) => {
    if (items.length) items[Math.max(0, Math.min(items.length - 1, i))].focus();
  };
  if (e.target === btn) {
    if (key === 'ArrowDown' || key === 'Enter' || key === ' ') {
      openDrop(drop);
      focusItem(
        Math.max(
          0,
          items.findIndex((i) => i.classList.contains('on'))
        )
      );
      e.preventDefault();
    }
    return;
  }
  if (menu.classList.contains('hidden')) return;
  if (key === 'Escape' || key === 'Tab') {
    closeDrops();
    if (key === 'Escape' && btn) {
      btn.focus();
      e.preventDefault();
    }
    return;
  }
  const at = items.indexOf(e.target);
  if (at < 0) return;
  if (key === 'ArrowDown') focusItem(at + 1);
  else if (key === 'ArrowUp') focusItem(at - 1);
  else if (key === 'Home') focusItem(0);
  else if (key === 'End') focusItem(items.length - 1);
  else return;
  e.preventDefault();
});

function activateSel() {
  const rows = getRows();
  if (sel >= 0 && sel < rows.length) rows[sel].click();
}

// Session behind the highlighted list row, or null when the row isn't a
// session (project / model rollups) or nothing is highlighted.
function selectedRow() {
  const rows = getRows();
  if (sel < 0 || sel >= rows.length) return null;
  const key = rows[sel].getAttribute('data-sess');
  if (!key) return null;
  const [pi, si] = key.split(':').map(Number);
  return data.projects[pi].sessions[si];
}

// Transient confirmation for keyboard actions that produce no visible
// change. The button-driven equivalents relabel themselves ("copied!"),
// but a keypress has no button to relabel.
let toastTimer = null;
function flashToast(text) {
  let t = $('#toast');
  if (!t) {
    t = document.createElement('div');
    t.id = 'toast';
    document.body.appendChild(t);
  }
  t.textContent = text;
  t.classList.add('on');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => t.classList.remove('on'), 1600);
}

// Key reference. The TUI prints its bindings in the status bar; the web
// has no equivalent strip, so `?` puts the same information one keypress
// away instead of leaving every binding undiscoverable.
const KEY_HELP = [
  ['Navigate', 'j / k / ↑ / ↓', 'move the selection, or scroll'],
  ['', 'g / G', 'first / last row, or top / bottom'],
  ['', 'l / → / enter', 'open the selected row'],
  ['', 'h / ← / q / esc', 'back'],
  ['', 'PgDn / PgUp', 'page through a session or the dashboard'],
  ['', 'tab', 'step between tables, charts and controls'],
  ['', ':', 'command palette'],
  ['Find', '/', 'focus search'],
  ['', 'n / N', 'next / previous match in a session'],
  ['Act', 'c', 'copy the resume command'],
  ['', 'd', 'toggle the dashboard (scoped to the current view)'],
  ['', 'r', 'reset filters, sort, scope, and provider'],
  ['Dashboard', 'y / p / H', 'histogram by day / project / hour'],
  ['', 'L', 'toggle log scale'],
  ['', 'm / t', 'pie by model / by tool'],
];
// Invert, so the overlay shows the key the user actually presses.
const UNBIND = {};
for (const [from, to] of Object.entries(REBIND)) if (to) UNBIND[to] = from;
const showKeys = (cell) =>
  cell
    .split(' / ')
    .map((k) => UNBIND[k] || k)
    .join(' / ');

// Every action by name, for a key you don't know or rebound.
const PALETTE = [
  ['open the selected row', () => activateSel()],
  ['back', () => goBack()],
  ['filter the list', () => S.focus()],
  ['copy the resume command', () => copyResume()],
  ['toggle the dashboard', () => toggleDash()],
  ['reset filters, sort, scope, and provider', () => resetAll()],
  ['histogram by day', () => setHistMode('day')],
  ['histogram by project', () => setHistMode('project')],
  ['histogram by hour', () => setHistMode('hour')],
  ['toggle log scale', () => toggleHistLog()],
  ['pie by model', () => setPieMode('model')],
  ['pie by tool', () => setPieMode('tool')],
  ['key reference', () => toggleKeyHelp()],
];

// Shared by the `c` key and the palette.
function copyResume() {
  const s = view === 'messages' ? data.projects[cp].sessions[cs] : selectedRow();
  if (!s) return false;
  navigator.clipboard.writeText(resumeCmd(s));
  flashToast('copied ' + resumeCmd(s));
  return true;
}

// The dashboard covers what cp/cs name, so entering it from a project or a
// session scopes it, and pressing again returns there. Search results
// belong to no project: from there it covers everything.
function toggleDash() {
  if (view === 'search') {
    cp = cs = null;
    q = '';
  }
  view = view === 'dash' ? scopeView() : 'dash';
  sel = -1;
  render();
}

let paletteQuery = '';
let paletteSel = 0;
let paletteReturn = null;

function paletteRows() {
  const q = paletteQuery.toLowerCase();
  return PALETTE.filter(([what]) => !q || what.toLowerCase().includes(q));
}

function togglePalette() {
  const open = $('#palette');
  if (open) {
    open.remove();
    if (paletteReturn && paletteReturn.isConnected) paletteReturn.focus();
    paletteReturn = null;
    return;
  }
  paletteReturn = document.activeElement;
  paletteQuery = '';
  paletteSel = 0;
  const el = document.createElement('div');
  el.id = 'palette';
  el.setAttribute('role', 'dialog');
  el.setAttribute('aria-modal', 'true');
  el.setAttribute('aria-label', 'command palette');
  el.tabIndex = -1;
  el.addEventListener('click', (e) => {
    if (e.target === el) {
      togglePalette();
      return;
    }
    const row = e.target.closest('[data-pl]');
    if (!row) return;
    const pick = paletteRows()[Number(row.dataset.pl)];
    togglePalette();
    if (pick) pick[1]();
  });
  document.body.appendChild(el);
  drawPalette();
  el.focus();
}

function drawPalette() {
  const el = $('#palette');
  if (!el) return;
  const rows = paletteRows();
  if (paletteSel >= rows.length) paletteSel = Math.max(0, rows.length - 1);
  let h =
    '<div class="kh-box"><div class="kh-title">run<span class="kh-esc">enter picks, esc closes</span></div>';
  h += '<div class="pl-q">› ' + esc(paletteQuery) + '</div>';
  rows.forEach(([what], i) => {
    h +=
      '<div class="kh-row' +
      (i === paletteSel ? ' on' : '') +
      '" data-pl="' +
      i +
      '"><span class="kh-what">' +
      esc(what) +
      '</span></div>';
  });
  if (!rows.length) h += '<div class="kh-row"><span class="kh-what">no match</span></div>';
  h += '</div>';
  el.innerHTML = h;
}

function paletteKey(e, key) {
  if (key === 'Escape') {
    togglePalette();
  } else if (key === 'Enter') {
    const row = paletteRows()[paletteSel];
    togglePalette();
    if (row) row[1]();
  } else if (key === 'ArrowDown') {
    paletteSel++;
    drawPalette();
  } else if (key === 'ArrowUp') {
    paletteSel = Math.max(0, paletteSel - 1);
    drawPalette();
  } else if (key === 'Backspace') {
    paletteQuery = paletteQuery.slice(0, -1);
    paletteSel = 0;
    drawPalette();
  } else if (e.key.length === 1 && !e.ctrlKey && !e.metaKey) {
    paletteQuery += e.key;
    paletteSel = 0;
    drawPalette();
  } else {
    return;
  }
  e.preventDefault();
}

let keyHelpReturn = null;
function toggleKeyHelp() {
  const open = $('#keyhelp');
  if (open) {
    open.remove();
    if (keyHelpReturn && keyHelpReturn.isConnected) keyHelpReturn.focus();
    keyHelpReturn = null;
    return;
  }
  keyHelpReturn = document.activeElement;
  let h =
    '<div class="kh-box"><div class="kh-title">keys<span class="kh-esc">esc to close</span></div>';
  for (const [group, keys, what] of KEY_HELP) {
    h +=
      '<div class="kh-row"><span class="kh-grp">' +
      esc(group) +
      '</span><span class="kh-key">' +
      esc(showKeys(keys)) +
      '</span><span class="kh-what">' +
      esc(what) +
      '</span></div>';
  }
  h += '</div>';
  const el = document.createElement('div');
  el.id = 'keyhelp';
  el.setAttribute('role', 'dialog');
  el.setAttribute('aria-modal', 'true');
  el.setAttribute('aria-label', 'keyboard shortcuts');
  el.tabIndex = -1;
  el.innerHTML = h;
  el.addEventListener('click', () => toggleKeyHelp());
  document.body.appendChild(el);
  el.focus();
}

function goBack() {
  sel = -1;
  if (view === 'messages') {
    ({ view, cp, cs, q } = from || { view: 'sessions', cp, cs: null, q: '' });
    from = null;
  } else if (view === 'search') {
    q = '';
    view = scopeView();
  } else {
    q = '';
    cp = cs = null;
    view = 'projects';
  }
  render();
}

// --- Utilities ---
// Structured empty / error / loading markup. The three variants share
// the same shape (icon + title + optional body) so whatever the reason
// the main area has no rows, the user lands on a consistent layout.
function emptyState(title, body) {
  return (
    '<div class="empty" role="status"><div class="empty-icon">∅</div>' +
    '<div class="empty-title">' +
    esc(title) +
    '</div>' +
    (body ? '<div class="empty-body">' + esc(body) + '</div>' : '') +
    '</div>'
  );
}
function errorState(title, body) {
  return (
    '<div class="empty error" role="alert"><div class="empty-icon">!</div>' +
    '<div class="empty-title">' +
    esc(title) +
    '</div>' +
    (body ? '<div class="empty-body">' + esc(body) + '</div>' : '') +
    '</div>'
  );
}
function loadingState(label) {
  return (
    '<div class="loading" role="status" aria-live="polite">' + esc(label || 'loading…') + '</div>'
  );
}
// What to filter and highlight names by in the list views, or null.
function nameMatcher() {
  return matcher(view === 'search' ? tokenize(q) : [q]);
}
function inDate(iso) {
  if (!iso || iso.length < 10) return true;
  const d = iso.slice(0, 10);
  if (dateFrom && d < dateFrom) return false;
  if (dateTo && d > dateTo) return false;
  return true;
}

// Is any non-default state active? Controls the reset button's
// "actionable" look (yellow vs dim). Includes filters, but also sort
// selections, dashboard expansion, and scope — since `r` resets all of
// them, the button's color should reflect whether clicking will DO
// something.
function anyFilterActive() {
  // Sort drift: any view's (col, desc) differs from its default.
  const sortDrift = Object.keys(SORT_DEFAULTS).some((k) => {
    const cur = sortState[k],
      def = SORT_DEFAULTS[k];
    return cur.col !== def.col || cur.desc !== def.desc;
  });
  const expandDrift = Object.keys(ROW_LIMITS).some((k) => rowLimit[k] !== ROW_LIMITS[k]);
  return !!(
    dateFrom ||
    dateTo ||
    modelFilters.size ||
    q ||
    hiddenKinds.size ||
    detail !== 'high' ||
    compact ||
    (view === 'dash' && cp != null) ||
    sortDrift ||
    expandDrift
  );
}
function syncResetState() {
  document.querySelectorAll('.pbtn.reset').forEach((b) => {
    b.classList.toggle('dim', !anyFilterActive());
  });
}

// Update the project/session breadcrumb in the header to reflect the
// current navigation. Both segments are click-targets when populated:
//   project → jumps to that project's session list
//   session → jumps to that session's message viewer
// "—" + .dim renders as a non-interactive placeholder when not relevant.
function updateCrumbs() {
  // Search results belong to no project, whatever cp says.
  const p = view === 'search' ? null : data.projects[cp];
  const pName = p && p.name;
  // Show the session id rather than the truncated first-message text —
  // it's stable, copy-pasteable, and what `claude -r` takes.
  const sName = p && cs != null ? p.sessions[cs].id : null;
  // A dim crumb is inert (pointer-events:none), so it drops out of the
  // tab order too rather than advertising a button that does nothing.
  const setCrumb = (el, name) => {
    if (!el) return;
    el.textContent = name || '—';
    el.classList.toggle('dim', !name);
    el.tabIndex = name ? 0 : -1;
    el.setAttribute('aria-disabled', name ? 'false' : 'true');
  };
  setCrumb(CP, pName);
  setCrumb(CS, sName);
  // Browser tab / shared-link title. Reflects the current view and
  // scope so a pasted URL carries meaningful context when it lands.
  let t = 'ccaudit';
  if (view === 'dash') {
    if (pName && sName) t = 'dashboard · ' + pName + ' · ' + sName + ' — ccaudit';
    else if (pName) t = 'dashboard · ' + pName + ' — ccaudit';
    else t = 'dashboard — ccaudit';
  } else if (view === 'sessions' && pName) {
    t = pName + ' — ccaudit';
  } else if (view === 'messages' && pName && sName) {
    t = sName + ' · ' + pName + ' — ccaudit';
  } else if (view === 'search') {
    t = 'search: ' + q + ' — ccaudit';
  }
  if (document.title !== t) document.title = t;
}
// Click handlers for the breadcrumb anchors, wired by inline onclick in
// index.html. A crumb that names nothing is inert.
function crumbClickP() {
  oP(cp);
}
function crumbClickS() {
  oS(cp, cs);
}

// --- Render dispatcher ---
function render() {
  if (S.value !== q) S.value = q;
  // Preserve scroll on intra-view re-renders (sort click, filter
  // change, "more" expansion). Only reset to 0 when the user actually
  // navigated to a different view. The transcript scrolls itself: it
  // streams in, so an offset means nothing until its rows are drawn.
  const savedScroll = view === lastRenderedView ? M.scrollTop : 0;
  B.className = view === 'projects' || view === 'dash' ? 'hidden' : '';
  if (view === 'projects') rProjects();
  else if (view === 'sessions') rSessions();
  else if (view === 'search') rSearch();
  else if (view === 'dash') rDash();
  else rMessages();
  if (view !== 'messages') M.scrollTop = savedScroll;
  lastRenderedView = view;
  updateCrumbs();
  syncResetState();
  syncUrl();
  retab();
}
// Why a list came up empty: filtered to nothing, or nothing there.
function nothingHere(title, body) {
  const filtered = q || dateFrom || dateTo || modelFilters.size;
  return emptyState(
    title,
    filtered ? 'Nothing matches the current filters. Press r to reset.' : body
  );
}

// --- Projects view ---
// Recompute a project's totals over just the sessions that pass the
// current date filter. Returns null when no sessions qualify — caller
// hides the project in that case.
function projectStats(p) {
  const filtered = dateFrom || dateTo || modelFilters.size;
  const ss = filtered ? p.sessions.filter((s) => inDate(s.started_at) && inModel(s)) : p.sessions;
  if (!ss.length) return null;
  let msg_count = 0,
    cost = 0,
    ti = 0,
    to = 0,
    tcr = 0,
    tcc = 0,
    ci = 0,
    co = 0,
    ccr = 0,
    ccc = 0,
    last = '',
    dur = 0;
  for (const s of ss) {
    msg_count += s.msg_count;
    cost += s.cost;
    ti += s.total_input_tokens;
    to += s.total_output_tokens;
    tcr += s.total_cache_read;
    tcc += s.total_cache_create;
    ci += s.cost_input || 0;
    co += s.cost_output || 0;
    ccr += s.cost_cache_read || 0;
    ccc += s.cost_cache_create || 0;
    if (s.started_at && s.started_at > last) last = s.started_at;
    dur += durMs(s);
  }
  return {
    sessions: ss.length,
    msg_count,
    cost,
    total_input: ti,
    total_output: to,
    total_cache_read: tcr,
    total_cache_create: tcc,
    cost_input: ci,
    cost_output: co,
    cost_cache_read: ccr,
    cost_cache_create: ccc,
    last_active: last || null,
    duration_ms: dur,
  };
}

function rProjects() {
  const rows = [];
  const re = nameMatcher();
  data.projects.forEach((p, i) => {
    if (re && p.name.search(re) < 0) return;
    const st = projectStats(p);
    if (!st) return;
    rows.push({
      date: st.last_active,
      identity: p.name,
      identityHtml: () => hl(p.name, re),
      sessions: st.sessions,
      messages: st.msg_count,
      tokens: st.total_input + st.total_output + st.total_cache_read + st.total_cache_create,
      cost: st.cost,
      duration: st.duration_ms,
      breakdown: {
        input: st.total_input,
        output: st.total_output,
        cache_read: st.total_cache_read,
        cache_create: st.total_cache_create,
      },
      costBreakdown: {
        input: st.cost_input,
        output: st.cost_output,
        cache_read: st.cost_cache_read,
        cache_create: st.cost_cache_create,
      },
      click: 'oP(' + i + ')',
    });
  });
  M.innerHTML = rows.length
    ? buildTable('projects', 'Projects', rows)
    : nothingHere('no projects', 'No ' + srcLabel(data.src) + ' sessions found yet.');
}

function oP(pi) {
  cp = pi;
  cs = null;
  view = 'sessions';
  q = '';
  sel = -1;
  render();
}

// --- Sessions view ---
function rSessions() {
  const re = nameMatcher();
  const rows = data.sessions
    .filter(
      ({ pi, s }) =>
        pi === cp && inDate(s.started_at) && inModel(s) && (!re || dn(s).search(re) >= 0)
    )
    .map((ref) => sessionRow(ref, false));
  M.innerHTML = rows.length
    ? buildTable('sessions', 'Sessions', rows)
    : nothingHere('no sessions', 'This project has no sessions yet.');
}

// --- Search results view ---
function rSearch() {
  const hits = searchIndex(data.words, data.postings, q);
  if (!hits.size) {
    // A query can carry no indexable term (all punctuation, a long
    // number). "no matches" would imply we searched.
    M.innerHTML = tokenize(q).length
      ? emptyState('no matches', 'Nothing matches "' + q + '".')
      : emptyState(
          'nothing to search for',
          'Terms need 3+ characters — 2 for non-Latin scripts, or a 2-6 digit number.'
        );
    return;
  }
  const rows = [...hits]
    .map((i) => data.sessions[i])
    .filter(({ s }) => inDate(s.started_at) && inModel(s))
    .map((ref) => sessionRow(ref, true));
  M.innerHTML = rows.length ? buildTable('search', 'Results', rows) : nothingHere('no matches');
}

// Open a session, remembering where from so `goBack` returns there.
function oS(pi, si) {
  if (view !== 'messages') from = { view, cp, cs, q };
  cp = pi;
  cs = si;
  view = 'messages';
  q = '';
  sel = -1;
  render();
}

// Fetch the messages of the session in hand. The result belongs to the
// `transcript` this creates, so one that lands after the user has opened
// another session is dropped with it.
async function loadTranscript(file) {
  const mine = (transcript = { file, msgs: null, groups: [], drawn: 0 });
  try {
    mine.msgs = await fetchJson(data.src, 's/' + file);
    if (transcript === mine && view === 'messages') render();
  } catch (e) {
    if (transcript !== mine) return;
    transcript = null; // opening it again retries
    if (view === 'messages') M.innerHTML = errorState('failed to load session', String(e));
  }
}

// Every kind is in the DOM; CSS hides the ones toggled off.
function toggleKind(k) {
  if (!hiddenKinds.delete(k)) hiddenKinds.add(k);
  applyKinds();
  syncResetState();
}
function applyKinds() {
  KINDS.forEach((k) => {
    const off = hiddenKinds.has(k);
    M.classList.toggle('hide-k-' + k, off);
    const b = M.querySelector('.fbtn[data-kind="' + k + '"]');
    if (b) b.classList.toggle('on', !off);
  });
}
function toggleCompact() {
  compact = !compact;
  render();
}

// --- Messages view ---
// What the open transcript is searched for, or null: the box's text as
// typed, else the words of the results page it was opened from.
function transcriptMatcher() {
  if (q) return matcher([q]);
  return from && from.view === 'search' ? matcher(tokenize(from.q)) : null;
}
function groupText(g) {
  return g.length === 1 ? g[0].content : g.map((m) => m.content).join('\n\n── ── ──\n\n');
}
// The message a re-render should hold still, and where on screen it is:
// the first that starts below the header. Null at the top of the pane.
function readingAt() {
  const list = $('#msg-list');
  if (!list || !M.scrollTop) return null;
  const top = $('.msg-header').getBoundingClientRect().bottom;
  let i = 0,
    y;
  for (const el of list.children) {
    const r = el.getBoundingClientRect();
    if (r.height) y = r.top;
    if (r.height && r.top >= top) break;
    i++;
  }
  return { msg: transcript.groups[Math.min(i, transcript.drawn - 1)][0], y };
}

function rMessages() {
  const s = data.projects[cp].sessions[cs];
  const keep = transcript && transcript.file === s.file ? readingAt() : null;
  if (!transcript || transcript.file !== s.file) loadTranscript(s.file);
  const msgs = transcript.msgs;
  if (!msgs) {
    M.innerHTML = loadingState();
    return;
  }
  const re = transcriptMatcher();
  const hits = re ? msgs.filter((m) => m.content.search(re) >= 0) : [];
  // The box narrows the list; a query carried from the results page only
  // highlights, because its words may be messages apart.
  const filtered = q ? hits : msgs;

  // Compact: merge adjacent same-kind messages into one group.
  const groups = [];
  if (compact) {
    for (const m of filtered) {
      const last = groups[groups.length - 1];
      if (last && last[0].kind === m.kind && (!m.tool_name || last[0].tool_name === m.tool_name))
        last.push(m);
      else groups.push([m]);
    }
  } else {
    for (const m of filtered) groups.push([m]);
  }
  // Apply the session message sort. Default is date-asc (chronological);
  // clicking the sticky header re-orders by kind or token count.
  const mss = sortState.messages;
  if (mss.col !== 'date' || mss.desc) {
    const grpTok = (g) =>
      g.reduce((s, m) => s + (m.tokens ? m.tokens.input + m.tokens.output : 0), 0);
    const grpTs = (g) => (g[0].timestamp ? Date.parse(g[0].timestamp) : 0);
    const dir = mss.desc ? -1 : 1;
    if (mss.col === 'date') {
      groups.sort((a, b) => (grpTs(a) - grpTs(b)) * dir);
    } else if (mss.col === 'who') {
      groups.sort((a, b) => a[0].kind.localeCompare(b[0].kind) * dir);
    } else if (mss.col === 'tokens') {
      groups.sort((a, b) => (grpTok(a) - grpTok(b)) * dir);
    }
  }

  // Stat strip: per-session model/msgs/turns/tokens/cost are all visible
  // on the dashboard, so we don't repeat them here. Only the search-match
  // counter (when a query is active) gets surfaced.
  let h = '<div class="st">';
  if (re) {
    h +=
      '<span class="match-info">' +
      ft(hits.length) +
      ' matches &mdash; <kbd>n</kbd>/<kbd>N</kbd> to jump</span>';
  }
  h += '<div class="filters">';
  // Resume copies the command to the clipboard. It rides in a data
  // attribute read by the delegated click handler — an inline onclick
  // would put it in a JS-string context, where HTML-escaping alone can't
  // stop a crafted id breaking out.
  const rcmd = resumeCmd(s);
  h +=
    '<button class="pbtn resume" title="copy `' +
    esc(rcmd) +
    '`" data-resume="' +
    esc(rcmd) +
    '">resume</button>';
  // Custom dropdown (matches site theme, no OS popup).
  h += '<div class="drop" data-drop="detail" title="detail level">';
  h +=
    '<button type="button" class="drop-btn" aria-haspopup="listbox" aria-expanded="false">' +
    detail +
    '<span class="drop-arr" aria-hidden="true">▾</span></button>';
  h += '<div class="drop-menu hidden" role="listbox" aria-label="detail level">';
  ['minimal', 'low', 'high', 'full'].forEach((d) => {
    h +=
      '<div class="drop-item' +
      (detail === d ? ' on' : '') +
      '" role="option" tabindex="-1" aria-selected="' +
      (detail === d ? 'true' : 'false') +
      '" data-v="' +
      d +
      '">' +
      d +
      '</div>';
  });
  h += '</div></div>';
  h +=
    '<label class="fchk' +
    (compact ? ' on' : '') +
    '" title="merge adjacent same-kind"><input type="checkbox" ' +
    (compact ? 'checked' : '') +
    ' onchange="toggleCompact()">compact</label>';
  KINDS.forEach((k) => {
    h +=
      '<button class="fbtn" data-kind="' +
      k +
      '" onclick="toggleKind(\'' +
      k +
      '\')">' +
      KIND_LABELS[k] +
      '</button>';
  });
  h += '</div></div>';

  // Detail controls truncation and folding:
  //   full    → no truncation, nothing folded
  //   high    → no truncation, fold tool/result/thinking (default)
  //   low     → truncate to 500, fold tool/result/thinking
  //   minimal → truncate to 120, fold everything except user/assistant
  const LIM = { full: Infinity, high: Infinity, low: 500, minimal: 120 }[detail];
  const FOLD_ALL = detail === 'minimal';
  const NO_FOLD = detail === 'full';

  // Sticky header row labeling the meta columns on the right. Each
  // label is clickable — clicking sorts the message list by that
  // column. Default is date-asc (chronological); click again reverses.
  const ms = sortState.messages;
  const active = (col) => (ms.col === col ? ' active' : '');
  // Spans, not headers, so the direction goes in the name, not aria-sort.
  const sortAttrs = (col) => {
    const dir = ms.col === col ? (ms.desc ? ', sorted descending' : ', sorted ascending') : '';
    return (
      '" data-msg-sort="' +
      col +
      '" role="button" tabindex="0" aria-label="sort by ' +
      col +
      dir +
      '">'
    );
  };
  h +=
    '<div class="msg-header">' +
    '<span class="msg-header-lbl">message</span>' +
    '<span class="msg-meta">' +
    '<span class="msg-tm msg-sort' +
    active('date') +
    sortAttrs('date') +
    'date</span>' +
    '<span class="msg-sort' +
    active('who') +
    sortAttrs('who') +
    'who</span>' +
    '<span class="msg-tk msg-sort' +
    active('tokens') +
    sortAttrs('tokens') +
    'tokens</span>' +
    '</span></div>';
  h += '<div id="msg-list"></div>';
  M.innerHTML = h;
  applyKinds();

  // Draw through the message to scroll to, the rest when idle: the one
  // being read before this render, else the first match.
  let at = keep ? groups.findIndex((g) => g.includes(keep.msg)) : -1;
  const jump = at < 0 && re && !q;
  if (jump) at = groups.findIndex((g) => g.includes(hits[0]));
  transcript.groups = groups;
  transcript.drawn = 0;
  transcript.ctx = { re, LIM, FOLD_ALL, NO_FOLD };
  drawGroups(Math.max(at, 0) + 30);
  M.scrollTop = 0;
  if (jump) jumpMatch(1);
  else if (at >= 0) M.scrollBy(0, $('#msg-list').children[at].getBoundingClientRect().top - keep.y);
  drawWhenIdle(groups);
}

// Append the next `n` groups of the transcript to the list.
function drawGroups(n) {
  const { groups, drawn, ctx } = transcript;
  const next = groups.slice(drawn, drawn + n);
  transcript.drawn += next.length;
  $('#msg-list').insertAdjacentHTML('beforeend', next.map((g) => groupHtml(g, ctx)).join(''));
}
const whenIdle =
  window.requestIdleCallback || ((cb) => setTimeout(() => cb({ timeRemaining: () => 5 }), 0));
// Draw what is left of `groups` between frames, until a later render
// replaces them.
function drawWhenIdle(groups) {
  if (transcript.drawn >= groups.length) return;
  whenIdle((deadline) => {
    if (view !== 'messages' || !transcript || transcript.groups !== groups) return;
    do drawGroups(10);
    while (transcript.drawn < groups.length && deadline.timeRemaining() > 2);
    drawWhenIdle(groups);
  });
}

function groupHtml(grp, { re, LIM, FOLD_ALL, NO_FOLD }) {
  const first = grp[0];
  let body = groupText(grp);
  const hasMatch = re && body.search(re) >= 0;
  // A search shows every match, so it isn't truncated.
  if (!re && body.length > LIM) {
    body = body.slice(0, LIM) + '\n… (truncated, switch detail to see more)';
  }
  const cls = first.kind === 'User' ? 'msg msg-u' : 'msg';
  const matchCls = hasMatch ? ' msg-match' : '';
  const tc =
    {
      User: 'tg-u',
      Assistant: 'tg-a',
      ToolUse: 'tg-t',
      ToolResult: 'tg-r',
      Thinking: 'tg-k',
      System: 'tg-s',
    }[first.kind] || 'tg-s';
  const lb =
    first.kind === 'ToolUse' ? first.tool_name || 'tool' : KIND_LABELS[first.kind] || first.kind;
  const dm = first.kind === 'ToolResult' || first.kind === 'System' ? ' dim' : '';
  const tkSum = grp.reduce((a, x) => a + (x.tokens ? x.tokens.input + x.tokens.output : 0), 0);
  const tk = tkSum ? '<span class="msg-tk">' + ft(tkSum) + '</span>' : '';
  const tm = first.timestamp ? '<span class="msg-tm">' + fd(first.timestamp) + '</span>' : '';
  const mergeTag = grp.length > 1 ? '<span class="msg-merge">×' + grp.length + '</span>' : '';
  const ct = re ? hl(body, re) : hlCode(body);
  let fold;
  if (NO_FOLD) fold = false;
  else if (FOLD_ALL) fold = first.kind !== 'User' && !hasMatch;
  else
    fold =
      (first.kind === 'ToolUse' || first.kind === 'ToolResult' || first.kind === 'Thinking') &&
      !hasMatch;
  let out;
  // Header strip: meta lives in a single fixed-column block on the
  // right (date | who-tag | tokens). Mirrors the column convention
  // used everywhere else in the app — date first, then identity, then
  // numeric. Keeps the body's left edge clean.
  const meta =
    '<span class="msg-meta">' +
    tm +
    '<span class="tg ' +
    tc +
    '">' +
    esc(lb) +
    '</span>' +
    tk +
    '</span>';
  if (fold) {
    const preview = esc(body.slice(0, 120).split('\n')[0]);
    out =
      '<details class="' +
      cls +
      matchCls +
      '" data-msgkind="' +
      first.kind +
      '"><summary class="msg-h">' +
      mergeTag +
      '<span class="msg-preview' +
      dm +
      '">' +
      preview +
      '</span>' +
      meta +
      '</summary><div class="msg-b' +
      dm +
      '">' +
      ct +
      '</div></details>';
  } else {
    out =
      '<div class="' +
      cls +
      matchCls +
      '" data-msgkind="' +
      first.kind +
      '"><div class="msg-h">' +
      mergeTag +
      meta +
      '</div><div class="msg-b' +
      dm +
      '">' +
      ct +
      '</div></div>';
  }
  return out;
}

// Focus the next (1) or previous (-1) match, skipping hidden kinds.
function jumpMatch(dir) {
  const cur = M.querySelector('.msg-focus');
  // rMessages draws through the first match; going further needs them all.
  if (cur || dir < 0) drawGroups(Infinity);
  const els = [...M.querySelectorAll('.msg-match')].filter((el) => el.offsetParent);
  if (!els.length) return;
  if (cur) cur.classList.remove('msg-focus');
  const i = els.indexOf(cur);
  const el = els[i < 0 ? (dir > 0 ? 0 : els.length - 1) : (i + dir + els.length) % els.length];
  el.classList.add('msg-focus');
  el.scrollIntoView({ block: 'center', behavior: cur ? 'smooth' : 'instant' });
  if (el.tagName === 'DETAILS') el.open = true;
}

// --- Dashboard aggregation (memoized) ---
//
// Single walk over every session in scope, producing the bundle of
// derived structures the dashboard consumes (totals, by-model,
// by-project, by-day, by-hour, top-N sessions). Cached because none of
// the dashboard's interactive affordances (sort, expand, navigation
// back) actually change the underlying numbers — only filter changes do.
function dashAggKeyOf() {
  return JSON.stringify([cp, cs, dateFrom, dateTo, [...modelFilters].sort()]);
}
function computeDashAgg() {
  const key = dashAggKeyOf();
  if (data.agg && data.agg.key === key) return data.agg;
  let ts = 0,
    tm = 0,
    tc = 0,
    ti = 0,
    to = 0,
    tcr = 0,
    tcc = 0;
  const byProject = [];
  const byModel = {};
  const byDay = {};
  const byProjectMap = {};
  const byHour = {};
  const byTool = {};
  const activeDays = new Set();
  let projCount = 0;
  let maxDayTokens = 0;
  const allSessions = [];
  for (let h = 0; h < 24; h++)
    byHour[h] = { input: 0, output: 0, cache_read: 0, cache_create: 0, _cost: 0, _count: 0 };
  data.projects.forEach((p, pi) => {
    if (cp != null && pi !== cp) return;
    let pc = 0,
      psess = 0,
      pmsgs = 0,
      ptok = 0,
      pin = 0,
      pout = 0,
      pcr = 0,
      pcc = 0,
      pci = 0,
      pco = 0,
      pccr = 0,
      pccc = 0,
      pLast = '',
      pdur = 0;
    p.sessions.forEach((s, si) => {
      if (cs != null && si !== cs) return;
      if (!inDate(s.started_at) || !inModel(s)) return;
      allSessions.push({ p, s, pi, si });
      const tin = s.total_input_tokens || 0;
      const tout = s.total_output_tokens || 0;
      const tcache_r = s.total_cache_read || 0;
      const tcache_w = s.total_cache_create || 0;
      const tcost = s.cost || 0;
      const ci = s.cost_input || 0;
      const co = s.cost_output || 0;
      const ccr = s.cost_cache_read || 0;
      const ccc = s.cost_cache_create || 0;
      const tokSum = tin + tout + tcache_r + tcache_w;
      const sdur = durMs(s);
      ts++;
      tm += s.msg_count;
      tc += tcost;
      ti += tin;
      to += tout;
      tcr += tcache_r;
      tcc += tcache_w;
      pc += tcost;
      psess++;
      pmsgs += s.msg_count;
      ptok += tokSum;
      pdur += sdur;
      pin += tin;
      pout += tout;
      pcr += tcache_r;
      pcc += tcache_w;
      pci += ci;
      pco += co;
      pccr += ccr;
      pccc += ccc;
      if (s.started_at && s.started_at > pLast) pLast = s.started_at;
      const mod = modelOf(s);
      const mRec =
        byModel[mod] ||
        (byModel[mod] = {
          sessions: 0,
          msgs: 0,
          tokens: 0,
          cost: 0,
          lastActive: '',
          input: 0,
          output: 0,
          cache_read: 0,
          cache_create: 0,
          duration: 0,
          cost_input: 0,
          cost_output: 0,
          cost_cache_read: 0,
          cost_cache_create: 0,
        });
      mRec.sessions++;
      mRec.msgs += s.msg_count;
      mRec.tokens += tokSum;
      mRec.cost += tcost;
      mRec.input += tin;
      mRec.output += tout;
      mRec.cache_read += tcache_r;
      mRec.cache_create += tcache_w;
      mRec.duration += sdur;
      mRec.cost_input += ci;
      mRec.cost_output += co;
      mRec.cost_cache_read += ccr;
      mRec.cost_cache_create += ccc;
      if (s.started_at && s.started_at > mRec.lastActive) mRec.lastActive = s.started_at;
      // msgs + session counts per day are still keyed on `started_at`
      // (a session is "one session" regardless of how it's distributed
      // across midnights). Token + cost bucketing is handled below in
      // the daily.rows pass so cross-midnight tokens attribute to the
      // calendar day the message actually landed on.
      const startDay = dayStr(s.started_at);
      if (startDay) {
        const dRec = byDay[startDay] || (byDay[startDay] = emptyDay());
        dRec.msgs += s.msg_count;
        dRec.sessions++;
        activeDays.add(startDay);
      }
      const rows = s.hourly;
      if (rows && rows.length) {
        let sessTok = 0;
        for (const r of rows) sessTok += r[1] + r[2] + r[3] + r[4];
        const costPerTok = sessTok > 0 ? tcost / sessTok : 0;
        for (const r of rows) {
          // UTC hour — the heatmap/day buckets key on UTC days (same
          // as the daily rollup), so the hour chart must match or the
          // dashboard panels disagree about where tokens landed.
          const hour = new Date(r[0] * 1000).getUTCHours();
          const b = byHour[hour];
          b.input += r[1];
          b.output += r[2];
          b.cache_read += r[3];
          b.cache_create += r[4];
          b._cost += (r[1] + r[2] + r[3] + r[4]) * costPerTok;
          b._count++;
        }
      }
      // Tool invocation counts — summed across the in-scope sessions
      // and rendered as the pie's "by tool" mode.
      if (s.tool_counts) {
        for (const [name, n] of Object.entries(s.tool_counts)) {
          byTool[name] = (byTool[name] || 0) + n;
        }
      }
    });
    if (psess > 0) {
      projCount++;
      byProject.push({
        name: p.name,
        pi,
        sessions: psess,
        msgs: pmsgs,
        tokens: ptok,
        cost: pc,
        lastActive: pLast,
        input: pin,
        output: pout,
        cache_read: pcr,
        cache_create: pcc,
        duration: pdur,
        cost_input: pci,
        cost_output: pco,
        cost_cache_read: pccr,
        cost_cache_create: pccc,
      });
      byProjectMap[p.name] = {
        input: pin,
        output: pout,
        cache_read: pcr,
        cache_create: pcc,
        cost: pc,
        msgs: pmsgs,
        sessions: psess,
        tokens: ptok,
      };
    }
  });
  // Token + cost per day come from the daily rollup — the same cache preaggs that
  // back `ccaudit daily`. Preaggs are keyed on (day, model, project)
  // with cross-session dedup applied at build time, so a session that
  // spans midnight attributes to both days correctly.
  //
  // Filters: project scope maps to a project-name allow-set; date and
  // model filters replay the dropdown state against each row's day
  // string / model name.
  //
  // Session scope has no per-session dimension in it (preaggs fold
  // sessions together). For a scope that small the heatmap is a
  // decoration anyway, so fall back to the session's own `hourly`
  // rolled up per UTC day with cost distributed proportional to tokens.
  if (cs != null) {
    const one = allSessions.length === 1 ? allSessions[0].s : null;
    if (one && one.hourly && one.hourly.length) {
      let sessTok = 0;
      for (const r of one.hourly) sessTok += r[1] + r[2] + r[3] + r[4];
      const costPerTok = sessTok > 0 ? (one.cost || 0) / sessTok : 0;
      for (const r of one.hourly) {
        const day = new Date(r[0] * 1000).toISOString().slice(0, 10);
        const dRec = byDay[day] || (byDay[day] = emptyDay());
        const rowTok = r[1] + r[2] + r[3] + r[4];
        dRec.input += r[1];
        dRec.output += r[2];
        dRec.cache_read += r[3];
        dRec.cache_create += r[4];
        dRec.tokens += rowTok;
        dRec.cost += rowTok * costPerTok;
        if (dRec.tokens > maxDayTokens) maxDayTokens = dRec.tokens;
        activeDays.add(day);
      }
    }
  } else {
    const { daily } = data;
    // Allowed project indices into daily.p — matches by name against the
    // same prettified slug used on both sides (see `prettify_project_name`
    // in source/claude_code.rs).
    const allowProj = new Set();
    data.projects.forEach((p, pi) => {
      if (cp != null && pi !== cp) return;
      const idx = daily.p.indexOf(p.name);
      if (idx >= 0) allowProj.add(idx);
    });
    for (const row of daily.rows) {
      const [di, pi, mi, inp, out, cr, cw, cost] = row;
      if (!allowProj.has(pi)) continue;
      const day = daily.d[di];
      if (dateFrom && day < dateFrom) continue;
      if (dateTo && day > dateTo) continue;
      if (!inModel({ model: daily.m[mi] })) continue;
      const dRec = byDay[day] || (byDay[day] = emptyDay());
      dRec.input += inp;
      dRec.output += out;
      dRec.cache_read += cr;
      dRec.cache_create += cw;
      dRec.tokens += inp + out + cr + cw;
      dRec.cost += cost;
      if (dRec.tokens > maxDayTokens) maxDayTokens = dRec.tokens;
      activeDays.add(day);
    }
  }
  const nDays = Math.max(1, activeDays.size);
  for (let h = 0; h < 24; h++) {
    const b = byHour[h];
    b.input /= nDays;
    b.output /= nDays;
    b.cache_read /= nDays;
    b.cache_create /= nDays;
    b._cost /= nDays;
    b._days = activeDays.size;
  }
  byProject.sort((a, b) => b.cost - a.cost);
  allSessions.sort((a, b) => b.s.cost - a.s.cost);
  data.agg = {
    key,
    ts,
    tm,
    tc,
    ti,
    to,
    tcr,
    tcc,
    byProject,
    byModel,
    byDay,
    byProjectMap,
    byHour,
    byTool,
    projCount,
    maxDayTokens,
    allSessions,
  };
  return data.agg;
}

// --- Dashboard view ---
function rDash() {
  // Aggregation is the expensive part of rDash — running it on every
  // render (sort click, expand-more click, navigation back to dash)
  // wastes work since none of those actions invalidate the underlying
  // numbers. Cache keyed on the inputs that actually shape the result.
  const agg = computeDashAgg();
  const {
    ts,
    tm,
    tc,
    ti,
    to,
    tcr,
    tcc,
    byProject,
    byModel,
    byDay,
    byProjectMap,
    byHour,
    byTool,
    projCount,
    maxDayTokens,
    allSessions,
  } = agg;

  let h = '<div class="dash">';

  // Overview cards
  h += '<h2>overview</h2><div class="cards">';
  h +=
    '<div class="card"><div class="card-val">' +
    ft(ts) +
    '</div><div class="card-lbl">sessions</div></div>';
  h +=
    '<div class="card"><div class="card-val">' +
    ft(tm) +
    '</div><div class="card-lbl">messages</div></div>';
  h +=
    '<div class="card"><div class="card-val">' +
    ft(projCount) +
    '</div><div class="card-lbl">projects</div></div>';
  h +=
    '<div class="card"><div class="card-val green">' +
    fc(tc) +
    '</div><div class="card-lbl">estimated cost</div></div>';
  h +=
    '<div class="card"><div class="card-val">' +
    ft(ti) +
    '</div><div class="card-lbl">input tokens</div></div>';
  h +=
    '<div class="card"><div class="card-val">' +
    ft(to) +
    '</div><div class="card-lbl">output tokens</div></div>';
  h +=
    '<div class="card"><div class="card-val">' +
    ft(tcc) +
    '</div><div class="card-lbl">cache write</div></div>';
  h +=
    '<div class="card"><div class="card-val">' +
    ft(tcr) +
    '</div><div class="card-lbl">cache read</div></div>';
  h += '</div>';

  // Charts: big pie on the left spanning both rows; histogram on top
  // right; github-style heatmap bottom right. Full-width.
  h += '<h2>at a glance</h2>';
  h += '<div class="dash-charts">';
  // Pie chart panel: toggle buttons double as the section label; no
  // redundant "by model" / "by tool" heading.
  const pieData = pieMode === 'tool' ? byTool : byModel;
  h +=
    '<div class="chart-panel pie-panel"><div class="panel-head"><div class="pie-toggle">' +
    buildModeToggle(
      [
        ['model', 'model', 'm'],
        ['tool', 'tool', 't'],
      ],
      pieMode,
      'setPieMode'
    ) +
    '</div></div>' +
    buildPie(pieData, pieMode) +
    '</div>';
  h +=
    '<div class="chart-panel hist-panel"><div class="panel-head"><h3>tokens by</h3><div class="hist-toggle">';
  h += buildModeToggle(
    [
      ['day', 'day', 'y'],
      ['project', 'project', 'p'],
      ['hour', 'hour', 'H'],
    ],
    histMode,
    'setHistMode'
  );
  h += '</div></div>';
  if (histMode === 'hour') {
    h += buildHist(byHour, 'hour', CATS_TOKENS);
  } else {
    h += buildHist(histMode === 'project' ? byProjectMap : byDay, histMode, CATS_TOKENS);
  }
  h += '</div>';
  h +=
    '<div class="chart-panel heat-panel"><h3>activity</h3>' +
    buildHeatmap(byDay, maxDayTokens) +
    '</div>';
  h += '</div>';

  // Breakdown tables — rendered through the unified buildTable so they
  // share columns/sort/tooltips with the landing/sessions views. Tables
  // that would degenerate to a single row under the current scope are
  // skipped (e.g. by-project under project scope, all three under
  // session scope) instead of taking up screen real estate.

  // By model. Always shown — even a single-session scope can split
  // into multiple models if the session used more than one.
  const modelRows = Object.entries(byModel).map(([m, d]) => ({
    date: d.lastActive,
    identity: m,
    sessions: cs != null ? null : d.sessions,
    messages: d.msgs,
    tokens: d.tokens,
    cost: d.cost,
    duration: d.duration,
    breakdown: {
      input: d.input,
      output: d.output,
      cache_read: d.cache_read,
      cache_create: d.cache_create,
    },
    costBreakdown: {
      input: d.cost_input,
      output: d.cost_output,
      cache_read: d.cost_cache_read,
      cache_create: d.cost_cache_create,
    },
    dataModel: m,
  }));
  h += '<h2>by model</h2>' + buildTable('dashByModel', 'Models', modelRows);

  // By session — only meaningful when more than one session can show
  // up. Hidden under session scope.
  if (cs == null) {
    const sessionRows = allSessions.map((ref) => sessionRow(ref, true));
    h += '<h2>by session</h2>' + buildTable('dashBySession', 'Sessions', sessionRows);
  }

  // By project — only meaningful at universal scope. Hidden under
  // project or session scope (both reduce to a single row).
  if (cp == null) {
    const projectRows = byProject.map((p) => ({
      date: p.lastActive,
      identity: p.name,
      sessions: p.sessions,
      messages: p.msgs,
      tokens: p.tokens,
      cost: p.cost,
      duration: p.duration,
      breakdown: {
        input: p.input,
        output: p.output,
        cache_read: p.cache_read,
        cache_create: p.cache_create,
      },
      costBreakdown: {
        input: p.cost_input,
        output: p.cost_output,
        cache_read: p.cost_cache_read,
        cache_create: p.cost_cache_create,
      },
      click: 'oP(' + p.pi + ')',
    }));
    h += '<h2>by project</h2>' + buildTable('dashByProject', 'Projects', projectRows);
  }

  h += '</div>';
  M.innerHTML = h;
}

function buildHeatmap(byDay, maxTokens) {
  // Grid is anchored to UTC midnights: byDay keys are UTC day strings
  // (daily rows / started_at prefixes), so the cell keys must be UTC
  // too — local midnight would shift every key by a day for UTC+
  // viewers and silently drop the current UTC day's activity.
  const today = new Date();
  const dayMs = 86400000;
  const end = new Date(today);
  end.setUTCHours(0, 0, 0, 0);
  const startOff = end.getUTCDay();
  const start = new Date(end.getTime() - (52 * 7 + startOff) * dayMs);

  // Fall back to scanning byDay if caller didn't pre-compute the max.
  if (maxTokens == null) {
    maxTokens = 0;
    for (const k in byDay) {
      if (byDay[k].tokens > maxTokens) maxTokens = byDay[k].tokens;
    }
  }

  let h =
    '<div class="heatmap-wrap"><div class="heatmap" role="group" aria-label="daily activity — arrows move, enter filters to that day">';
  // Pre-build YYYY-MM-DD strings for the 53*7 cells in one UTC pass.
  // toISOString() is expensive; compute it once per cell up-front.
  const keys = new Array(53 * 7);
  const cur = new Date(start);
  for (let i = 0; i < keys.length; i++) {
    keys[i] = cur.toISOString().slice(0, 10);
    cur.setTime(cur.getTime() + dayMs);
  }
  let idx = 0;

  for (let w = 0; w < 53; w++) {
    h += '<div class="heatmap-col">';
    for (let d = 0; d < 7; d++) {
      const key = keys[idx++];
      const data = byDay[key];
      let lvl = '';
      if (data) {
        const ratio = maxTokens > 0 ? data.tokens / maxTokens : 0;
        if (ratio > 0.75) lvl = ' l4';
        else if (ratio > 0.4) lvl = ' l3';
        else if (ratio > 0.15) lvl = ' l2';
        else lvl = ' l1';
      }
      const tip = data
        ? key +
          '|' +
          ft(data.tokens) +
          ' tok|' +
          ft(data.msgs) +
          ' msgs|' +
          data.sessions +
          ' sessions|' +
          fc(data.cost)
        : key + '|no activity';
      // Only active days rove; 371 mostly-empty stops is not navigation.
      h +=
        '<div class="heatmap-cell' +
        lvl +
        '" data-tip="' +
        esc(tip) +
        '" data-day="' +
        key +
        '"' +
        (data
          ? ' role="button" tabindex="-1" aria-label="' +
            esc(key + ', ' + ft(data.tokens) + ' tokens, ' + data.sessions + ' sessions') +
            '"'
          : ' aria-hidden="true"') +
        '></div>';
    }
    h += '</div>';
  }
  h += '</div>';
  h += '<div class="heatmap-tip" id="htip"></div>';

  h += '<div class="heatmap-lbl" aria-hidden="true"><span>less</span>';
  h += '<div class="heatmap-cell"></div>';
  h += '<div class="heatmap-cell l1"></div>';
  h += '<div class="heatmap-cell l2"></div>';
  h += '<div class="heatmap-cell l3"></div>';
  h += '<div class="heatmap-cell l4"></div>';
  h += '<span>more</span></div>';
  h += '</div>';
  return h;
}

// Chart palette. Reuses theme variables so dark/light themes carry over.
const CHART_COLORS = [
  'var(--accent)',
  'var(--cyan)',
  'var(--green)',
  'var(--yellow)',
  'var(--magenta)',
  'var(--red)',
  '#ffb89a',
  '#c8e0b0',
];

// Default sub-bar category set for day/project modes — the four token
// columns in their standard colors.
const CATS_TOKENS = [
  { key: 'input', color: 'var(--yellow)', label: 'in' },
  { key: 'output', color: 'var(--green)', label: 'out' },
  { key: 'cache_create', color: 'var(--cyan)', label: 'cache-w' },
  { key: 'cache_read', color: 'var(--accent)', label: 'cache-r' },
];

// Pie/donut with mode-aware slice sizing.
//   mode='model' — data is {model: {cost, tokens, ...}}, slices sized by cost
//   mode='tool'  — data is {tool_name: count}, slices sized by count
// Legend column widths stay fixed (grid) so the pct/value align across
// rows regardless of label length.
function buildPie(data, mode) {
  const isTool = mode === 'tool';
  const entries = Object.entries(data)
    .map(([k, v]) => ({ k, value: isTool ? v : v.cost || 0, extra: v }))
    .filter((e) => e.value > 0)
    .sort((a, b) => b.value - a.value);
  const total = entries.reduce((a, e) => a + e.value, 0);
  if (!total) return emptyState('no data');
  // Fill the panel — the SVG scales to 100% width up to a cap, so it
  // lives at roughly the full panel width while the legend stays dense.
  const cx = 100,
    cy = 100,
    r = 90;
  // Subtle dark separators between slices and on the outer ring improve
  // legibility against adjacent same-hue colors. Stroke is shared (group
  // attribute) so the SVG stays compact.
  let svg =
    '<svg class="pie-svg" viewBox="0 0 200 200" preserveAspectRatio="xMidYMid meet"><g stroke="black" stroke-width="0.6" stroke-opacity="0.55" stroke-linejoin="round">';
  let cum = 0;
  const legend = [];
  entries.forEach((e, i) => {
    const frac = e.value / total;
    const color = CHART_COLORS[i % CHART_COLORS.length];
    if (frac >= 0.9995) {
      svg += '<circle cx="' + cx + '" cy="' + cy + '" r="' + r + '" fill="' + color + '"/>';
    } else if (frac > 0) {
      const a1 = cum * 2 * Math.PI;
      const a2 = (cum + frac) * 2 * Math.PI;
      const x1 = cx + r * Math.sin(a1),
        y1 = cy - r * Math.cos(a1);
      const x2 = cx + r * Math.sin(a2),
        y2 = cy - r * Math.cos(a2);
      const large = a2 - a1 > Math.PI ? 1 : 0;
      const tipValue = isTool ? ft(e.value) + ' calls' : fc(e.value);
      const tip = e.k + '|' + (frac * 100).toFixed(1) + '%|' + tipValue;
      // data-model only emitted in model mode so clicking a slice
      // filters by that model. Tool slices don't currently filter.
      const extraAttr = isTool
        ? ''
        : ' data-model="' +
          esc(e.k) +
          '" role="button" tabindex="-1" aria-label="' +
          esc(e.k + ', ' + (frac * 100).toFixed(1) + '%, ' + tipValue) +
          '"';
      svg +=
        '<path d="M ' +
        cx +
        ' ' +
        cy +
        ' L ' +
        x1.toFixed(2) +
        ' ' +
        y1.toFixed(2) +
        ' A ' +
        r +
        ' ' +
        r +
        ' 0 ' +
        large +
        ' 1 ' +
        x2.toFixed(2) +
        ' ' +
        y2.toFixed(2) +
        ' Z" fill="' +
        color +
        '" data-tip="' +
        esc(tip) +
        '"' +
        extraAttr +
        '/>';
    }
    cum += frac;
    legend.push({ k: e.k, frac, value: e.value, color });
  });
  // Outer ring: drawn last so the stroke isn't visually broken by slice
  // edges. Slightly heavier than the radial separators for emphasis.
  svg +=
    '<circle cx="' +
    cx +
    '" cy="' +
    cy +
    '" r="' +
    r +
    '" fill="none" stroke-width="0.8" stroke-opacity="0.7"/>';
  svg += '</g></svg>';
  let h = '<div class="pie-wrap">' + svg + '<div class="pie-legend">';
  legend.forEach(({ k, frac, value, color }) => {
    const pct = (frac * 100).toFixed(frac < 0.1 ? 1 : 0);
    // Four fixed columns (swatch | name | pct | value) so percent and
    // value line up regardless of label length. `value` is cost in
    // model mode, count of calls in tool mode.
    const valueStr = isTool ? ft(value) : fc(value);
    h +=
      '<div class="pie-item"><span class="pie-sw" style="background:' +
      color +
      '"></span><span class="pie-name">' +
      esc(k) +
      '</span><span class="pie-pct">' +
      pct +
      '%</span><span class="pie-cost">' +
      valueStr +
      '</span></div>';
  });
  h += '</div></div>';
  return h;
}

// Round a number up to a tight 2-significant-figure ceiling. Keep the
// result on an even step so the ½-midpoint label stays clean. e.g.
// 7M→7M, 7.25M→7.4M, 45K→46K. Avoids the fat top-of-chart gap that
// "nearest 1/2/5" rounding creates (7M would jump to 10M).
function niceCeil(n) {
  if (n <= 0) return 1;
  const p = Math.pow(10, Math.floor(Math.log10(n)) - 1);
  return Math.ceil(n / (2 * p)) * 2 * p;
}
// Short y-axis label: 0 / 12K / 3.4M / 1.2B.
function fmtY(n) {
  if (n >= 1e9) return (n / 1e9).toFixed(1) + 'B';
  if (n >= 1e6) return (n / 1e6).toFixed(1) + 'M';
  if (n >= 1e3) return (n / 1e3).toFixed(0) + 'K';
  return String(Math.round(n));
}

// Grouped-bar histogram of token use per day on a LOG₁₀ y-axis.
// Each day renders 4 thin side-by-side bars (in/out/cache-w/cache-r)
// so every category keeps its own visible height regardless of how
// badly cache-r dominates. Log scale on y-axis; bars floor at 1K so
// idle days leave a visible gap.
//
// y-axis: one label per decade between 1K and niceMax (thinned to ~5).
// x-axis: rotated MM-DD every ~12th group (+ last).
function buildHist(data, mode, cats) {
  const entries = Object.entries(data);
  if (!entries.length) return emptyState('no data');
  // Day: chronological, cap last 120. Project: total-token desc, top
  // 30. Time: numeric hour 0..23 sort.
  if (mode === 'project') {
    entries.sort((a, b) => {
      const sum = (o) => cats.reduce((a, c) => a + (o[c.key] || 0), 0);
      return sum(b[1]) - sum(a[1]);
    });
  } else if (mode === 'hour') {
    // Rotate so the day starts at 06:00 (typical wake/work time).
    // Hours < 6 wrap to the end.
    const rot = (h) => (h - 6 + 24) % 24;
    entries.sort((a, b) => rot(Number(a[0])) - rot(Number(b[0])));
  } else {
    entries.sort((a, b) => (a[0] < b[0] ? -1 : 1));
  }
  const show =
    mode === 'project'
      ? entries.slice(0, 16)
      : mode === 'day' && entries.length > 120
        ? entries.slice(-120)
        : entries;
  const labelFor =
    mode === 'day'
      ? (k) => k.slice(5)
      : mode === 'hour'
        ? (k) => String(k).padStart(2, '0') + ':00'
        : (k) => (k.length > 18 ? k.slice(0, 17) + '…' : k);

  const PAD_L = 52,
    PAD_R = 10,
    PAD_T = 8,
    PAD_B = 52;
  const H_CHART = 220;
  // Fixed viewBox width + bars sized to fill it. Aspect ratio stays
  // constant so CSS width:100%+height:auto gives a chart that fills
  // both panel dimensions without distortion and without clipping.
  const nCats = cats.length || 1;
  const subGap = nCats > 1 ? 1 : 0;
  const TARGET_CHART_W = 880;
  const perGroup = TARGET_CHART_W / show.length;
  const dayGap = Math.max(2, perGroup * 0.2);
  const groupW = perGroup - dayGap;
  const subW = Math.max(1, (groupW - (nCats - 1) * subGap) / nCats);
  const chartW = TARGET_CHART_W;
  const W = PAD_L + chartW + PAD_R;
  const H = PAD_T + H_CHART + PAD_B;

  // Max over any category on any entry — the y-axis top.
  let maxSeg = 0;
  show.forEach((e) => {
    const v = e[1];
    cats.forEach((c) => {
      const h = v[c.key] || 0;
      if (h > maxSeg) maxSeg = h;
    });
  });
  const floor = 1000;
  const logFloor = Math.log10(floor);
  const logMax = Math.max(logFloor + 1, Math.ceil(Math.log10(Math.max(maxSeg, 10))));
  const logRange = logMax - logFloor;
  const niceMaxLog = Math.pow(10, logMax);
  const niceMaxLin = niceCeil(maxSeg || 1);
  const barPx = histLog
    ? (v) => (v < floor ? 0 : ((Math.log10(v) - logFloor) / logRange) * H_CHART)
    : (v) => (v <= 0 ? 0 : (v / niceMaxLin) * H_CHART);

  let svg = '<svg class="hist-svg" viewBox="0 0 ' + W + ' ' + H + '">';

  // Y-axis: log → one label per decade (thinned to ~5).
  //         linear → 0 / ½max / max.
  if (histLog) {
    const yStride = Math.max(1, Math.ceil(logRange / 5));
    for (let k = 0; k <= logRange; k += yStride) {
      const v = Math.pow(10, logFloor + k);
      const y = PAD_T + H_CHART - (k / logRange) * H_CHART;
      svg +=
        '<line x1="' +
        PAD_L +
        '" y1="' +
        y.toFixed(1) +
        '" x2="' +
        (W - PAD_R) +
        '" y2="' +
        y.toFixed(1) +
        '" stroke="var(--border)" stroke-width="0.5"/>';
      svg +=
        '<text x="' +
        (PAD_L - 4) +
        '" y="' +
        (y + 3).toFixed(1) +
        '" font-size="9" fill="var(--fg3)" text-anchor="end">' +
        fmtY(v) +
        '</text>';
    }
    const y = PAD_T;
    svg +=
      '<line x1="' +
      PAD_L +
      '" y1="' +
      y +
      '" x2="' +
      (W - PAD_R) +
      '" y2="' +
      y +
      '" stroke="var(--border)" stroke-width="0.5"/>';
    svg +=
      '<text x="' +
      (PAD_L - 4) +
      '" y="' +
      (y + 3) +
      '" font-size="9" fill="var(--fg3)" text-anchor="end">' +
      fmtY(niceMaxLog) +
      '</text>';
  } else {
    [0, niceMaxLin / 2, niceMaxLin].forEach((v) => {
      const y = PAD_T + H_CHART - (v / niceMaxLin) * H_CHART;
      svg +=
        '<line x1="' +
        PAD_L +
        '" y1="' +
        y.toFixed(1) +
        '" x2="' +
        (W - PAD_R) +
        '" y2="' +
        y.toFixed(1) +
        '" stroke="var(--border)" stroke-width="0.5"/>';
      svg +=
        '<text x="' +
        (PAD_L - 4) +
        '" y="' +
        (y + 3).toFixed(1) +
        '" font-size="9" fill="var(--fg3)" text-anchor="end">' +
        fmtY(v) +
        '</text>';
    });
  }

  // Hour mode: label every 3 hours (0/3/6/9/12/15/18/21) so rotated
  // "HH:00" text doesn't collide. Other modes: aim for ~12 labels.
  const xStride = mode === 'hour' ? 3 : Math.max(1, Math.ceil(show.length / 12));
  const lastIdx = show.length - 1;

  show.forEach((entry, i) => {
    const k = entry[0],
      v = entry[1];
    const gx = PAD_L + i * (groupW + dayGap);
    cats.forEach((cat, j) => {
      const h = v[cat.key] || 0;
      const bh = barPx(h);
      if (bh <= 0) return;
      const bx = gx + j * (subW + subGap);
      const by = PAD_T + H_CHART - bh;
      svg +=
        '<rect x="' +
        bx.toFixed(1) +
        '" y="' +
        by.toFixed(1) +
        '" width="' +
        subW +
        '" height="' +
        bh.toFixed(1) +
        '" fill="' +
        cat.color +
        '"/>';
    });

    // Label strategy: project always labels every bar; day + hour use stride.
    const doLabel = mode === 'project' || i % xStride === 0 || i === lastIdx;
    if (doLabel) {
      const lx = gx + groupW / 2;
      const ly = PAD_T + H_CHART + 8;
      svg +=
        '<text x="' +
        lx.toFixed(1) +
        '" y="' +
        ly +
        '" font-size="9" fill="var(--fg3)" text-anchor="end" transform="rotate(-55 ' +
        lx.toFixed(1) +
        ' ' +
        ly +
        ')">' +
        esc(labelFor(k)) +
        '</text>';
    }

    // Tooltip: one line per category, plus total + (cost if available).
    const hdr = mode === 'hour' ? String(k).padStart(2, '0') + ':00' : k;
    let total = 0;
    const catLines = cats.map((c) => {
      const h = v[c.key] || 0;
      total += h;
      return c.label + ': ' + ft(Math.round(h));
    });
    let tip = hdr + '|' + catLines.join('|') + '|total: ' + ft(Math.round(total));
    if (v.cost != null) tip += '|cost: ' + fc(v.cost);
    else if (v._cost != null) tip += '|cost: ' + fc(v._cost);
    // Only day bars are click-to-filter, so only they are focusable.
    const clickAttr =
      mode === 'day'
        ? ' data-day="' +
          k +
          '" role="button" tabindex="-1" aria-label="' +
          esc(k + ', ' + ft(Math.round(total)) + ' tokens') +
          '"'
        : '';
    svg +=
      '<rect class="hist-hit" x="' +
      gx.toFixed(1) +
      '" y="' +
      PAD_T +
      '" width="' +
      groupW +
      '" height="' +
      H_CHART +
      '" fill="transparent" data-tip="' +
      esc(tip) +
      '"' +
      clickAttr +
      '/>';
  });

  svg += '</svg>';
  // Legend generated from cats. Truncate long labels (model names).
  const legend = cats
    .map((c) => {
      const l = c.label.length > 22 ? c.label.slice(0, 21) + '…' : c.label;
      return (
        '<span><span class="pie-sw" style="background:' + c.color + '"></span>' + esc(l) + '</span>'
      );
    })
    .join('');
  const scalePart = histLog ? 'log₁₀ · ≥1K' : 'linear';
  // Hour mode buckets by UTC (matches the day/heatmap keys) — say so.
  const prefix = mode === 'hour' ? 'avg/day · UTC · ' : '';
  const toggle =
    '<button class="pbtn hist-log-toggle" onclick="toggleHistLog()" title="toggle log/linear scale (L)">' +
    prefix +
    scalePart +
    '</button>';
  return (
    '<div class="hist-wrap">' +
    svg +
    '</div>' +
    '<div class="hist-legend">' +
    legend +
    '<span style="margin-left:auto">' +
    toggle +
    '</span>' +
    '</div>'
  );
}

// Instant, native-feel tooltip for any chart element carrying data-tip.
// Pipe-separated fields render one per line; first field is treated as
// the "header" (typically the date).
document.addEventListener('mouseover', (e) => {
  const el = e.target.closest && e.target.closest('[data-tip]');
  if (!el) return;
  const tip = $('#htip');
  if (!tip) return;
  const parts = el.getAttribute('data-tip').split('|');
  // Build with DOM nodes + textContent (never innerHTML): getAttribute
  // entity-decodes, so any build-time esc() is already undone here. Using
  // textContent makes HTML injection from project/tool/model names
  // impossible while keeping the one-field-per-line layout.
  tip.replaceChildren();
  const date = document.createElement('div');
  date.className = 'tip-date';
  date.textContent = parts[0];
  tip.appendChild(date);
  parts.slice(1).forEach((p) => {
    const row = document.createElement('div');
    row.textContent = p;
    tip.appendChild(row);
  });
  tip.style.display = 'block';
  const r = el.getBoundingClientRect();
  tip.style.left = r.left + 'px';
  tip.style.top = r.top - tip.offsetHeight - 6 + 'px';
});
document.addEventListener('mouseout', (e) => {
  const el = e.target.closest && e.target.closest('[data-tip]');
  if (el) {
    const tip = $('#htip');
    if (tip) tip.style.display = 'none';
  }
});

// Single delegated click handler:
//   1. Resume button → copy `claude -r <id>` to the clipboard.
//   2. Dropdown button → toggle its menu (close any others).
//   3. Dropdown item → select, update label, dispatch by data-drop id.
//   4. Elsewhere → close any open menus.
//   5. Heatmap day / pie slice → apply filter.
document.addEventListener('click', (e) => {
  if (!e.target.closest) return;

  // Resume button: the command is read back from the data attribute
  // (getAttribute entity-decodes, and it's never eval'd), so a hostile
  // session id can't escape into script.
  const rb = e.target.closest('[data-resume]');
  if (rb) {
    navigator.clipboard.writeText(rb.getAttribute('data-resume'));
    rb.textContent = 'copied!';
    e.stopPropagation();
    return;
  }

  // Session message viewer: a sticky header row above the messages has
  // three click-to-sort cells (date/who/tokens). Click toggles direction
  // on the same column; otherwise switches column to its default dir.
  const mh = e.target.closest('[data-msg-sort]');
  if (mh) {
    const col = mh.dataset.msgSort;
    const ss = sortState.messages;
    if (ss.col === col) ss.desc = !ss.desc;
    else {
      ss.col = col;
      ss.desc = col !== 'date';
    }
    M.scrollTop = 0;
    render();
    e.stopPropagation();
    return;
  }

  // Sortable column header: toggle direction if same column, else select
  // it with the column's default direction. Stops here so the row's own
  // click handler doesn't fire.
  const th = e.target.closest('th.sortable');
  if (th) {
    const v = th.dataset.view,
      col = th.dataset.sort;
    const ss = sortState[v];
    if (ss) {
      if (ss.col === col) ss.desc = !ss.desc;
      else {
        ss.col = col;
        const def = (UCOLS.find((c) => c.key === col) || {}).def;
        ss.desc = def !== 'asc';
      }
      render();
    }
    e.stopPropagation();
    return;
  }

  // Expander chips at the bottom of a table with more rows than its limit.
  const chip = e.target.closest('[data-rows]');
  if (chip) {
    const { rows, view: v } = chip.dataset;
    if (rows === 'more') rowLimit[v] += ROW_LIMITS[v];
    else rowLimit[v] = rows === 'all' ? Infinity : ROW_LIMITS[v];
    render();
    e.stopPropagation();
    return;
  }

  const btn = e.target.closest('.drop-btn');
  if (btn) {
    const wasOpen = !btn.nextElementSibling.classList.contains('hidden');
    closeDrops();
    if (!wasOpen) openDrop(btn.closest('.drop'));
    e.stopPropagation();
    return;
  }

  const item = e.target.closest('.drop-item');
  if (item) {
    const drop = item.closest('.drop');
    const v = item.dataset.v;
    const kind = drop.dataset.drop;
    if (kind === 'model') {
      // Multi-select: keep the menu open so several models can be picked
      // without re-opening between clicks.
      e.stopPropagation();
      toggleModelFilter(v);
    } else {
      const btn = drop.querySelector('.drop-btn');
      closeDrops();
      if (btn) btn.focus();
      if (kind === 'detail') {
        detail = v;
        render();
      } else if (kind === 'source') {
        setSource(v);
      }
    }
    return;
  }

  // Click outside any open menu — close them all.
  if (!e.target.closest('.drop')) closeDrops();

  const d = e.target.closest('[data-day]');
  if (d) {
    setSingleDay(d.getAttribute('data-day'));
    return;
  }
  const m = e.target.closest('[data-model]');
  if (m) {
    setModelFilterOnly(m.getAttribute('data-model'));
    return;
  }
});

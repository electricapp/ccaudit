// Pure helpers — no DOM access, no closures over module state.
//
// Loaded as a separate `<script>` before app.js in the generated
// index.html so the functions are available as globals by the time
// app.js runs. Also loaded standalone by `test.html` so these
// functions can be exercised without any framework or build step.
//
// Anything in this file MUST be:
//   - Deterministic (no Date.now()/Math.random() dependence unless passed in)
//   - Dependency-free (no references to data, view, dateFrom, etc.)
//   - Side-effect-free
// If a function grows a runtime-state dependency, move it out of this file.

// Slugify a project name into a URL-safe token. Lowercase + swap any
// non-alphanum run for '-' + collapse dashes + trim. Stable enough to
// use as the canonical URL identifier.
function slugify(s) {
  return String(s || '')
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/-+/g, '-')
    .replace(/^-|-$/g, '');
}

// One distinct slug per name, in order. Names that slugify alike get a
// numeric suffix, so every slug names exactly one project.
function uniqueSlugs(names) {
  const taken = new Set();
  return names.map((name, i) => {
    const base = slugify(name) || 'p' + i;
    let slug = base;
    for (let n = 2; taken.has(slug); n++) slug = base + '-' + n;
    taken.add(slug);
    return slug;
  });
}

// Insert underscore thousands separator — matches the TUI/CLI formatter.
function ft(n) {
  return String(n).replace(/\B(?=(\d{3})+(?!\d))/g, '_');
}

// Split a string into searchable terms. MUST match `tokenize_into` in
// src/web.rs — divergence shows up as a query that silently matches
// nothing. Cases pinned in test.js. Kept: >=3 chars containing a letter;
// >=2 if any char is non-ASCII; all-digit runs of 2-6 chars.
// \p{Alphabetic}, not \p{L}: vowel signs in Indic and Thai words are marks.
const RE_WORD = /[\p{Alphabetic}\p{N}_]+/gu;
function tokenize(text) {
  const out = [];
  for (const [word] of String(text || '').matchAll(RE_WORD)) {
    // Char by char, as the indexer does: lowercasing a whole string turns
    // a word-final Σ into ς.
    const term = Array.from(word, (c) => c.toLowerCase()).join('');
    const n = [...term].length;
    const keep = /\p{Alphabetic}/u.test(term)
      ? n >= 3 || (n >= 2 && /[^\0-\x7f]/.test(term))
      : /^\d{2,6}$/.test(term);
    if (keep) out.push(term);
  }
  return out;
}

// Index of the first element >= x in a sorted array.
function lowerBound(arr, x) {
  let lo = 0,
    hi = arr.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (arr[mid] < x) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

// Sessions matching `query`, as a Set of positions in index.json order.
// `postings` maps each indexed word to such positions; `words` is its keys,
// sorted. Every term must match. The last one matches as a prefix, because
// it may still be being typed. The index holds session ids whole, so a
// query that starts one matches before being split at its dashes.
function searchIndex(words, postings, query) {
  const startingWith = (prefix) => {
    const hits = new Set();
    for (let i = lowerBound(words, prefix); i < words.length && words[i].startsWith(prefix); i++)
      for (const at of postings[words[i]]) hits.add(at);
    return hits;
  };
  const whole = query.trim().toLowerCase();
  if (!whole) return new Set();
  const direct = startingWith(whole);
  if (direct.size) return direct;
  const terms = tokenize(query);
  if (!terms.length) return new Set();
  const hits = startingWith(terms.pop());
  for (const term of terms) {
    const has = new Set(Object.hasOwn(postings, term) ? postings[term] : []);
    for (const at of hits) if (!has.has(at)) hits.delete(at);
  }
  return hits;
}

// POSIX single-quote a shell word — project paths contain spaces.
function shq(p) {
  return "'" + String(p == null ? '' : p).replace(/'/g, "'\\''") + "'";
}

// Shell command that reopens a session, or null for one that can't be.
// `resume` is the argv web.rs gives; agents look a session up under the
// working directory, so another project's needs a `cd` first.
function resumeCmd(s) {
  if (!s.resume) return null;
  const argv = s.resume.map((a) => (/^[\w@%+=:,./-]+$/.test(a) ? a : shq(a))).join(' ');
  return s.cwd ? 'cd ' + shq(s.cwd) + ' && ' + argv : argv;
}

// Currency formatter — mirrors Rust `write_cost` (report/fmt.rs)
// exactly so CLI and web agree visibly: "<$0.01" only for tiny
// *positive* values, "$0.00" for zero, "-$X.YY" for negatives.
// Cents-first (round once) to dodge fp formatting drift; underscore
// grouping on the dollar portion.
function fc(n) {
  if (n > 0 && n < 0.01) return '<$0.01';
  const cents = Math.round(n * 100);
  const sign = cents < 0 ? '-$' : '$';
  const abs = Math.abs(cents);
  const dol = String(Math.floor(abs / 100)).replace(/\B(?=(\d{3})+(?!\d))/g, '_');
  return sign + dol + '.' + String(abs % 100).padStart(2, '0');
}

// "Mon D HH:MM" local time, the day right-padded by &nbsp; so single-
// and double-digit days line up in a monospace column.
function fd(when) {
  if (!when) return '';
  const d = new Date(when);
  const mo = d.toLocaleString('en', { month: 'short' });
  const day = d.getDate();
  const hh = String(d.getHours()).padStart(2, '0');
  const mm = String(d.getMinutes()).padStart(2, '0');
  const dayPad = day < 10 ? '&nbsp;' + day : String(day);
  return mo + '&nbsp;' + dayPad + '&nbsp;' + hh + ':' + mm;
}

// Minimal HTML escape. Covers element-content contexts (innerHTML) AND
// double-/single-quoted attribute contexts: callers interpolate into
// attributes like data-model="' + esc(...) + '" and data-tip="' + esc(...),
// so a quote in a model/tool/project name must not break out. Escaping
// quotes is harmless in element-content contexts too.
function esc(s) {
  if (!s) return '';
  return s
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

// Human duration from ms: "42s", "5m 12s", "2h 10m", "3d 4h".
function fdur(ms) {
  if (!isFinite(ms) || ms <= 0) return '';
  const s = Math.floor(ms / 1000);
  if (s < 60) return s + 's';
  const m = Math.floor(s / 60);
  if (m < 60) return m + 'm ' + (s % 60) + 's';
  const h = Math.floor(m / 60);
  if (h < 24) return h + 'h ' + (m % 60) + 'm';
  const d = Math.floor(h / 24);
  return d + 'd ' + (h % 24) + 'h';
}

// Case-insensitive pattern for any of `needles`, or null without one.
// Global, for `hl`; test with `t.search(re) >= 0`, which ignores lastIndex.
function matcher(needles) {
  const alts = needles.filter(Boolean).map((s) => s.replace(/[\\^$.*+?()[\]{}|/]/g, '\\$&'));
  return alts.length ? new RegExp(alts.join('|'), 'giu') : null;
}

// Escape `t`, wrapping each match of `re` in <span class="hl">.
function hl(t, re) {
  if (!re) return esc(t);
  let r = '',
    last = 0;
  for (const m of t.matchAll(re)) {
    r += esc(t.slice(last, m.index)) + '<span class="hl">' + esc(m[0]) + '</span>';
    last = m.index + m[0].length;
  }
  return r + esc(t.slice(last));
}

// Fenced-code syntax highlight. Splits on ```lang ... ``` blocks, tokenizes
// inside each, escapes outside. Intentionally tiny — keywords, strings,
// numbers and line comments. Other langs get the code-block styling but no
// keyword coloring. A Map, because `lang` comes from the log: on a plain
// object `constructor` would find Object.prototype's.
const KW = new Map(
  Object.entries({
    js: 'async await break case catch class const continue default delete do else export extends finally for from function if import in instanceof let new null of return super switch this throw try typeof undefined var void while yield true false',
    ts: 'async await break case catch class const continue default delete do else enum export extends finally for from function if implements import in instanceof interface let new null of return super switch this throw try type typeof undefined var void while yield true false',
    py: 'and as assert async await break class continue def del elif else except False finally for from global if import in is lambda None nonlocal not or pass raise return True try while with yield',
    rs: 'as async await break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while',
    go: 'break case chan const continue default defer else fallthrough for func go goto if import interface map package range return select struct switch type var true false nil',
    sh: 'if then else elif fi case esac for while do done in function return exit',
  }).map(([lang, words]) => [lang, new Set(words.split(' '))])
);
KW.set('python', KW.get('py')).set('rust', KW.get('rs')).set('bash', KW.get('sh'));

// Comment, string, number, word — in that order of precedence. A string
// left open runs to the end of the block.
const codeTokens = (comment) => {
  const string = ['"', "'", '`']
    .map((c) => `${c}[^${c}\\\\]*(?:\\\\[^][^${c}\\\\]*)*${c}?`)
    .join('|');
  return new RegExp(`(${comment}.*)|(${string})|(\\d[\\d._xXa-fA-F]*)|([a-zA-Z_$][\\w$]*)`, 'g');
};
const RE_SLASH_LANG = codeTokens('//');
const RE_HASH_LANG = codeTokens('#');
function tok(code, lang) {
  const kws = KW.get(lang);
  const re = /^(py|python|sh|bash)$/.test(lang) ? RE_HASH_LANG : RE_SLASH_LANG;
  let out = '',
    last = 0;
  for (const m of code.matchAll(re)) {
    const [text, comment, string, number, word] = m;
    const cls = comment ? 'cm' : string ? 'st' : number ? 'nm' : kws?.has(word) ? 'kw' : '';
    out += esc(code.slice(last, m.index));
    out += cls ? '<span class="' + cls + '">' + esc(text) + '</span>' : esc(text);
    last = m.index + text.length;
  }
  return out + esc(code.slice(last));
}
const RE_FENCE = /```([a-zA-Z0-9]*)\n?([\s\S]*?)```/g;
function hlCode(text) {
  let out = '',
    last = 0;
  for (const m of text.matchAll(RE_FENCE)) {
    out += esc(text.slice(last, m.index));
    out += '<pre class="code"><code>' + tok(m[2], m[1].toLowerCase()) + '</code></pre>';
    last = m.index + m[0].length;
  }
  return out + esc(text.slice(last));
}

// Session display name — summary preferred; first user message as
// fallback; session id (a UUID) if neither was captured.
function dn(s) {
  return s.summary || s.first_user_msg || s.id;
}

// ── Days ──
//
// A day is a "YYYY-MM-DD" string in the browser's timezone, everywhere:
// filters, charts and labels name the same span of time.
function localDay(ms) {
  const d = new Date(ms);
  const two = (n) => String(n).padStart(2, '0');
  return d.getFullYear() + '-' + two(d.getMonth() + 1) + '-' + two(d.getDate());
}
// Unix seconds at which `day` begins, or the day `plus` days after it. By
// calendar, since a day with a clock change isn't 24 hours.
function dayStart(day, plus = 0) {
  const [y, m, d] = day.split('-').map(Number);
  return new Date(y, m - 1, d + plus).getTime() / 1000;
}

// ── Usage ──
//
// Every figure in the app is a sum over usage rows, laid out by web.rs:
//   [slot, model, input, output, cache_read, cache_create,
//    cost_input, cost_output, cost_cache_read, cost_cache_create]
// `slot` is the unix time of the quarter hour they fall in, `model` a
// position in index.json's models, -1 when unknown.
function newTally() {
  return {
    sessions: 0,
    messages: 0,
    duration: 0,
    tokens: 0,
    input: 0,
    output: 0,
    cache_read: 0,
    cache_create: 0,
    cost: 0,
    cost_input: 0,
    cost_output: 0,
    cost_cache_read: 0,
    cost_cache_create: 0,
    last: 0, // latest activity, in ms
  };
}
function addRow(t, row) {
  const [, , input, output, cache_read, cache_create, ci, co, ccr, ccc] = row;
  t.tokens += input + output + cache_read + cache_create;
  t.input += input;
  t.output += output;
  t.cache_read += cache_read;
  t.cache_create += cache_create;
  t.cost += ci + co + ccr + ccc;
  t.cost_input += ci;
  t.cost_output += co;
  t.cost_cache_read += ccr;
  t.cost_cache_create += ccc;
}
function addTally(t, other) {
  for (const k in t) t[k] = k === 'last' ? Math.max(t.last, other.last) : t[k] + other[k];
}

// The sessions of `refs` that began or used something under the filter, each
// with the usage rows that pass and their tally. `from` and `to` are unix
// seconds, `to` exclusive; `models` a Set of positions, or null for any —
// only usage has a model, so beginning doesn't count when they are given.
function selectSessions(refs, { from, to, models }) {
  const inRange = (secs) => secs >= from && secs < to;
  const everything = from === -Infinity && to === Infinity && !models;
  const out = [];
  for (const ref of refs) {
    const { usage, msg_count } = ref.s;
    const rows = everything
      ? usage
      : usage.filter((r) => inRange(r[0]) && (!models || models.has(r[1])));
    const began = !models && inRange(ref.start / 1000);
    if (!everything && !rows.length && !began) continue;
    const tally = newTally();
    for (const r of rows) addRow(tally, r);
    tally.sessions = 1;
    tally.messages = msg_count;
    tally.duration = Math.max(0, ref.end - ref.start) || 0;
    tally.last = ref.end || ref.start || 0;
    out.push({ ...ref, rows, began, tally });
  }
  return out;
}

// Group what `selectSessions` returned. `projects` and `models` are keyed by
// position, `days` by day, `hours` by hour of the day. A session counts in
// each model it used and each day it began or used something; its messages
// and duration belong to no one of those, so only `total` and `projects`
// have them.
function rollup(selected) {
  const total = newTally(),
    projects = new Map(),
    models = new Map(),
    days = new Map(),
    hours = Array.from({ length: 24 }, newTally),
    tools = new Map();
  const at = (map, key) => {
    let t = map.get(key);
    if (!t) map.set(key, (t = newTally()));
    return t;
  };
  const dates = new Map(); // slot → [day, hour]: Date is slow, slots repeat
  for (const { s, pi, start, rows, began, tally } of selected) {
    addTally(total, tally);
    addTally(at(projects, pi), tally);
    const touched = new Set();
    for (const row of rows) {
      const ms = row[0] * 1000;
      let date = dates.get(ms);
      if (!date) dates.set(ms, (date = [localDay(ms), new Date(ms).getHours()]));
      const m = at(models, row[1]),
        d = at(days, date[0]);
      addRow(m, row);
      addRow(d, row);
      addRow(hours[date[1]], row);
      m.last = Math.max(m.last, ms);
      touched.add(m).add(d);
    }
    if (began) touched.add(at(days, localDay(start)));
    for (const t of touched) t.sessions++;
    for (const [tool, n] of Object.entries(s.tool_counts))
      tools.set(tool, (tools.get(tool) || 0) + n);
  }
  return { total, projects, models, days, hours, tools };
}

// Tooltips for a tally's token and cost cells. Pipe-separated so the
// mouseover handler can split them into its lines.
function tokTip(t) {
  return [
    'Tokens',
    'input: ' + ft(t.input),
    'output: ' + ft(t.output),
    'cache-read: ' + ft(t.cache_read),
    'cache-write: ' + ft(t.cache_create),
  ].join('|');
}
function costTip(t) {
  return [
    'Cost',
    'input: ' + fc(t.cost_input),
    'output: ' + fc(t.cost_output),
    'cache-read: ' + fc(t.cost_cache_read),
    'cache-write: ' + fc(t.cost_cache_create),
  ].join('|');
}

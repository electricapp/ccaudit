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

// Shell command that resumes a session. `claude -r` resolves against the
// project derived from the shell's cwd, so another project's session
// needs a `cd` first; and a subagent transcript isn't resumable itself —
// `resume_id` carries its parent's id.
function resumeCmd(s) {
  const id = (s && (s.resume_id || s.id)) || '';
  const base = 'claude -r ' + id;
  const cwd = s && s.cwd;
  return cwd ? 'cd ' + shq(cwd) + ' && ' + base : base;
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

// "Mon D HH:MM" date with the day right-padded by &nbsp; so single-
// and double-digit days line up in a monospace column.
function fd(iso) {
  if (!iso) return '';
  const d = new Date(iso);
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

function durMs(s) {
  if (!s || !s.started_at || !s.ended_at) return 0;
  const a = Date.parse(s.started_at),
    b = Date.parse(s.ended_at);
  return isFinite(a) && isFinite(b) && b > a ? b - a : 0;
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

// YYYY-MM-DD prefix of an ISO string, or null if too short to be valid.
function dayStr(iso) {
  return iso && iso.length >= 10 ? iso.slice(0, 10) : null;
}

// Fresh heatmap bucket. Populated in two passes: session/msg counts are
// added in the session loop (keyed on `started_at`), then tokens + cost
// are added from DAILY rows (keyed per-message UTC day).
function emptyDay() {
  return {
    tokens: 0,
    input: 0,
    output: 0,
    cache_read: 0,
    cache_create: 0,
    cost: 0,
    msgs: 0,
    sessions: 0,
  };
}

// Lift an IndexSession's per-type token counts into the canonical
// shape used by every list-view row (breakdown tooltip + row.tokens sum).
function tokenParts(s) {
  const input = s.total_input_tokens || 0;
  const output = s.total_output_tokens || 0;
  const cache_read = s.total_cache_read || 0;
  const cache_create = s.total_cache_create || 0;
  return {
    input,
    output,
    cache_read,
    cache_create,
    sum: input + output + cache_read + cache_create,
  };
}

function costParts(s) {
  return {
    input: s.cost_input || 0,
    output: s.cost_output || 0,
    cache_read: s.cost_cache_read || 0,
    cache_create: s.cost_cache_create || 0,
  };
}

// Tooltip strings. Pipe-separated so the mouseover handler can split
// them into the existing multi-line tooltip component.
function tokTip(b) {
  if (!b) return '';
  return (
    'Tokens|input: ' +
    ft(b.input || 0) +
    '|output: ' +
    ft(b.output || 0) +
    '|cache-read: ' +
    ft(b.cache_read || 0) +
    '|cache-write: ' +
    ft(b.cache_create || 0)
  );
}

// Cost cell tooltip. When a per-token-type breakdown is available
// (rows that carry `costBreakdown`), show the real dollar split.
// Otherwise fall back to per-session / per-message / per-1M-tok
// averages so aggregate rows still get useful context.
function costTip(cost, sessions, msgs, tokens, cb) {
  const lines = ['Cost'];
  if (cb) {
    lines.push('input: ' + fc(cb.input || 0));
    lines.push('output: ' + fc(cb.output || 0));
    lines.push('cache-read: ' + fc(cb.cache_read || 0));
    lines.push('cache-write: ' + fc(cb.cache_create || 0));
  } else {
    if (sessions > 0) lines.push('per session: ' + fc(cost / sessions));
    if (msgs > 0) lines.push('per message: ' + fc(cost / msgs));
    if (tokens > 0) lines.push('per 1M tok: ' + fc((cost * 1e6) / tokens));
  }
  return lines.join('|');
}

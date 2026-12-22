// Tiny test harness — 20 lines of describe/it/eq, no framework needed.
// Collects results into the #out element on the host page and
// summarises pass/fail at the bottom.
(function () {
  const out = document.getElementById('out');
  const summary = document.getElementById('summary');
  let pass = 0,
    fail = 0;
  function suite(name, fn) {
    const h = document.createElement('div');
    h.className = 'suite';
    h.textContent = name;
    out.appendChild(h);
    fn();
  }
  function it(name, fn) {
    const line = document.createElement('div');
    try {
      fn();
      line.textContent = '  ok · ' + name;
      line.className = 'ok';
      pass++;
    } catch (e) {
      line.textContent = '  FAIL · ' + name + '  — ' + e.message;
      line.className = 'fail';
      fail++;
    }
    out.appendChild(line);
  }
  function eq(actual, expected, label) {
    const a = JSON.stringify(actual),
      e = JSON.stringify(expected);
    if (a !== e) {
      throw new Error((label ? label + ': ' : '') + 'expected ' + e + ', got ' + a);
    }
  }

  // ── slugify ──
  suite('slugify', () => {
    it('empty input → empty string', () => eq(slugify(''), ''));
    it('null / undefined → empty string', () => {
      eq(slugify(null), '');
      eq(slugify(undefined), '');
    });
    it('lowercases + swaps slashes for dashes', () =>
      eq(slugify('phonon/subscription/server'), 'phonon-subscription-server'));
    it('collapses runs of non-alphanum', () => eq(slugify('foo   /  bar'), 'foo-bar'));
    it('trims leading and trailing dashes', () =>
      eq(slugify('-home-user-code-ccaudit'), 'home-user-code-ccaudit'));
    it('keeps alphanumerics, drops punctuation', () =>
      eq(slugify('my project: v2.1!'), 'my-project-v2-1'));
    it('stable: slugifying the slug is idempotent', () => {
      const s = slugify('phonon/crates/power/monitor');
      eq(slugify(s), s);
    });
  });

  // ── uniqueSlugs ──
  suite('uniqueSlugs', () => {
    it('leaves distinct names alone', () => eq(uniqueSlugs(['a/b', 'c']), ['a-b', 'c']));
    it('numbers every collision, not just the first', () =>
      eq(uniqueSlugs(['a.b', 'a-b', 'a_b', 'a b']), ['a-b', 'a-b-2', 'a-b-3', 'a-b-4']));
    it('skips a suffix another name already owns', () =>
      eq(uniqueSlugs(['a-2', 'a', 'a!']), ['a-2', 'a', 'a-3']));
    it('names with nothing to slugify get their position', () =>
      eq(uniqueSlugs(['日本', 'a', '中国']), ['p0', 'a', 'p2']));
  });

  // ── ft (thousands separator) ──
  suite('ft — thousand separators', () => {
    it('small numbers are unchanged', () => eq(ft(0), '0'));
    it('3-digit numbers are unchanged', () => eq(ft(123), '123'));
    it('4-digit inserts one separator', () => eq(ft(1234), '1_234'));
    it('7-digit inserts two separators', () => eq(ft(1234567), '1_234_567'));
    it('10-digit (billions) inserts three separators', () => eq(ft(12884508231), '12_884_508_231'));
  });

  // ── fc (currency) ──
  suite('fc — cost formatter', () => {
    it('zero renders $0.00, matching the CLI', () => eq(fc(0), '$0.00'));
    it('tiny costs collapse to <$0.01', () => eq(fc(0.005), '<$0.01'));
    it('just under threshold still collapses', () => eq(fc(0.009), '<$0.01'));
    it('negative costs keep the sign, matching the CLI', () => eq(fc(-5.05), '-$5.05'));
    it('cents render with two digits', () => eq(fc(0.05), '$0.05'));
    it('round dollars keep the .00', () => eq(fc(42), '$42.00'));
    it('thousands get the underscore separator', () => eq(fc(1234.5), '$1_234.50'));
    it('millions get two separators', () => eq(fc(1234567.89), '$1_234_567.89'));
  });

  // ── fdur (duration) ──
  suite('fdur — human duration', () => {
    it('zero or negative → empty', () => {
      eq(fdur(0), '');
      eq(fdur(-1), '');
    });
    it('non-finite → empty', () => eq(fdur(NaN), ''));
    it('seconds only', () => eq(fdur(42000), '42s'));
    it('minutes + seconds', () => eq(fdur(5 * 60000 + 12000), '5m 12s'));
    it('hours + minutes', () => eq(fdur(2 * 3600000 + 10 * 60000), '2h 10m'));
    it('days + hours', () => eq(fdur(3 * 86400000 + 4 * 3600000), '3d 4h'));
  });

  // ── esc (HTML escape) ──
  suite('esc — html escape', () => {
    it('empty → empty', () => eq(esc(''), ''));
    it('plain text passes through', () => eq(esc('hello world'), 'hello world'));
    it('escapes <, >, &', () => eq(esc('<script>&'), '&lt;script&gt;&amp;'));
    it('escapes both quote styles (attribute-safe)', () =>
      eq(esc(`"foo" 'bar'`), '&quot;foo&quot; &#39;bar&#39;'));
  });

  // ── dn (display name priority) ──
  suite('dn — display name priority', () => {
    it('prefers summary', () => eq(dn({ summary: 'S', first_user_msg: 'F', id: 'I' }), 'S'));
    it('falls back to first_user_msg', () => eq(dn({ first_user_msg: 'F', id: 'I' }), 'F'));
    it('falls back to id', () => eq(dn({ id: 'I' }), 'I'));
    it('empty summary treated as missing', () =>
      eq(dn({ summary: '', first_user_msg: 'F', id: 'I' }), 'F'));
  });

  // ── days ──
  suite('days are local calendar days', () => {
    it('localDay reads the local date', () => {
      eq(localDay(new Date(2026, 3, 1, 0, 0).getTime()), '2026-04-01');
      eq(localDay(new Date(2026, 3, 1, 23, 59).getTime()), '2026-04-01');
    });
    it('dayStart is local midnight', () =>
      eq(dayStart('2026-04-01'), new Date(2026, 3, 1).getTime() / 1000));
    it('dayStart crosses months and years', () => {
      eq(localDay(dayStart('2026-12-31', 1) * 1000), '2027-01-01');
      eq(localDay(dayStart('2026-03-01', -1) * 1000), '2026-02-28');
    });
    it('every day of a year ends where the next begins', () => {
      for (let i = 0; i < 365; i++) {
        const next = dayStart('2026-01-01', i + 1);
        eq(dayStart(localDay(dayStart('2026-01-01', i) * 1000), 1), next);
        eq(localDay((next - 1) * 1000) < localDay(next * 1000), true);
      }
    });
  });

  // ── usage: selectSessions + rollup ──
  suite('selectSessions + rollup', () => {
    const at = (d, h) => new Date(2026, 3, d, h).getTime() / 1000;
    // One token of each kind costs 1, 2, 3 and 4 dollars.
    const row = (slot, model, i, o, r, w) => [slot, model, i, o, r, w, i, 2 * o, 3 * r, 4 * w];
    const ref = (pi, start, end, usage, tool_counts = {}) => ({
      pi,
      start: start * 1000,
      end: end * 1000,
      s: { usage, msg_count: 10, tool_counts },
    });
    const refs = [
      // Two models, across midnight.
      ref(0, at(1, 23), at(2, 1), [row(at(1, 23), 0, 1, 1, 1, 1), row(at(2, 1), 1, 5, 0, 0, 0)], {
        Bash: 2,
      }),
      ref(0, at(2, 9), at(2, 10), [row(at(2, 9), 0, 0, 7, 0, 0), row(at(2, 9), -1, 1, 0, 0, 0)], {
        Bash: 1,
        constructor: 1,
      }),
      // No reply, so no usage and no end.
      ref(1, at(3, 8), NaN, []),
    ];
    const any = { from: -Infinity, to: Infinity, models: null };
    const day = (d) => ({ ...any, from: at(d, 0), to: at(d + 1, 0) });
    const sum = (tallies, k) => [...tallies].reduce((a, t) => a + t[k], 0);

    it('totals every column', () => {
      const { total } = rollup(selectSessions(refs, any));
      eq([total.sessions, total.messages, total.duration], [3, 30, 3 * 3600000]);
      eq([total.input, total.output, total.cache_read, total.cache_create], [7, 8, 1, 1]);
      eq(
        [total.cost_input, total.cost_output, total.cost_cache_read, total.cost_cache_create],
        [7, 16, 3, 4]
      );
      eq([total.tokens, total.cost], [17, 30]);
    });
    it('every grouping adds up to the total, under any filter', () => {
      const filters = [
        any,
        day(1),
        day(2),
        day(3),
        { ...any, models: new Set([0]) },
        { ...day(2), models: new Set([-1, 1]) },
      ];
      for (const f of filters) {
        const { total, projects, models, days, hours } = rollup(selectSessions(refs, f));
        for (const k of ['tokens', 'cost', 'input', 'cost_output'])
          for (const group of [projects.values(), models.values(), days.values(), hours])
            eq(sum(group, k), total[k], k);
      }
    });
    it('a day filter keeps the part of a session in that day', () => {
      const { total, days } = rollup(selectSessions(refs, day(2)));
      eq([total.sessions, total.tokens], [2, 13]);
      eq([...days.keys()], ['2026-04-02']);
    });
    it('a day says the same as filtering to it', () => {
      const { days } = rollup(selectSessions(refs, any));
      for (const d of [1, 2, 3]) {
        const { total } = rollup(selectSessions(refs, day(d)));
        const t = days.get('2026-04-0' + d);
        eq([t.sessions, t.tokens, t.cost], [total.sessions, total.tokens, total.cost]);
      }
    });
    it('usage goes to the model that spent it, unknown included', () => {
      const { models } = rollup(selectSessions(refs, any));
      eq(
        [...models].map(([m, t]) => [m, t.sessions, t.tokens]),
        [
          [0, 2, 11],
          [1, 1, 5],
          [-1, 1, 1],
        ]
      );
      eq(selectSessions(refs, { ...any, models: new Set([-1]) }).length, 1);
    });
    it('a session counts on the day it began, whenever its usage came', () => {
      const late = [ref(0, at(1, 23), at(2, 0), [row(at(2, 0), 0, 4, 0, 0, 0)])];
      for (const [d, tokens] of [
        [1, 0],
        [2, 4],
      ]) {
        const { total, days } = rollup(selectSessions(late, day(d)));
        eq([total.sessions, total.tokens], [1, tokens]);
        eq(
          [...days].map(([k, t]) => [k, t.sessions]),
          [['2026-04-0' + d, 1]]
        );
      }
      eq(selectSessions(late, day(3)).length, 0);
      eq(selectSessions(refs, day(3)).length, 1);
    });
    it('a model filter leaves out sessions that used none of them', () =>
      eq(selectSessions(refs, { ...any, models: new Set([0]) }).length, 2));
    it('counts tools by name', () =>
      eq(
        [...rollup(selectSessions(refs, any)).tools],
        [
          ['Bash', 3],
          ['constructor', 1],
        ]
      ));
    it('leaves the payload as it was', () => {
      const before = JSON.stringify(refs);
      rollup(selectSessions(refs, day(2)));
      eq(JSON.stringify(refs), before);
    });
  });

  // ── tooltips ──
  suite('tokTip + costTip', () => {
    const t = { ...newTally(), input: 100, output: 200, cache_read: 1000, cache_create: 10000 };
    it('splits tokens by kind', () =>
      eq(tokTip(t), 'Tokens|input: 100|output: 200|cache-read: 1_000|cache-write: 10_000'));
    it('splits cost by kind', () =>
      eq(
        costTip({ ...t, cost_input: 1, cost_output: 2, cost_cache_read: 3, cost_cache_create: 4 }),
        'Cost|input: $1.00|output: $2.00|cache-read: $3.00|cache-write: $4.00'
      ));
  });

  // ── matcher + hl (search highlight) ──
  suite('matcher + hl — search highlight', () => {
    const mark = (t, ...needles) => hl(t, matcher(needles));
    const hit = (t) => '<span class="hl">' + t + '</span>';
    it('no needles, no pattern', () => {
      eq(matcher([]), null);
      eq(matcher(['']), null);
      eq(mark('<b>', ''), '&lt;b&gt;');
    });
    it('wraps every hit, any case', () =>
      eq(mark('Foo foo', 'foo'), hit('Foo') + ' ' + hit('foo')));
    it('wraps hits of any needle', () =>
      eq(
        mark('the cache, the invoice', 'invoice', 'cache'),
        'the ' + hit('cache') + ', the ' + hit('invoice')
      ));
    it('needles are literal text', () =>
      eq(mark('a.b axb (c)', 'a.b', '(c)'), hit('a.b') + ' axb ' + hit('(c)')));
    it('escapes around and inside hits', () =>
      eq(mark('<x>f&o</x>', 'f&o'), '&lt;x&gt;' + hit('f&amp;o') + '&lt;/x&gt;'));
    it('keeps its place after letters whose lowercase is longer', () =>
      eq(mark('İİ foo', 'foo'), 'İİ ' + hit('foo')));
    it('search() answers the same every time', () => {
      const re = matcher(['a']);
      eq(['ba'.search(re), 'ba'.search(re), 'b'.search(re)], [1, 1, -1]);
    });
  });

  // ── hlCode (fenced code) ──
  suite('hlCode — fenced code', () => {
    it('escapes text outside a fence', () => eq(hlCode('a < b'), 'a &lt; b'));
    it('marks comments, strings, numbers and keywords', () =>
      eq(
        hlCode('x ```js\nlet a = 1; // "n"\nf(\'<\')\n``` y'),
        'x <pre class="code"><code><span class="kw">let</span> a = <span class="nm">1</span>; ' +
          '<span class="cm">// &quot;n&quot;</span>\nf(<span class="st">&#39;&lt;&#39;</span>)\n</code></pre> y'
      ));
    it('uses # comments where the language does', () =>
      eq(
        hlCode('```python\n# hi\n```'),
        '<pre class="code"><code><span class="cm"># hi</span>\n</code></pre>'
      ));
    it('an open string runs to the end of the block', () =>
      eq(
        hlCode("```sh\n'a\\'b\n```"),
        '<pre class="code"><code><span class="st">&#39;a\\&#39;b\n</span></code></pre>'
      ));
    it('a language named after an Object method is just unknown', () =>
      eq(hlCode('```constructor(x)```'), '<pre class="code"><code>(x)</code></pre>'));
  });

  // ── tokenize (shared contract with src/web.rs `tokenize_into`) ──
  //
  // The Rust indexer and this client tokenizer must agree exactly: the
  // index only ever contains terms the indexer emitted, so a query the
  // client tokenizes differently silently matches nothing. The mirrored
  // Rust assertions live in `tokenize_matches_js_contract` (src/web.rs).
  suite('tokenize', () => {
    it('keeps 3+ char words, lowercased', () =>
      eq(tokenize('Hello World').join(','), 'hello,world'));
    it('drops 1-2 char latin words', () => eq(tokenize('a be the').join(','), 'the'));
    it('splits on punctuation and keeps underscores', () =>
      eq(tokenize('foo_bar, baz-qux').join(','), 'foo_bar,baz,qux'));
    it('keeps 2-6 digit numbers', () => eq(tokenize('404 2026 8080').join(','), '404,2026,8080'));
    it('drops long digit runs', () => eq(tokenize('1234567 12345678').join(','), ''));
    it('drops single digits', () => eq(tokenize('7').join(','), ''));
    it('keeps 2-char non-ascii words', () => eq(tokenize('日本').join(','), '日本'));
    it('keeps accented latin', () => eq(tokenize('café').join(','), 'café'));
    it('alphanumeric words survive', () => eq(tokenize('oauth2 utf8').join(','), 'oauth2,utf8'));
    it('keeps vowel signs inside words', () => {
      eq(tokenize('हिन्दी में').join(','), 'हिन,दी,में');
      eq(tokenize('สวัสดีครับ').join(','), 'สวัสดีครับ');
      eq(tokenize('தமிழ் বাংলা').join(','), 'தமிழ,বাংলা');
    });
    it('lowercases char by char', () => {
      eq(tokenize('İstanbul').join(','), 'i\u0307stanbul');
      eq(tokenize('ΟΔΟΣ οδός').join(','), 'οδοσ,οδός');
      eq(tokenize('STRASSE Straße').join(','), 'strasse,straße');
    });
    it('empty and nullish are safe', () => {
      eq(tokenize('').join(','), '');
      eq(tokenize(null).join(','), '');
    });
  });

  // ── lowerBound ──
  suite('lowerBound', () => {
    const a = ['ant', 'bat', 'bee', 'cow'];
    it('finds first >= x', () => eq(String(lowerBound(a, 'bat')), '1'));
    it('finds insertion point for absent key', () => eq(String(lowerBound(a, 'bad')), '1'));
    it('returns 0 before everything', () => eq(String(lowerBound(a, 'aaa')), '0'));
    it('returns length past everything', () => eq(String(lowerBound(a, 'zzz')), '4'));
    it('prefix scan finds the whole bee/bat range', () => {
      const start = lowerBound(a, 'b');
      const hit = [];
      for (let i = start; i < a.length && a[i].startsWith('b'); i++) hit.push(a[i]);
      eq(hit.join(','), 'bat,bee');
    });
  });

  // ── searchIndex ──
  suite('searchIndex', () => {
    const postings = {
      404: [2],
      app: [0],
      apple: [0, 1],
      'd50e7c15-1111-4222-8333-444444444444': [2],
      pie: [1, 2],
    };
    const words = Object.keys(postings).sort();
    const find = (q) => [...searchIndex(words, postings, q)].sort();
    it('the last word matches as a prefix, even when it is a word itself', () => {
      eq(find('appl'), [0, 1]);
      eq(find('app'), [0, 1]);
    });
    it('every word must match', () => {
      eq(find('apple pie'), [1]);
      eq(find('pie app'), [1]);
      eq(find('app pie'), []);
      eq(find('zzz pie'), []);
    });
    it('a last word too short to index waits', () => eq(find('apple pi'), [0, 1]));
    it('is case- and punctuation-insensitive', () => eq(find(' Apple, PIE! '), [1]));
    it('finds a session by all or the start of its id', () => {
      eq(find('d50e7c15-1111-4222-8333-444444444444'), [2]);
      eq(find('D50E7C15-11'), [2]);
    });
    it('an Object method is not a word', () => {
      eq(find('constructor'), []);
      eq(find('constructor pie'), []);
    });
    it('nothing to look for finds nothing', () => {
      eq(find(''), []);
      eq(find(' ?! '), []);
    });
  });

  // ── resumeCmd / shq ──
  suite('resumeCmd', () => {
    const resume = ['claude', '-r', 'abc'];
    it('cds into the session cwd', () =>
      eq(resumeCmd({ resume, cwd: '/Users/me/code/x' }), "cd '/Users/me/code/x' && claude -r abc"));
    it('runs whatever argv the payload names', () =>
      eq(resumeCmd({ resume: ['codex', 'resume', 'c-1'] }), 'codex resume c-1'));
    it('null for a session that has none', () => eq(resumeCmd({ resume: null, cwd: '/w' }), null));
    it('quotes paths containing spaces and quotes', () => {
      eq(resumeCmd({ resume, cwd: '/a b/c' }), "cd '/a b/c' && claude -r abc");
      eq(resumeCmd({ resume, cwd: "/a'b" }), "cd '/a'\\''b' && claude -r abc");
    });
    it('quotes an argument the shell would interpret', () =>
      eq(resumeCmd({ resume: ['claude', '-r', '$(x);y'] }), "claude -r '$(x);y'"));
  });

  // ── Render summary ──
  const total = pass + fail;
  summary.textContent = `${pass}/${total} passed` + (fail ? ` · ${fail} FAILED` : '');
  summary.className = fail ? 'fail' : 'pass';
})();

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

  // ── durMs ──
  suite('durMs — session duration', () => {
    it('missing session → 0', () => eq(durMs(null), 0));
    it('missing start → 0', () => eq(durMs({ ended_at: '2026-01-01T00:00:00Z' }), 0));
    it('missing end → 0', () => eq(durMs({ started_at: '2026-01-01T00:00:00Z' }), 0));
    it('end before start → 0', () =>
      eq(durMs({ started_at: '2026-01-01T01:00:00Z', ended_at: '2026-01-01T00:00:00Z' }), 0));
    it('one-hour session', () =>
      eq(durMs({ started_at: '2026-01-01T00:00:00Z', ended_at: '2026-01-01T01:00:00Z' }), 3600000));
  });

  // ── dn (display name priority) ──
  suite('dn — display name priority', () => {
    it('prefers summary', () => eq(dn({ summary: 'S', first_user_msg: 'F', id: 'I' }), 'S'));
    it('falls back to first_user_msg', () => eq(dn({ first_user_msg: 'F', id: 'I' }), 'F'));
    it('falls back to id', () => eq(dn({ id: 'I' }), 'I'));
    it('empty summary treated as missing', () =>
      eq(dn({ summary: '', first_user_msg: 'F', id: 'I' }), 'F'));
  });

  // ── dayStr ──
  suite('dayStr — YYYY-MM-DD slice', () => {
    it('null → null', () => eq(dayStr(null), null));
    it('empty → null', () => eq(dayStr(''), null));
    it('too short → null', () => eq(dayStr('2026'), null));
    it('slices full ISO', () => eq(dayStr('2026-04-21T14:30:00Z'), '2026-04-21'));
    it('slices date-only', () => eq(dayStr('2026-04-21'), '2026-04-21'));
  });

  // ── tokenParts ──
  suite('tokenParts', () => {
    it('missing fields default to 0', () => {
      eq(tokenParts({}), { input: 0, output: 0, cache_read: 0, cache_create: 0, sum: 0 });
    });
    it('sums all four token types', () => {
      const s = {
        total_input_tokens: 100,
        total_output_tokens: 200,
        total_cache_read: 300,
        total_cache_create: 400,
      };
      eq(tokenParts(s), {
        input: 100,
        output: 200,
        cache_read: 300,
        cache_create: 400,
        sum: 1000,
      });
    });
  });

  // ── costParts ──
  suite('costParts', () => {
    it('missing fields default to 0', () => {
      eq(costParts({}), { input: 0, output: 0, cache_read: 0, cache_create: 0 });
    });
    it('reads all four cost types', () => {
      const s = {
        cost_input: 1,
        cost_output: 2,
        cost_cache_read: 3,
        cost_cache_create: 4,
      };
      eq(costParts(s), { input: 1, output: 2, cache_read: 3, cache_create: 4 });
    });
  });

  // ── tokTip / costTip format ──
  suite('tokTip', () => {
    it('empty breakdown → empty string', () => eq(tokTip(null), ''));
    it('formats breakdown with pipe separators', () => {
      const b = { input: 100, output: 200, cache_read: 1000, cache_create: 10000 };
      eq(tokTip(b), 'Tokens|input: 100|output: 200|cache-read: 1_000|cache-write: 10_000');
    });
  });

  suite('costTip', () => {
    it('per-type breakdown when costBreakdown supplied', () => {
      const cb = { input: 1, output: 2, cache_read: 3, cache_create: 4 };
      eq(
        costTip(0, 0, 0, 0, cb),
        'Cost|input: $1.00|output: $2.00|cache-read: $3.00|cache-write: $4.00'
      );
    });
    it('falls back to averages without breakdown', () => {
      eq(
        costTip(10, 5, 100, 1_000_000),
        'Cost|per session: $2.00|per message: $0.10|per 1M tok: $10.00'
      );
    });
    it('skips zero-denominator lines', () => {
      eq(costTip(10, 0, 0, 0), 'Cost');
    });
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
    it('cds into the session cwd', () =>
      eq(
        resumeCmd({ id: 'abc', cwd: '/Users/me/code/x' }),
        "cd '/Users/me/code/x' && claude -r abc"
      ));
    it('prefers resume_id (subagent resumes its parent)', () =>
      eq(
        resumeCmd({ id: 'agent-9', resume_id: 'parent-1', cwd: '/w' }),
        "cd '/w' && claude -r parent-1"
      ));
    it('omits cd when no cwd is recorded', () => eq(resumeCmd({ id: 'abc' }), 'claude -r abc'));
    it('quotes paths containing spaces', () =>
      eq(resumeCmd({ id: 'i', cwd: '/a b/c' }), "cd '/a b/c' && claude -r i"));
    it('escapes embedded single quotes', () =>
      eq(resumeCmd({ id: 'i', cwd: "/a'b" }), "cd '/a'\\''b' && claude -r i"));
  });

  // ── Render summary ──
  const total = pass + fail;
  summary.textContent = `${pass}/${total} passed` + (fail ? ` · ${fail} FAILED` : '');
  summary.className = fail ? 'fail' : 'pass';
})();

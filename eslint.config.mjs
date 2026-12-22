// ESLint flat config (v9+). Scopes to the web view's standalone JS so
// the rest of the repo (Rust source, configs) is ignored. The JS runs
// in the browser against a synchronously-loaded global state — strict
// mode is on by default in module scripts but our app.js is loaded as
// a classic <script>, so we declare globals explicitly via `sourceType:
// 'script'` and the `globals` package.
import { readFileSync } from 'node:fs';
import globals from 'globals';

const util = readFileSync(new URL('./src/web/util.js', import.meta.url), 'utf8');
const utilGlobals = Object.fromEntries(
  [...util.matchAll(/^function (\w+)/gm)].map(([, name]) => [name, 'readonly'])
);

export default [
  {
    ignores: ['target/**', 'node_modules/**', 'npm/**'],
  },
  {
    files: ['src/web/app.js'],
    languageOptions: {
      ecmaVersion: 2024,
      sourceType: 'script',
      globals: {
        ...globals.browser,
        // Key rebinds emitted by web.rs ahead of this script. Absent
        // when app.js is opened straight from disk, hence the `typeof`
        // guard at its only use.
        CCAUDIT_REBIND: 'readonly',
        // util.js is concatenated ahead of app.js in the generated script
        // block, so its functions are globals here.
        ...utilGlobals,
      },
    },
    rules: {
      // Functions called only from inline `onclick="…"` handlers in the
      // HTML strings the JS itself emits look unused to a static linter.
      // The pattern is the convention in this file: short opener names
      // (`o*` = open, `r*` = render) and the named UI handlers below.
      'no-unused-vars': [
        'warn',
        {
          args: 'none',
          caughtErrors: 'none',
          varsIgnorePattern:
            '^(_|o[A-Z]|r[A-Z]|crumb|setDateRange|setHistMode|setPieMode|toggleHistLog|toggleKind|toggleCompact|setSingleDay|goBack)',
        },
      ],
      'no-undef': 'error',
      eqeqeq: ['warn', 'smart'],
      'no-var': 'error',
      'prefer-const': 'warn',
      'no-empty': ['warn', { allowEmptyCatch: true }],
    },
  },
];

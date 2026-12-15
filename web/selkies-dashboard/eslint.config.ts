/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

import js from '@eslint/js'
import globals from 'globals'
import reactHooks from 'eslint-plugin-react-hooks'
import reactRefresh from 'eslint-plugin-react-refresh'
// typescript-eslint parses through the TypeScript 6 JS API, which the
// `typescript` package here is (the @typescript/typescript6 shim); `tsc` is
// the native TypeScript 7 compiler from `@selkies/tsc` (the alias must sort
// before `@typescript/old` so `node_modules/.bin/tsc` stays on TypeScript 7).
// See package.json.
import tseslint from 'typescript-eslint'

// The UI is TypeScript (src/**/*.{ts,tsx}), with the react-hooks and
// react-refresh rules; the build scripts beside this file are TypeScript Node
// runs, without them. Both take typescript-eslint's recommended set.
const reactRules = {
  ...reactHooks.configs.recommended.rules,
  'react-refresh/only-export-components': [
    'warn',
    { allowConstantExport: true },
  ],
}

export default [
  // A rule holds everywhere it applies: no comment turns one off or
  // reconfigures it, so a finding is fixed in the code.
  { linterOptions: { noInlineConfig: true } },
  // public/selkies-core.js is the bundled streaming core, not source.
  { ignores: ['dist', 'public/selkies-core.js'] },
  {
    files: ['*.ts'],
    languageOptions: {
      ecmaVersion: 'latest',
      globals: globals.node,
      parser: tseslint.parser,
      parserOptions: {
        sourceType: 'module',
        project: ['tsconfig.node.json'],
        tsconfigRootDir: import.meta.dirname,
      },
    },
    plugins: { '@typescript-eslint': tseslint.plugin },
    rules: {
      ...js.configs.recommended.rules,
      ...tseslint.configs.recommendedTypeChecked.reduce((acc, c) => ({ ...acc, ...c.rules }), {}),
    },
  },
  {
    files: ['**/*.{js,jsx}'],
    languageOptions: {
      ecmaVersion: 2020,
      globals: globals.browser,
      parserOptions: {
        ecmaVersion: 'latest',
        ecmaFeatures: { jsx: true },
        sourceType: 'module',
      },
    },
    plugins: {
      'react-hooks': reactHooks,
      'react-refresh': reactRefresh,
    },
    rules: {
      ...js.configs.recommended.rules,
      ...reactRules,
      // Count JSX element names as references so no-unused-vars can safely
      // exempt only ALL_CAPS constants instead of everything PascalCase
      // (which let unused component and React imports go unflagged).
      'no-unused-vars': ['error', { varsIgnorePattern: '^[A-Z_][A-Z0-9_]*$' }],
    },
  },
  {
    files: ['src/**/*.{ts,tsx}'],
    languageOptions: {
      ecmaVersion: 2020,
      globals: globals.browser,
      parser: tseslint.parser,
      parserOptions: {
        ecmaFeatures: { jsx: true },
        sourceType: 'module',
        project: ['tsconfig.app.json'],
        tsconfigRootDir: import.meta.dirname,
      },
    },
    plugins: {
      '@typescript-eslint': tseslint.plugin,
      'react-hooks': reactHooks,
      'react-refresh': reactRefresh,
    },
    rules: {
      ...js.configs.recommended.rules,
      ...tseslint.configs.recommended.reduce((acc, c) => ({ ...acc, ...c.rules }), {}),
      ...reactRules,
      // No `any`: a value of unknown shape is `unknown` and narrowed, and the
      // type-checked rules refuse the `any` the DOM and JSON still hand over.
      '@typescript-eslint/no-explicit-any': 'error',
      '@typescript-eslint/no-unsafe-argument': 'error',
      '@typescript-eslint/no-unsafe-assignment': 'error',
      '@typescript-eslint/no-unsafe-call': 'error',
      '@typescript-eslint/no-unsafe-member-access': 'error',
      '@typescript-eslint/no-unsafe-return': 'error',
      // Nor a type assertion that narrows: a check narrows, never `as`.
      '@typescript-eslint/no-unsafe-type-assertion': 'error',
      // A promise is awaited, handled, or let go with `void`.
      '@typescript-eslint/no-floating-promises': 'error',
      '@typescript-eslint/no-misused-promises': ['error', { checksVoidReturn: false }],
    },
  },
  {
    // shadcn-managed primitives export their variant helpers and hooks beside
    // the component by design (components.json owns this directory), and the
    // state providers export the hook that reads them.
    files: ['src/components/ui/**/*.{ts,tsx}', 'src/state/**/*.{ts,tsx}'],
    rules: { 'react-refresh/only-export-components': 'off' },
  },
]

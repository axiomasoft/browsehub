import js from '@eslint/js';
import globals from 'globals';

const pureWebGlobals = {
    AbortController: 'readonly',
    Blob: 'readonly',
    DOMException: 'readonly',
    Headers: 'readonly',
    ReadableStream: 'readonly',
    Request: 'readonly',
    Response: 'readonly',
    TextDecoder: 'readonly',
    TextEncoder: 'readonly',
    URL: 'readonly',
    URLSearchParams: 'readonly',
    clearInterval: 'readonly',
    clearTimeout: 'readonly',
    console: 'readonly',
    crypto: 'readonly',
    fetch: 'readonly',
    setInterval: 'readonly',
    setTimeout: 'readonly',
};

const baseRules = {
    ...js.configs.recommended.rules,
    'no-empty': ['error', { allowEmptyCatch: true }],
    'no-unused-vars': ['error', { argsIgnorePattern: '^_', caughtErrorsIgnorePattern: '^_' }],
};

export default [
    {
        ignores: [
            'node_modules/**',
            'vendor/**',
            'worker/target/**',
            'build/**',
            '**/*.crx',
        ],
    },
    {
        files: ['worker/extension/**/*.mjs'],
        languageOptions: {
            ecmaVersion: 2024,
            sourceType: 'module',
            globals: pureWebGlobals,
        },
        rules: baseRules,
    },
    {
        files: ['worker/extension/**/*.js'],
        languageOptions: {
            ecmaVersion: 2024,
            sourceType: 'module',
            globals: {
                ...pureWebGlobals,
                chrome: 'readonly',
            },
        },
        rules: baseRules,
    },
    {
        files: ['worker/extension/background.js'],
        languageOptions: {
            ecmaVersion: 2024,
            sourceType: 'module',
            globals: {
                ...globals.serviceworker,
                chrome: 'readonly',
            },
        },
        rules: baseRules,
    },
    {
        files: ['worker/extension/offscreen.js'],
        languageOptions: {
            ecmaVersion: 2024,
            sourceType: 'module',
            globals: {
                ...globals.browser,
                chrome: 'readonly',
            },
        },
        rules: baseRules,
    },
    {
        files: ['worker/tests/**/*.mjs'],
        languageOptions: {
            ecmaVersion: 2024,
            sourceType: 'module',
            globals: {
                ...globals.node,
            },
        },
        rules: baseRules,
    },
];

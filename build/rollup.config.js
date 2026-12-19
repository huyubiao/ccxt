import commonjs from "@rollup/plugin-commonjs";
import json from "@rollup/plugin-json";
import { writeFileSync } from 'node:fs';
import nodeResolve from '@rollup/plugin-node-resolve'

export default [
  {
    preserveModules: true,
    context: 'globalThis',
    input: "./js/ccxt.js",
    output: [
      {
        dir: "./dist/cjs/",
        format: "cjs",
        exports: "named",
        // node:zlib and fflate expose their named exports directly on module.exports,
        // so no _interopNamespace wrapper is needed — this keeps the generated
        // dist/cjs/src/base/ws/Client.js free of the interop helper. Everything else
        // keeps the legacy interop (true, matching the previous default behaviour) (e.g. protobufjs/minimal.js needs `.default`).
        interop: (id) => (id === 'node:zlib' || id === 'fflate' ? 'esModule' : true),
      }
    ],
    plugins: [
      nodeResolve({
        preferBuiltins: true,
        // node resolve generate dist/cjs/js directory 
        jail: '/src'
      }),
      json(),
      commonjs({
        transformMixedEsModules: true,
        dynamicRequireTargets: ["**/js/src/static_dependencies/**/*.cjs"],
      }),
      {
        name: 'commonjs-entry',
        writeBundle() {
          writeFileSync('dist/cjs/package.json', '{ "type": "commonjs" }\n');
          writeFileSync('dist/ccxt.cjs', "module.exports = require('./cjs/ccxt.js').default;\n");
          writeFileSync('index.d.cts', 'import * as ccxt from "./js/ccxt.js";\nexport = ccxt;\n');
        },
      },
    ],
    onwarn: ( warning, next ) => {
      if ( warning.message.indexOf('is implicitly using "default" export mode') > -1 ) return;
      next( warning );
    },
    // `external` matches exact specifiers only, so imports like
    // `@noble/curves/ed25519.js` or `protobufjs/minimal.js` would slip through.
    // Use a function that matches by package prefix instead.
    external: (id) => {
      const externals = [
        // runtime dependencies from package.json (keep them external so they aren't bundled)
        '@noble/curves',
        '@noble/hashes',
        '@scure/base',
        '@scure/bip32',
        '@scure/bip39',
        '@scure/starknet',
        'ws',
        'bufferutil',
        // websocket decompression fallback for browser/non-node runtimes
        'fflate',
        // optional proxy agents (dynamically imported)
        'socks-proxy-agent',
        'http-proxy-agent',
        'https-proxy-agent',
        // protobuf is used by the dydx-v4 static dependency
        'protobufjs',
        // transitive dependency of ws
        'debug',
      ];
      return externals.some((pkg) => id === pkg || id.startsWith(pkg + '/'));
    }
  }
];
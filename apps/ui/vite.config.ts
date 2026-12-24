import babel from '@rolldown/plugin-babel'
import react, { reactCompilerPreset } from '@vitejs/plugin-react'
import type { Plugin } from 'vite'
import { defineConfig } from 'vitest/config'
import { PRODUCT_NAME } from './src/product'

/** The TasteCode server the interface reaches: its origin goes into the CSP. */
const harnessServerUrl = process.env['VITE_HARNESS_SERVER_URL'] ?? 'ws://127.0.0.1:4311'
/** Not the classic client's old 5183, so a tab still open on that port is no accepted origin. */
const DEV_PORT = 5184

/** Fills the server's origins into index.html's Content-Security-Policy. */
const contentSecurityPolicy: Plugin = {
  name: 'harness-content-security-policy',
  transformIndexHtml(html) {
    const serverUrl = new URL(harnessServerUrl)
    const httpOrigin = `${serverUrl.protocol === 'wss:' ? 'https:' : 'http:'}//${serverUrl.host}`
    return html
      .replaceAll('__HARNESS_SERVER_ORIGIN__', serverUrl.origin)
      .replaceAll('__HARNESS_SERVER_HTTP_ORIGIN__', httpOrigin)
  },
}

/** Puts the product's name (src/product.ts, its one place) in index.html's title. */
const productName: Plugin = {
  name: 'product-name',
  transformIndexHtml: (html) => html.replaceAll('__PRODUCT_NAME__', PRODUCT_NAME),
}

/** WebKitGTK (the Tauri webview on Linux) knows `-webkit-user-select` only: every `user-select`
    declaration of the stylesheets gets its prefixed twin, or the interface's rules do nothing. */
const webkitUserSelect: Plugin = {
  name: 'webkit-user-select',
  enforce: 'pre',
  transform(code, id) {
    if (!/\.css(?:$|\?)/.test(id)) return null
    return code.replace(
      /(^|[;{\s])user-select:\s*([^;}]+)/g,
      (_all, before: string, value: string) =>
        `${before}-webkit-user-select: ${value}; user-select: ${value}`,
    )
  },
}

export default defineConfig({
  base: './',
  plugins: [
    contentSecurityPolicy,
    productName,
    webkitUserSelect,
    react(),
    babel({ presets: [reactCompilerPreset()] }),
  ],
  test: {
    // Node 25+ has its own `localStorage`, undefined without a file, which hides happy-dom's.
    execArgv: process.allowedNodeEnvironmentFlags.has('--no-experimental-webstorage')
      ? ['--no-experimental-webstorage']
      : [],
  },
  server: {
    // IPv4 explicitly: Vite's default `localhost` resolves to ::1 first on Windows, while
    // Electron and the server use 127.0.0.1, and the window opens blank.
    host: '127.0.0.1',
    port: DEV_PORT,
    strictPort: true,
  },
  build: {
    target: 'esnext',
    modulePreload: { polyfill: false },
    reportCompressedSize: false,
    // The CSP has no data: fonts, so a font is never inlined; other assets keep the default.
    assetsInlineLimit: (filePath) =>
      /\.(?:woff2?|ttf|otf|eot)(?:[?#].*)?$/i.test(filePath) ? false : undefined,
  },
})

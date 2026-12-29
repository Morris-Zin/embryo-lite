import { createHash } from 'node:crypto'
import { svelte } from '@sveltejs/vite-plugin-svelte'
import { defineConfig, type Plugin } from 'vite'

const hash = (text: string) => `'sha256-${createHash('sha256').update(text).digest('base64')}'`

/**
 * Puts the script and the styles into the page itself. On a weak line every further file costs
 * a trip to the server, and the whole app is smaller than one photo.
 */
function onePage(): Plugin {
  return {
    name: 'one-page',
    apply: 'build',
    enforce: 'post',
    generateBundle(_, bundle) {
      const page = bundle['index.html']
      if (page?.type !== 'asset') throw new Error('no page')
      let html = String(page.source)
      let script = ''
      let style = ''
      for (const [name, file] of Object.entries(bundle)) {
        if (file.type === 'chunk') script += file.code
        else if (name.endsWith('.css')) style += String(file.source)
        else continue
        delete bundle[name]
      }
      if (script.includes('</script') || style.includes('</style')) throw new Error('would end the tag')
      html = html
        .replace(/\s*<script type="module"[^>]*><\/script>/, '')
        .replace(/\s*<link rel="stylesheet"[^>]*>/, '')
        .replace('</head>', () => `<style>${style}</style></head>`)
        .replace('</body>', () => `<script type="module">${script}</script></body>`)
      if (/(src|href)="[^"]*\.(js|css)"/.test(html)) throw new Error('something was left out of the page')
      page.source = html
      const rules = [
        "default-src 'none'",
        `script-src ${hash(script)} 'wasm-unsafe-eval'`,
        `style-src ${hash(style)}`,
        "img-src 'self' https: blob:",
        "media-src 'self'",
        "connect-src 'self'",
        "manifest-src 'self'",
        "worker-src 'self'",
        "base-uri 'none'",
        "form-action 'none'",
        "frame-ancestors 'none'",
      ]
      const headers = [
        '/*',
        `  Content-Security-Policy: ${rules.join('; ')}`,
        '  X-Content-Type-Options: nosniff',
        '  Referrer-Policy: no-referrer',
        '  Strict-Transport-Security: max-age=31536000',
        '  Permissions-Policy: camera=(), microphone=(), geolocation=()',
        '/',
        '  X-App: shops',
        '  Cache-Control: no-cache',
        '/icon*',
        '  Cache-Control: public, max-age=604800',
      ]
      this.emitFile({ type: 'asset', fileName: '_headers', source: `${headers.join('\n')}\n` })
    },
  }
}

export default defineConfig(({ mode }) => ({
  plugins: [svelte(), onePage()],
  define: { __DEMO__: JSON.stringify(mode === 'demo') },
  base: mode === 'demo' ? './' : '/',
  build: { target: ['chrome87', 'safari14', 'firefox78'], modulePreload: false, assetsDir: '', assetsInlineLimit: 0 },
  server: { proxy: { '/api': { target: 'http://127.0.0.1:8088', rewrite: (path) => path.slice(4) } } },
}))

// Puts the finished page into index.html, so there is something to read before
// any script runs, and stores a Brotli copy of the engine for the server.
import { readdir, readFile, writeFile } from 'node:fs/promises'
import { brotliCompressSync, brotliDecompressSync } from 'node:zlib'

const { render } = await import('../build-ssr/prerender.js')
const page = render()
if (/\sstyle="/.test(page)) throw new Error('The Content-Security-Policy blocks style attributes in the page.')

const assets = await readdir('dist/assets')
const font = assets.find((name) => /^geologica-latin-shrp.*\.woff2$/.test(name))
const html = await readFile('dist/index.html', 'utf8')
const finished = html
  .replace('<!--app-->', () => page)
  .replace('</title>', `</title>\n    <link rel="preload" href="/assets/${font}" as="font" type="font/woff2" crossorigin />`)
if (!font || finished.length < html.length + page.length) throw new Error('dist/index.html is not as expected.')
await writeFile('dist/index.html', finished)

const engines = assets.filter((name) => name.endsWith('.wasm'))
if (engines.length !== 1) throw new Error(`Expected one engine in dist/assets, found ${engines.length}.`)
const wasm = await readFile(`dist/assets/${engines[0]}`)
const packed = brotliCompressSync(wasm)
if (!brotliDecompressSync(packed).equals(wasm)) throw new Error('The Brotli copy is damaged.')
await writeFile(`dist/assets/${engines[0]}.br`, packed)
console.log(`${engines[0]}: ${wasm.length} bytes, ${packed.length} with Brotli`)

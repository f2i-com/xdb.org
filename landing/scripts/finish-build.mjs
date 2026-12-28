// Puts the finished pages into their HTML files, so there is something to read
// before any script runs, stores Brotli copies of the engines for the server,
// and collects the licences of everything the site serves.
import { mkdir, readdir, readFile, writeFile } from 'node:fs/promises'
import { brotliCompressSync, brotliDecompressSync } from 'node:zlib'

const { render, pages } = await import('../build-ssr/prerender.js')
const assets = await readdir('dist/assets')
const font = assets.find((name) => /^geologica-latin-shrp.*\.woff2$/.test(name))
if (!font) throw new Error('The font is missing in dist/assets.')
const html = await readFile('dist/index.html', 'utf8')
const escape = (text) => text.replaceAll('&', '&amp;').replaceAll('"', '&quot;').replaceAll('<', '&lt;')

for (const [path, { title, description }] of Object.entries(pages)) {
  const body = render(path)
  if (/\sstyle="/.test(body)) throw new Error('The Content-Security-Policy blocks style attributes in the page.')
  let page = html
  const put = (pattern, text) => {
    if (page.split(pattern).length !== 2) throw new Error(`dist/index.html is not as expected: ${pattern}`)
    page = page.replace(pattern, () => text)
  }
  put('<!--app-->', body)
  put(/<title>[^<]*<\/title>/, `<title>${escape(title)}</title>\n    <link rel="preload" href="/assets/${font}" as="font" type="font/woff2" crossorigin />`)
  put(/<meta name="description" [^>]*>/, `<meta name="description" content="${escape(description)}" />`)
  put(/<link rel="canonical" [^>]*>/, `<link rel="canonical" href="https://xdb.org${path}" />`)
  put(/<meta property="og:url" [^>]*>/, `<meta property="og:url" content="https://xdb.org${path}" />`)
  if (path !== '/') {
    put(/<meta property="og:title" [^>]*>/, `<meta property="og:title" content="${escape(title)}" />`)
    put(/<meta property="og:description" [^>]*>/, `<meta property="og:description" content="${escape(description)}" />`)
  }
  await mkdir(`dist${path}`, { recursive: true })
  await writeFile(`dist${path}index.html`, page)
}

const engines = assets.filter((name) => name.endsWith('.wasm'))
if (engines.length !== 2 || !engines.some((name) => name.startsWith('xdb-')) || !engines.some((name) => name.startsWith('sqlite3-')))
  throw new Error(`Expected XDB and SQLite in dist/assets, found ${engines.join(', ') || 'neither'}.`)
for (const name of engines) {
  const wasm = await readFile(`dist/assets/${name}`)
  const packed = brotliCompressSync(wasm)
  if (!brotliDecompressSync(packed).equals(wasm)) throw new Error(`The Brotli copy of ${name} is damaged.`)
  await writeFile(`dist/assets/${name}.br`, packed)
  console.log(`${name}: ${wasm.length} bytes, ${packed.length} with Brotli`)
}

// SQLite may only load when somebody starts the comparison.
const entry = /<script type="module"[^>]* src="\/assets\/([^"]+)"/.exec(html)[1]
if (/sqlite3-[^"']*\.wasm|sqlite\.worker/.test(html + (await readFile(`dist/assets/${entry}`, 'utf8'))))
  throw new Error('The first page refers to SQLite.')

const { sqlite } = JSON.parse(await readFile('engine.json', 'utf8'))
const text = (path) => readFile(path, 'utf8').then((s) => s.replaceAll('\r\n', '\n').trim())
const mit = (await text('node_modules/react/LICENSE')).replace(/^[\s\S]*?(?=Permission is hereby)/, '')
const apache = await text('../LICENSE')
const parts = [
  ['XDB', 'Copyright The XDB Authors. Apache License 2.0, printed at the end.'],
  [
    `SQLite ${sqlite.library}, compiled to WebAssembly`,
    `Served as it is in the npm package ${sqlite.package} ${sqlite.version}, for the comparison only.\nSQLite and its JavaScript interface are in the public domain: https://sqlite.org/copyright.html\nThe npm package is under the Apache License 2.0, printed at the end.`,
  ],
  [
    'Emscripten, whose code is part of the SQLite build',
    `Copyright (c) 2010-2014 Emscripten authors, see its AUTHORS file.\nUsed under the MIT License.\n\n${mit}`,
  ],
  ['React', await text('node_modules/react/LICENSE')],
  ['Geologica', await text('node_modules/@fontsource-variable/geologica/LICENSE')],
  ['Red Hat Mono', await text('node_modules/@fontsource-variable/red-hat-mono/LICENSE')],
  ['Apache License 2.0', apache],
]
await writeFile(
  'dist/licenses.txt',
  `The software and fonts that xdb.org serves\n\n${parts.map(([name, words]) => `${'='.repeat(72)}\n${name}\n${'='.repeat(72)}\n\n${words}\n`).join('\n')}`,
)

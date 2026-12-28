// Serves dist/ as the Apache settings in .htaccess do: the same security
// policy, the Brotli copies, and 404.html. For the browser tests and captures.
import { createReadStream, existsSync, readFileSync, statSync } from 'node:fs'
import { createServer } from 'node:http'
import { extname, join, normalize } from 'node:path'

const types = {
  '.css': 'text/css', '.html': 'text/html; charset=utf-8', '.js': 'text/javascript', '.png': 'image/png', '.svg': 'image/svg+xml',
  '.txt': 'text/plain; charset=utf-8', '.wasm': 'application/wasm', '.woff2': 'font/woff2',
}

/** Resolves to { url, close }. Port 0 takes any free one. */
export function serve(port = 0, root = 'dist') {
  if (!existsSync(join(root, 'benchmarks/index.html'))) throw new Error('There is no finished site in dist/. Run npm run build first.')
  const policy = /Content-Security-Policy "([^"]+)"/.exec(readFileSync(join(root, '.htaccess'), 'utf8'))[1]
  const server = createServer((request, response) => {
    const path = normalize(decodeURIComponent(new URL(request.url, 'http://localhost').pathname))
    let file = join(root, path)
    if (file.endsWith('\\') || file.endsWith('/')) file = join(file, 'index.html')
    const found = !path.includes('..') && existsSync(file) && statSync(file).isFile()
    if (!found) file = join(root, '404.html')
    const headers = { 'Content-Type': types[extname(file)] ?? 'application/octet-stream', 'Content-Security-Policy': policy, 'X-Content-Type-Options': 'nosniff', 'Cache-Control': 'no-cache' }
    if (extname(file) === '.wasm' && /\bbr\b/.test(request.headers['accept-encoding'] ?? '') && existsSync(`${file}.br`)) {
      file += '.br'
      headers['Content-Encoding'] = 'br'
    }
    response.writeHead(found ? 200 : 404, headers)
    createReadStream(file).pipe(response)
  })
  return new Promise((resolve, reject) => {
    server.on('error', reject)
    server.listen(port, '127.0.0.1', () =>
      resolve({ url: `http://localhost:${server.address().port}`, close: () => (server.closeAllConnections(), server.close()) }),
    )
  })
}

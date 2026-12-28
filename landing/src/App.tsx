import { Suspense, useEffect, useState, type ComponentType } from 'react'
import { Home } from './Home.tsx'
import { github } from './links.ts'
import type { Page } from './pages.ts'
import { useEngine } from './useEngine.ts'
import { useRoute } from './useRoute.ts'

function GitHubMark() {
  return (
    <svg viewBox="0 0 16 16" width="18" height="18" aria-hidden="true">
      <path
        fill="currentColor"
        d="M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27s1.36.09 2 .27c1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.01 8.01 0 0 0 16 8c0-4.42-3.58-8-8-8Z"
      />
    </svg>
  )
}

interface Props {
  page: Page
  Benchmarks: ComponentType<{ shown: boolean }>
}

export function App({ page: first, Benchmarks }: Props) {
  const page = useRoute(first)
  // A page that was visited stays, hidden, with everything in it.
  const [visited, setVisited] = useState([first])
  useEffect(() => setVisited((pages) => (pages.includes(page) ? pages : [...pages, page])), [page])
  const has = (name: Page) => page === name || visited.includes(name)
  const engine = useEngine(has('/'))

  return (
    <>
      <a className="skip" href="#main">
        Skip to content
      </a>

      <header className="bar">
        <a className="brand" href="/">
          <img src="/xdb.svg" alt="" width="44" height="44" />
          XDB
        </a>
        <nav aria-label="Site">
          <a href="/#files">Files</a>
          <a href="/#limits">Limits</a>
          <a href="/#sql">SQL</a>
          <a href="/#install">Install</a>
          <a href="/benchmarks/" aria-current={page === '/benchmarks/' ? 'page' : undefined}>
            Benchmarks
          </a>
        </nav>
        <a className="button" href={github}>
          <GitHubMark />
          GitHub
        </a>
      </header>

      <main id="main" tabIndex={-1}>
        {has('/') && (
          <div hidden={page !== '/'}>
            <Home engine={engine} />
          </div>
        )}
        {has('/benchmarks/') && (
          <div hidden={page !== '/benchmarks/'}>
            <Suspense fallback={<p className="top waiting">The comparison is loading.</p>}>
              <Benchmarks shown={page === '/benchmarks/'} />
            </Suspense>
          </div>
        )}
      </main>

      <footer>
        <a className="brand" href="/">
          <img src="/xdb.svg" alt="" width="64" height="64" />
          XDB
        </a>
        <ul>
          <li>
            <a href={github}>Source on GitHub</a>
          </li>
          <li>
            <a href={`${github}/releases`}>Releases</a>
          </li>
          <li>
            <a href={`${github}/issues`}>Report a problem</a>
          </li>
          <li>
            <a href="/licenses.txt">Licences</a>
          </li>
          <li>
            <a href="https://f2i.com/">F2i</a>
          </li>
          <li>
            <a href="https://www.zipp.org/">ZIPP</a>
          </li>
          <li>
            <a href="https://softn.com/">SoftN</a>
          </li>
        </ul>
        <p>© 2026 The XDB Authors. XDB is a separate project from SQLite and isn’t endorsed by its makers.</p>
      </footer>
    </>
  )
}

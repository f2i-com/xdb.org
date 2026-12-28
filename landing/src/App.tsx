import { HeaderBytes } from './HeaderBytes.tsx'
import { Install } from './Install.tsx'
import { LimitDemo } from './LimitDemo.tsx'
import { sampleName } from './marina.ts'
import { Playground } from './Playground.tsx'
import { Sql } from './Sql.tsx'
import first from './generated/first.json'
import { useEngine } from './useEngine.ts'

const github = 'https://github.com/f2i-com/xdb.org'

const shortcuts: [code: string, meaning: string, sql: string][] = [
  ['FROM boats', 'Every column of a table, without SELECT *', 'FROM boats;'],
  [
    'GROUP BY ALL',
    'Group by each selected column that isn’t a total',
    'FROM boats\nSELECT kind, count(*) AS boats, max(length_m) AS longest\nGROUP BY ALL;',
  ],
  ['ORDER BY ALL', 'Sort by the first column, then the second, and so on', 'FROM boats\nSELECT kind, name\nORDER BY ALL;'],
  ['* EXCLUDE (id)', 'Every column except these', 'FROM boats\nSELECT * EXCLUDE (id);'],
  [
    '* REPLACE (length_m * 3.28 AS length_m)',
    'Every column, with one worked out differently',
    'FROM boats\nSELECT * REPLACE (round(length_m * 3.28) AS length_m);',
  ],
  ["'42'::int", 'Change a value’s type', "SELECT '42'::int + 1 AS answer;"],
  ["name ILIKE 'k%'", 'Match text in capitals or small letters', "FROM boats\nWHERE name ILIKE 'k%';"],
]

const kilobytes = Math.round(first.compressed / 1000)
const megabytes = (first.bytes / 1e6).toFixed(1)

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

export function App() {
  const engine = useEngine()
  const ready = engine.phase === 'ready'

  const tryIt = (code: string) => {
    engine.setSql(code)
    engine.run(code)
    document.getElementById('playground')?.scrollIntoView()
  }

  return (
    <>
      <a className="skip" href="#main">
        Skip to content
      </a>

      <div className="top">
        <header className="bar">
          <a className="brand" href="/">
            <img src="/xdb.svg" alt="" width="44" height="44" />
            XDB
          </a>
          <nav aria-label="Page">
            <a href="#files">Files</a>
            <a href="#limits">Limits</a>
            <a href="#sql">SQL</a>
            <a href="#install">Install</a>
          </nav>
          <a className="button" href={github}>
            <GitHubMark />
            GitHub
          </a>
        </header>

        <main id="main" tabIndex={-1}>
          <div className="intro">
            <h1>A SQLite-compatible database, written in safe Rust</h1>
            <div>
              <p>
                XDB reads and writes ordinary SQLite 3 files, in a Rust program or in a web page. One is open below, in this tab. Run
                some SQL and watch which pages of the file change.
              </p>
              <p className="facts">
                <a href={`${github}/releases/tag/v${first.version}`}>Version {first.version}</a>, open source under Apache 2.0
              </p>
            </div>
          </div>
          <Playground engine={engine} />
        </main>
      </div>

      <section className="files" id="files">
        <div>
          <h2>Your data stays in ordinary SQLite files</h2>
          <p>
            A database made with SQLite opens in XDB, and a file saved by XDB opens in SQLite. These bytes are from the file in the
            playground, exactly as XDB wrote them. Change some data there and they change here.
          </p>
          <p>Download the marina database and open it with any SQLite program to check.</p>
          <button type="button" className="button" disabled={!ready} onClick={engine.save}>
            Download {engine.reply.name === sampleName ? sampleName : 'the open file'}
          </button>
        </div>
        <HeaderBytes header={engine.reply.map.header} name={engine.reply.name} />
      </section>

      <section className="limits" id="limits">
        <div>
          <h2>You decide how much work a query may do</h2>
          <p>
            XDB can count every step, byte of memory and page read. When a query passes the limit you set, it stops with an error and
            your app carries on.
          </p>
          <p>
            That makes it safer to run SQL you didn’t write. The count doesn’t depend on the speed of the computer, so the same query
            always stops at the same step.
          </p>
        </div>
        <LimitDemo engine={engine} />
      </section>

      <section className="shortcuts" id="sql">
        <div>
          <h2>SQLite’s SQL, and a few shorter ways to write it</h2>
          <p>
            Joins, window functions, recursive queries, triggers, upserts, JSON and generated columns work as they do in SQLite. XDB
            also accepts these shortcuts, which DuckDB users will recognise.
          </p>
        </div>
        <ul>
          {shortcuts.map(([code, meaning, query]) => (
            <li key={code}>
              <code>
                <Sql code={code} />
              </code>
              <span>{meaning}</span>
              <button type="button" className="quiet" disabled={!ready || engine.reply.name !== sampleName} onClick={() => tryIt(query)} aria-label={`Try ${code}`}>
                Try it
              </button>
            </li>
          ))}
        </ul>
      </section>

      <section className="install" id="install">
        <div>
          <h2>Add it to your project</h2>
          <p>There’s no C compiler to set up and nothing else to install. The core has no dependencies outside this project.</p>
        </div>
        <div>
          <Install />
        </div>
      </section>

      <section className="tested">
        <h2>Checked against SQLite itself</h2>
        <dl>
          <div>
            <dt>957,246</dt>
            <dd>values read from 25 test databases made with SQLite 3.54.1, and every one matched</dd>
          </div>
          <div>
            <dt>11,210</dt>
            <dd>damaged database files opened, without one crash or hang</dd>
          </div>
          <div>
            <dt>0</dt>
            <dd>lines of unsafe Rust, because the compiler is told to refuse them in every part of XDB</dd>
          </div>
        </dl>
      </section>

      <section className="know">
        <h2>Good to know</h2>
        <dl>
          <div>
            <dt>What’s missing?</dt>
            <dd>
              Full-text search, R-trees and other virtual tables, <code>ATTACH</code>, temporary tables, the <code>jsonb</code>{' '}
              functions and loadable extensions.
            </dd>
          </div>
          <div>
            <dt>Is it as fast as SQLite?</dt>
            <dd>
              In our tests, small queries and inserts take about as long as in SQLite’s own WebAssembly build. Changing many rows with
              one statement is slower, by up to ten times.
            </dd>
          </div>
          <div>
            <dt>How big is it in a web page?</dt>
            <dd>
              {kilobytes} KB to download with Brotli compression, {megabytes} MB unpacked.
            </dd>
          </div>
          <div>
            <dt>Why does it say it’s 1 January 2026?</dt>
            <dd>
              In a web page, <code>date('now')</code> always gives that day, so the same SQL gives the same answer every time. Pass in
              the real time when you need it.
            </dd>
          </div>
          <div>
            <dt>Who uses it?</dt>
            <dd>
              XDB is made for <a href="https://www.zipp.org/">ZIPP</a>, which runs six languages on one engine, and{' '}
              <a href="https://softn.com/">SoftN</a>, which packs an app into one file.
            </dd>
          </div>
        </dl>
      </section>

      <footer>
        <a className="brand" href="#main">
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

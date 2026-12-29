import { useState } from 'react'
import { HeaderBytes } from './HeaderBytes.tsx'
import { Install } from './Install.tsx'
import { github } from './links.ts'
import { LimitDemo } from './LimitDemo.tsx'
import { sampleName } from './marina.ts'
import { Playground } from './Playground.tsx'
import { Sql } from './Sql.tsx'
import first from './generated/first.json'
import type { Engine } from './useEngine.ts'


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

export function Home({ engine }: { engine: Engine }) {
  const ready = engine.phase === 'ready'
  // Selected in the map, and marked in the header if it is page 1.
  const [page, setPage] = useState(0)

  const tryIt = (code: string) => {
    engine.setSql(code)
    engine.run(code)
    document.getElementById('playground')?.scrollIntoView()
  }

  return (
    <>
      <div className="top">
        <div className="intro">
          <h1>A SQLite-compatible database, written in safe Rust</h1>
          <div>
            <p>
              XDB reads and writes ordinary SQLite 3 files, in a Rust program or in a web page. One is open below, in this tab. Run
              some SQL and watch which pages of the file change.
            </p>
            <p className="facts">
              <a className="button" href="/benchmarks/">
                Compare XDB with SQLite
              </a>
              <span>
                <a href={`${github}/releases/tag/v${first.version}`}>Version {first.version}</a>, open source under Apache 2.0
              </span>
            </p>
          </div>
        </div>
        <Playground engine={engine} page={page} onPage={setPage} />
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
        <HeaderBytes header={engine.reply.map.header} name={engine.reply.name} page={page} onPage={setPage} />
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
              <button type="button" className="quiet" disabled={!ready || engine.reply.name !== sampleName} onClick={() => tryIt(query)}>
                Try it
                <span className="hidden-text">: {code}</span>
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
              In our 27 tests in Chrome it was level with SQLite’s own WebAssembly build or faster. Your device and browser matter too:{' '}
              <a href="/benchmarks/">run both here</a> and see.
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
    </>
  )
}

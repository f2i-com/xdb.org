import { useEffect, useRef, useState, type KeyboardEvent } from 'react'
import { FileMap } from './FileMap.tsx'
import { count, plural, size, time } from './format.ts'
import { examples, sampleName, type Example } from './marina.ts'
import { Plan } from './Plan.tsx'
import { memoryLimit, type Cell, type Reply, type Usage } from './reply.ts'
import { Share } from './Share.tsx'
import { Sql } from './Sql.tsx'
import { quoteName } from './tokens.ts'
import type { Engine } from './useEngine.ts'

const isNumber = (cell: Cell): cell is { n: string } => typeof cell === 'object' && cell !== null && 'n' in cell

function Value({ cell }: { cell: Cell }) {
  if (cell === null) return <span className="null">NULL</span>
  if (typeof cell === 'string') return cell
  return 'n' in cell ? cell.n : `x'${cell.hex}'`
}

function summary({ result, error, touched, added, removed, map }: Reply, isPlan: boolean): string {
  if (error) return ''
  if (!result) return 'The database is as it was at the start.'
  if (isPlan) return result.total ? 'How XDB runs the last statement:' : 'This statement has no plan.'
  const took = result.ms === null ? '' : ` in ${time(result.ms)}`
  const rows = result.columns.length ? plural(result.total, 'row') : result.written ? `${plural(result.written, 'row')} changed` : 'Done'
  const cut = result.total > result.rows.length ? ` The first ${count(result.rows.length)} are shown.` : ''
  const moved = added ? `, ${count(added)} of them new` : ''
  const less = removed ? ` The file is ${plural(removed, 'page')} shorter.` : ''
  const pages = touched.length ? ` ${count(touched.length)} of ${plural(map.pages.length, 'page')} changed${moved}.` : ' No pages changed.'
  return `${rows}${took}.${cut}${pages}${less}`
}

/** XDB's counters: for this run, and for as long as the database is open. */
function Work({ usage }: { usage: Usage }) {
  const { run, total, memory, peak } = usage
  return (
    <details className="work">
      <summary>
        {plural(run.steps, 'step')}, {plural(run.pageReads, 'page')} read
      </summary>
      <table>
        <thead>
          <tr>
            <th scope="col">XDB counted</th>
            <th scope="col">This run</th>
            <th scope="col">Since it was opened</th>
            <th scope="col">Limit here</th>
          </tr>
        </thead>
        <tbody>
          <tr>
            <th scope="row">Steps</th>
            <td>{count(run.steps)}</td>
            <td>{count(total.steps)}</td>
            <td>none</td>
          </tr>
          <tr>
            <th scope="row">Pages read</th>
            <td>{count(run.pageReads)}</td>
            <td>{count(total.pageReads)}</td>
            <td>none</td>
          </tr>
          <tr>
            <th scope="row">Memory</th>
            <td>{size(memory)} held now</td>
            <td>{size(peak)} at most</td>
            <td>{memoryLimit / 1024 / 1024} MB</td>
          </tr>
        </tbody>
      </table>
      <p>Pages already in memory aren’t read again, so a second run often reads none. The totals include the page’s own look at the tables.</p>
    </details>
  )
}

function Output({ reply, isPlan }: { reply: Reply; isPlan: boolean }) {
  const { result, error } = reply
  if (error) return <p className="error">{error}</p>
  if (!result?.columns.length) return null
  if (isPlan) return <Plan rows={result.rows} />
  return (
    <div className="rows-box" tabIndex={0} role="region" aria-label="Rows">
      <table>
        <thead>
          <tr>
            {result.columns.map((column, i) => (
              <th key={i} scope="col" className={result.rows.length && result.rows.every((row) => row[i] === null || isNumber(row[i])) ? 'number' : undefined}>
                {column}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {result.rows.map((row, i) => (
            <tr key={i}>
              {row.map((cell, j) => (
                <td key={j} className={isNumber(cell) ? 'number' : undefined}>
                  <Value cell={cell} />
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  )
}

interface Props {
  engine: Engine
  /** The page selected in the map, or 0. */
  page: number
  onPage: (page: number) => void
}

export function Playground({ engine, page, onPage }: Props) {
  const { sql, setSql, phase, reply, isPlan, isSample, notice, asking } = engine
  const file = useRef<HTMLInputElement>(null)
  const keep = useRef<HTMLButtonElement>(null)
  /** How long the run has taken so far, once that is worth showing. */
  const [elapsed, setElapsed] = useState(0)
  const [sharing, setSharing] = useState(false)
  const slow = elapsed > 0

  useEffect(() => {
    if (phase !== 'running') return setElapsed(0)
    const start = performance.now()
    const timer = setInterval(() => setElapsed(performance.now() - start), 300)
    return () => clearInterval(timer)
  }, [phase])

  useEffect(() => onPage(0), [reply.name, onPage])
  useEffect(() => {
    if (asking) keep.current?.focus()
  }, [asking])

  const runNow = (text: string) => {
    setSql(text)
    engine.run(text)
  }

  const onKeyDown = (event: KeyboardEvent) => {
    if (event.key === 'Enter' && (event.ctrlKey || event.metaKey)) {
      event.preventDefault()
      if (phase === 'ready') engine.run(sql)
    }
  }

  const busy = phase !== 'ready'

  const example = (example: Example) => (
    <button
      key={example.name}
      type="button"
      aria-pressed={sql === example.sql}
      disabled={phase === 'running'}
      onClick={() => (isSample ? runNow(example.sql) : setSql(example.sql))}
    >
      {example.name}
    </button>
  )

  return (
    <section className="bench" id="playground" aria-label="Playground">
      <div className="examples">
        {isSample ? (
          <>
            <div role="group" aria-labelledby="run-reads">
              <span id="run-reads">Run a query</span>
              {examples.filter((e) => !e.writes).map(example)}
            </div>
            <div role="group" aria-labelledby="run-writes">
              <span id="run-writes">Run a change</span>
              {examples.filter((e) => e.writes).map(example)}
            </div>
          </>
        ) : (
          <>
            <p>{reply.name} is open in this tab only. It isn’t uploaded, and your copy on disk doesn’t change.</p>
            <div role="group" aria-labelledby="fill-in">
              <span id="fill-in">Fill in an example for {sampleName}. It won’t run by itself.</span>
              {examples.map(example)}
            </div>
          </>
        )}
      </div>

      <div className="query">
        <div className="editor">
          <div className="editor-inner">
            <pre aria-hidden="true">
              <Sql code={sql} />
              {'\n'}
            </pre>
            <textarea
              id="sql"
              aria-label="SQL"
              value={sql}
              onChange={(event) => setSql(event.target.value)}
              onKeyDown={onKeyDown}
              spellCheck={false}
              autoCapitalize="off"
              autoCorrect="off"
              autoComplete="off"
            />
          </div>
        </div>
        <div className="controls">
          {slow ? (
            <button type="button" className="run" onClick={engine.stop}>
              Stop
            </button>
          ) : (
            <button type="button" className="run" disabled={busy || !sql.trim()} onClick={() => engine.run(sql)}>
              Run
            </button>
          )}
          <button type="button" className="quiet" disabled={busy || !sql.trim()} onClick={() => engine.explain(sql)}>
            Show the plan
          </button>
          <button type="button" className="quiet" aria-expanded={sharing} onClick={() => setSharing(!sharing)}>
            Share
          </button>
          <span className="keys">Ctrl or ⌘ + Enter runs it</span>
        </div>
        {sharing && <Share key={sql} sql={sql} isSample={isSample} onClose={() => setSharing(false)} />}
        <div className="output">
          <div aria-live="polite">
          {notice && <p className="notice">{notice}</p>}
          {phase === 'failed' ? (
            <p className="error">
              The engine didn’t load. It needs a browser with WebAssembly. Reload the page to try again, or get XDB from GitHub.
            </p>
          ) : (
            <p className="summary">
              {phase === 'loading' && 'The engine is loading. '}
              {slow ? 'Running. ' : summary(reply, isPlan)}
              {slow && <span aria-hidden="true">{(elapsed / 1000).toFixed(1)} s so far.</span>}
              {reply.inTransaction && ' A transaction is open: COMMIT keeps its changes and ROLLBACK undoes them.'}
            </p>
          )}
          </div>
          <Output reply={reply} isPlan={isPlan} />
          {reply.usage && !isPlan && !slow && <Work usage={reply.usage} />}
        </div>
      </div>

      <div className="file">
        <header>
          <h2>{reply.name}</h2>
          <p>
            {plural(reply.map.pages.length, 'page')}, {size(reply.map.size)}
          </p>
        </header>
        <FileMap
          key={reply.name}
          reply={reply}
          page={page}
          onPage={onPage}
          onShow={(table) => !busy && runNow(`FROM ${quoteName(table)}\nLIMIT 100;`)}
        />
        {asking && (
          <div className="asking" role="group" aria-labelledby="asking">
            <p id="asking">The changes to {reply.name} haven’t been downloaded. They will be lost.</p>
            <div className="controls">
              <button type="button" className="quiet" ref={keep} onClick={engine.keep}>
                Keep them
              </button>
              <button type="button" className="quiet" onClick={() => (engine.save(), asking.go())}>
                Download, then go on
              </button>
              <button type="button" className="quiet" onClick={asking.go}>
                Discard them
              </button>
            </div>
          </div>
        )}
        <div className="controls">
          <button type="button" className="quiet" disabled={busy} onClick={() => file.current?.click()}>
            Open a .db file
          </button>
          <button type="button" className="quiet" disabled={busy} onClick={engine.save}>
            Download
          </button>
          <button type="button" className="quiet" disabled={busy} onClick={() => engine.reset(isSample ? undefined : examples[0].sql)}>
            {isSample ? 'Start over' : `Open a new ${sampleName}`}
          </button>
          <input
            ref={file}
            id="open-file"
            type="file"
            hidden
            accept=".db,.sqlite,.sqlite3,.db3,application/vnd.sqlite3"
            onChange={(event) => {
              const chosen = event.target.files?.[0]
              if (chosen) void engine.open(chosen)
              event.target.value = ''
            }}
          />
        </div>
      </div>
    </section>
  )
}

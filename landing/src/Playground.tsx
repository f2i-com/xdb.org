import { useEffect, useRef, useState, type KeyboardEvent } from 'react'
import { FileMap } from './FileMap.tsx'
import { count, plural, size, time } from './format.ts'
import { examples, sampleName } from './marina.ts'
import type { Cell, Reply } from './session.ts'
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

function Plan({ rows }: { rows: Cell[][] }) {
  const number = (cell: Cell) => (isNumber(cell) ? Number(cell.n) : 0)
  const under = (parent: number) => {
    const steps = rows.filter((row) => number(row[1]) === parent && number(row[0]) !== parent)
    return steps.length ? (
      <ul>
        {steps.map((row) => (
          <li key={number(row[0])}>
            {String(row[3])}
            {under(number(row[0]))}
          </li>
        ))}
      </ul>
    ) : null
  }
  return <div className="plan">{under(0)}</div>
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

export function Playground({ engine }: { engine: Engine }) {
  const { sql, setSql, phase, reply, isPlan, notice } = engine
  const file = useRef<HTMLInputElement>(null)
  const isSample = reply.name === sampleName
  const [slow, setSlow] = useState(false)

  useEffect(() => {
    if (phase !== 'running') return setSlow(false)
    const timer = setTimeout(() => setSlow(true), 300)
    return () => clearTimeout(timer)
  }, [phase])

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

  return (
    <section className="bench" id="playground" aria-label="Playground">
      <div className="examples" role="group" aria-label="Examples">
        {isSample ? (
          examples.map((example) => (
            <button key={example.name} type="button" aria-pressed={sql === example.sql} disabled={phase === 'running'} onClick={() => runNow(example.sql)}>
              {example.name}
            </button>
          ))
        ) : (
          <p>
            {reply.name} is open in this tab only. It isn’t uploaded, and your copy on disk doesn’t change.
          </p>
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
          <span className="keys">Ctrl or ⌘ + Enter runs it</span>
        </div>
        <div className="output" aria-live="polite">
          {notice && <p className="notice">{notice}</p>}
          {phase === 'failed' ? (
            <p className="error">
              The engine didn’t load. It needs a browser with WebAssembly. Reload the page to try again, or get XDB from GitHub.
            </p>
          ) : (
            <p className="summary">
              {phase === 'loading' && 'The engine is loading. '}
              {slow ? 'Running…' : summary(reply, isPlan)}
              {reply.inTransaction && ' A transaction is open: COMMIT keeps its changes and ROLLBACK undoes them.'}
            </p>
          )}
          <Output reply={reply} isPlan={isPlan} />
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
          onShow={(table) => !busy && runNow(`FROM ${quoteName(table)}\nLIMIT 100;`)}
        />
        <div className="controls">
          <button type="button" className="quiet" disabled={busy} onClick={() => file.current?.click()}>
            Open a .db file
          </button>
          <button type="button" className="quiet" disabled={busy} onClick={engine.save}>
            Download
          </button>
          <button
            type="button"
            className="quiet"
            disabled={busy}
            onClick={() => engine.reset(isSample ? undefined : examples[0].sql)}
          >
            {isSample ? 'Start over' : `Back to ${sampleName}`}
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

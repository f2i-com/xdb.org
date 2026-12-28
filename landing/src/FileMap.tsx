import { useMemo, useState, type PointerEvent } from 'react'
import type { FileMap as Map, FilePage } from './filemap.ts'
import { count, plural, size } from './format.ts'
import type { Reply } from './session.ts'

const shownPages = 1600

/** Tables share one family of colours and indexes another. */
const tints = (map: Map) => {
  const used = { schema: 0, table: 0, index: 0 }
  return map.owners.map(({ type }) => `${type}-${used[type]++ % 3}`)
}

function describe(map: Map, page: number): string {
  const [owner, kind, used] = map.pages[page - 1]
  const { name, type } = map.owners[owner] ?? {}
  const full = `${Math.round(used * 100)}% full`
  if (kind === 'free') return `Page ${count(page)} is empty and ready to be used again.`
  if (kind === 'other' || !name) return `Page ${count(page)} isn’t part of a table or an index.`
  if (type === 'schema') return `Page ${count(page)} holds the file header and the list of tables, ${full}.`
  if (kind === 'overflow') return `Page ${count(page)} holds the rest of a long row in ${name}.`
  if (kind === 'branch') return `Page ${count(page)} points to the other pages of ${name}, ${full}.`
  return `Page ${count(page)} holds ${type === 'index' ? 'entries' : 'rows'} of ${name}, ${full}.`
}

export function FileMap({ reply, onShow }: { reply: Reply; onShow: (table: string) => void }) {
  const { map, touched } = reply
  const [page, setPage] = useState(0)
  const [picked, setPicked] = useState(-1)
  const colours = useMemo(() => tints(map), [map])
  const changed = useMemo(() => new Set(touched), [touched])
  const pages = map.pages.slice(0, shownPages)
  const columns = Math.max(12, Math.ceil(Math.sqrt(pages.length * 1.5)))
  const lines = Math.ceil(pages.length / columns)
  const free = map.pages.filter(([, kind]) => kind === 'free').length

  const point = (event: PointerEvent) => {
    const tile = (event.target as Element).closest('[data-page]')
    if (tile) setPage(Number(tile.getAttribute('data-page')))
  }

  const tile = ([owner, kind, used]: FilePage, i: number) => {
    const number = i + 1
    const height = Math.max(0.6, used * 8.8)
    const state = `${changed.has(number) ? ' changed' : ''}${picked >= 0 && picked !== owner ? ' dim' : ''}${page === number ? ' at' : ''}`
    return (
      <g key={number} data-page={number} className={`${kind === 'free' ? 'free' : (colours[owner] ?? 'free')} ${kind}${state}`}>
        <rect className="slot" x={(i % columns) * 10 + 0.6} y={Math.floor(i / columns) * 10 + 0.6} width="8.8" height="8.8" rx="1.3" />
        {kind !== 'free' && (
          <rect className="fill" x={(i % columns) * 10 + 0.6} y={Math.floor(i / columns) * 10 + 9.4 - height} width="8.8" height={height} rx="1.3" />
        )}
      </g>
    )
  }

  return (
    <>
      <svg
        className="map"
        viewBox={`0 0 ${columns * 10} ${lines * 10}`}
        role="img"
        aria-label={`Map of ${reply.name}: ${plural(map.pages.length, 'page')}, ${count(touched.length)} changed by the last run.`}
        onPointerMove={point}
        onPointerDown={point}
        onPointerLeave={(event) => event.pointerType === 'mouse' && setPage(0)}
      >
        {pages.map(tile)}
      </svg>
      <p className="map-note">
        {page > 0 && page <= map.pages.length
          ? describe(map, page)
          : `Each tile is one ${size(map.pageSize)} page of the file, filled as far as the page is full.`}
        {map.pages.length > shownPages && page === 0 && ` The first ${count(shownPages)} are shown.`}
      </p>
      <ul className="owners">
        <li className="changed-key">
          <span className="swatch changed" />
          Changed by the last run
          <span className="figure">{plural(touched.length, 'page')}</span>
        </li>
        {map.owners.slice(1, 25).map((owner, i) => (
          <li key={owner.name}>
            <button
              type="button"
              className="owner"
              aria-pressed={picked === i + 1}
              title={`Find the pages of ${owner.name}`}
              onClick={() => setPicked(picked === i + 1 ? -1 : i + 1)}
            >
              <span className={`swatch ${colours[i + 1]}`} />
              {owner.name}
              <span className="figure">{plural(owner.pages, 'page')}</span>
            </button>
            {owner.type === 'table' ? (
              <button type="button" className="rows" onClick={() => onShow(owner.name)} aria-label={`Show the rows of ${owner.name}`}>
                {plural(owner.rows, 'row')}
              </button>
            ) : (
              <span className="rows">index</span>
            )}
          </li>
        ))}
        {map.owners.length > 25 && <li>and {plural(map.owners.length - 25, 'more table or index', 'more tables and indexes')}</li>}
        {free > 0 && (
          <li className="changed-key">
            <span className="swatch free" />
            Empty
            <span className="figure">{plural(free, 'page')}</span>
          </li>
        )}
      </ul>
    </>
  )
}

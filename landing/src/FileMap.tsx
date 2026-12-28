import { useMemo, useState, type KeyboardEvent, type MouseEvent, type PointerEvent } from 'react'
import type { FileMap as Map, FilePage } from './filemap.ts'
import { count, plural, size } from './format.ts'
import type { Reply } from './reply.ts'

const shownPages = 1600
const shownLinks = 12

/** Tables share one family of colours and indexes another. */
const tints = (map: Map) => {
  const used = { schema: 0, table: 0, index: 0 }
  return map.owners.map(({ type }) => `${type}-${used[type]++ % 3}`)
}

const percent = (used: number) => `${Math.round(used * 100)}% full`

function describe(map: Map, page: number): string {
  const [owner, kind, used] = map.pages[page - 1]
  const { name, type } = map.owners[owner] ?? {}
  if (kind === 'free') return `Page ${count(page)} is empty and ready to be used again.`
  if (kind === 'other' || !name)
    return `Nothing known points to page ${count(page)}. It may belong to something this map can’t read, or the file may be damaged.`
  if (type === 'schema') return `Page ${count(page)} holds ${page === 1 ? 'the file header and ' : ''}the list of tables, ${percent(used)}.`
  if (kind === 'overflow') return `Page ${count(page)} holds the rest of a long row in ${name}.`
  if (kind === 'branch') return `Page ${count(page)} points to the other pages of ${name}, ${percent(used)}.`
  return `Page ${count(page)} holds ${type === 'index' ? 'entries' : 'rows'} of ${name}, ${percent(used)}.`
}

const holds = ([, kind, used, cells]: FilePage) => {
  if (kind === 'free') return 'empty'
  if (kind === 'other') return 'not part of anything known'
  if (kind === 'overflow') return `the rest of a long row, ${percent(used)}`
  return `${plural(cells, 'cell')}, ${percent(used)}`
}

function Details({ reply, page, onPage }: { reply: Reply; page: number; onPage: (page: number) => void }) {
  const { map, touched, before } = reply
  const now = map.pages[page - 1]
  const [owner, kind, used, cells, parent] = now
  const children = useMemo(() => map.pages.flatMap((other, i) => (other[4] === page ? [i + 1] : [])), [map, page])
  const old = before?.[page - 1]
  const types = {
    leaf: map.owners[owner]?.type === 'index' ? 'Leaf page of an index: holds entries' : 'Leaf page of a table: holds rows',
    branch: 'Branch page: points to other pages',
    overflow: 'Overflow page: the rest of a long row',
    free: 'Free page: empty, to be used again',
    other: 'Unknown',
  }
  const link = (number: number) => (
    <button key={number} type="button" className="link" onClick={() => onPage(number)}>
      {count(number)}
    </button>
  )
  return (
    <dl className="page-facts">
      <div>
        <dt>Part of</dt>
        <dd>{map.owners[owner] ? (map.owners[owner].type === 'schema' ? 'the list of tables' : `${map.owners[owner].type} ${map.owners[owner].name}`) : 'nothing'}</dd>
      </div>
      <div>
        <dt>Type</dt>
        <dd>{types[kind]}</dd>
      </div>
      {kind !== 'free' && kind !== 'other' && (
        <div>
          <dt>In use</dt>
          <dd>
            {percent(used)}
            {kind !== 'overflow' && `, ${plural(cells, 'cell')}`}
          </dd>
        </div>
      )}
      <div>
        <dt>{kind === 'free' ? 'Listed on' : kind === 'overflow' ? 'Continues' : 'Parent'}</dt>
        <dd>{parent ? <>page {link(parent)}</> : kind === 'free' ? 'the file header' : kind === 'other' ? 'not known' : 'none, it’s the first page of its tree'}</dd>
      </div>
      {children.length > 0 && (
        <div>
          <dt>Points to</dt>
          <dd>
            {children.length === 1 ? 'page ' : 'pages '}
            {children.slice(0, shownLinks).flatMap((child, i) => (i ? [', ', link(child)] : [link(child)]))}
            {children.length > shownLinks && ` and ${count(children.length - shownLinks)} more`}
          </dd>
        </div>
      )}
      <div>
        <dt>Last run</dt>
        <dd>
          {!touched.includes(page)
            ? 'didn’t change it'
            : old
              ? holds(old) === holds(now)
                ? 'changed its bytes'
                : `changed it. Before: ${holds(old)}. Now: ${holds(now)}`
              : 'added it'}
        </dd>
      </div>
    </dl>
  )
}

interface Props {
  reply: Reply
  /** The selected page, or 0. */
  page: number
  onPage: (page: number) => void
  onShow: (table: string) => void
}

export function FileMap({ reply, page: selected, onPage, onShow }: Props) {
  const { map, touched, removed } = reply
  const [pointed, setPointed] = useState(0)
  const [picked, setPicked] = useState(-1)
  const colours = useMemo(() => tints(map), [map])
  const changed = useMemo(() => new Set(touched), [touched])
  const pages = map.pages.slice(0, shownPages)
  const columns = Math.max(12, Math.ceil(Math.sqrt(pages.length * 1.5)))
  const lines = Math.ceil(pages.length / columns)
  const free = map.pages.filter(([, kind]) => kind === 'free').length
  const page = selected <= map.pages.length ? selected : 0
  const told = pointed && pointed <= map.pages.length ? pointed : page

  const pageAt = (event: PointerEvent | MouseEvent) =>
    Number((event.target as Element).closest('[data-page]')?.getAttribute('data-page') ?? 0)

  const onKeyDown = (event: KeyboardEvent) => {
    const steps: Record<string, number> = { ArrowLeft: -1, ArrowRight: 1, ArrowUp: -columns, ArrowDown: columns, PageUp: -columns * 5, PageDown: columns * 5 }
    const last = pages.length
    let next: number
    if (event.key === 'Home') next = 1
    else if (event.key === 'End') next = last
    else if (event.key === 'Escape' && page) next = 0
    else if (event.key in steps && !event.altKey && !event.ctrlKey && !event.metaKey)
      next = page ? Math.min(last, Math.max(1, Math.min(page, last) + steps[event.key])) : 1
    else return
    event.preventDefault()
    setPointed(0)
    onPage(next)
  }

  const tile = (filePage: FilePage, i: number) => {
    const [owner, kind, used] = filePage
    const number = i + 1
    const height = Math.max(0.6, used * 8.8)
    const state = `${changed.has(number) ? ' changed' : ''}${picked >= 0 && picked !== owner ? ' dim' : ''}${told === number ? ' at' : ''}${page === number ? ' selected' : ''}`
    return (
      <g
        key={number}
        id={`page-${number}`}
        data-page={number}
        role="option"
        aria-selected={page === number}
        aria-label={`Page ${number}, ${map.owners[owner]?.name ?? 'no table'}, ${holds(filePage)}${changed.has(number) ? ', changed by the last run' : ''}`}
        className={`${kind === 'free' ? 'free' : (colours[owner] ?? 'free')} ${kind}${state}`}
      >
        <rect className="slot" x={(i % columns) * 10 + 0.6} y={Math.floor(i / columns) * 10 + 0.6} width="8.8" height="8.8" rx="1.3" />
        {kind !== 'free' && (
          <rect className="fill" x={(i % columns) * 10 + 0.6} y={Math.floor(i / columns) * 10 + 9.4 - height} width="8.8" height={height} rx="1.3" />
        )}
      </g>
    )
  }

  return (
    <>
      {map.declared > map.pages.length && (
        <p className="notice">
          The header says this file has {plural(map.declared, 'page')}, but there are only {count(map.pages.length)}. The rest is missing.
        </p>
      )}
      <svg
        className="map"
        viewBox={`0 0 ${columns * 10} ${lines * 10}`}
        role="listbox"
        tabIndex={0}
        aria-label={`Pages of ${reply.name}. ${plural(map.pages.length, 'page')}, ${count(touched.length)} changed by the last run. Arrow keys choose a page.`}
        aria-activedescendant={page && page <= pages.length ? `page-${page}` : undefined}
        onKeyDown={onKeyDown}
        onPointerMove={(event) => event.pointerType === 'mouse' && setPointed(pageAt(event))}
        onPointerLeave={() => setPointed(0)}
        onClick={(event) => {
          const at = pageAt(event)
          if (at) onPage(at === page ? 0 : at)
        }}
      >
        {pages.map(tile)}
      </svg>
      <p className="map-note" aria-live={page ? 'polite' : undefined}>
        {told
          ? describe(map, told)
          : `Each tile is one ${size(map.pageSize)} page of the file, filled as far as the page is full. Choose one to see what’s in it.`}
        {map.pages.length > shownPages && !told && ` The first ${count(shownPages)} are shown.`}
      </p>
      {page > 0 && <Details reply={reply} page={page} onPage={onPage} />}
      <ul className="owners">
        <li className="changed-key">
          <span className="swatch changed" />
          Changed by the last run
          <span className="figure">{plural(touched.length, 'page')}</span>
        </li>
        {removed > 0 && (
          <li className="changed-key">
            <span className="swatch gone" />
            Removed by the last run
            <span className="figure">{plural(removed, 'page')}</span>
          </li>
        )}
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
              <button type="button" className="rows" onClick={() => onShow(owner.name)}>
                {plural(owner.rows, 'row')}
                <span className="hidden-text"> of {owner.name}, show them</span>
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

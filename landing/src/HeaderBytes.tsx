import { count } from './format.ts'

const encodings = ['not set', 'UTF-8', 'UTF-16le', 'UTF-16be']

interface Props {
  header: number[]
  name: string
  /** The page selected in the map. */
  page: number
  onPage: (page: number) => void
}

export function HeaderBytes({ header, name, page, onPage }: Props) {
  const read = (from: number, length: number) => header.slice(from, from + length).reduce((sum, byte) => sum * 256 + byte, 0)
  const version = read(96, 4)
  const pageSize = read(16, 2)
  const fields: [from: number, to: number, label: string, value: string][] = [
    [0, 16, 'The words every SQLite 3 file starts with', 'SQLite format 3'],
    [16, 18, 'Page size', `${count(pageSize === 1 ? 65536 : pageSize)} bytes`],
    [24, 28, 'Goes up with every change', count(read(24, 4))],
    [28, 32, 'Pages in the file', count(read(28, 4))],
    [56, 60, 'How text is stored', encodings[read(56, 4)] ?? 'unknown'],
    [96, 100, 'SQLite version', `${Math.floor(version / 1e6)}.${Math.floor(version / 1000) % 1000}.${version % 1000}`],
  ]
  const field = (at: number) => fields.findIndex(([from, to]) => at >= from && at < to)

  return (
    <figure className={page === 1 ? 'header-bytes at' : 'header-bytes'}>
      <figcaption>
        The first 100 bytes of {name}, at the start of{' '}
        <button type="button" className="link" aria-pressed={page === 1} onClick={() => onPage(page === 1 ? 0 : 1)}>
          page 1
        </button>
        {page === 1 && ', which is selected in the map'}
      </figcaption>
      <div className="bytes" aria-hidden="true">
        {header.map((byte, i) => (
          <span key={i} className={field(i) >= 0 ? `field-${field(i)}` : undefined}>
            {byte.toString(16).padStart(2, '0')}
          </span>
        ))}
      </div>
      <dl>
        {fields.map(([, , label, value], i) => (
          <div key={label}>
            <dt>
              <span className={`swatch field-${i}`} />
              {label}
            </dt>
            <dd>{value}</dd>
          </div>
        ))}
      </dl>
    </figure>
  )
}

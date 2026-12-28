// Reads a SQLite 3 file the way a disk map would: which table or index each
// page belongs to, what kind of page it is, and how full it is.

export type PageKind = 'leaf' | 'branch' | 'overflow' | 'free' | 'other'

/**
 * owner is an index into `owners`, or -1. used is 0 to 1. parent is the page
 * that points to this one, or 0 if there is none or it isn't known.
 */
export type FilePage = [owner: number, kind: PageKind, used: number, cells: number, parent: number]

export interface Owner {
  name: string
  type: 'schema' | 'table' | 'index'
  root: number
  pages: number
  rows: number
}

export interface FileMap {
  pageSize: number
  size: number
  /** The 100-byte file header. */
  header: number[]
  owners: Owner[]
  pages: FilePage[]
  /** How many pages the header says there are, where it can be trusted. */
  declared: number
}

export interface Root {
  name: string
  type: 'table' | 'index'
  root: number
}

export function mapFile(bytes: Uint8Array, roots: Root[]): FileMap {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength)
  const stored = view.getUint16(16)
  const pageSize = stored === 1 ? 65536 : stored
  const usable = pageSize - bytes[20]
  const count = Math.floor(bytes.length / pageSize)
  const pages: FilePage[] = Array.from({ length: count }, () => [-1, 'other', 0, 0, 0])
  const seen = new Uint8Array(count + 1)
  const owners: Owner[] = [
    { name: 'sqlite_schema', type: 'schema', root: 1, pages: 0, rows: 0 },
    ...roots.map((r) => ({ ...r, pages: 0, rows: 0 })),
  ]

  const claim = (page: number, owner: number, kind: PageKind, used: number, cells: number, parent: number) => {
    if (page < 1 || page > count || seen[page]) return false
    seen[page] = 1
    pages[page - 1] = [owner, kind, Math.round(Math.min(1, Math.max(0, used)) * 100) / 100, cells, parent]
    if (owner >= 0) owners[owner].pages++
    return true
  }

  // [value, bytes read]. Lengths fit a double; the ninth byte is whole.
  const varint = (at: number): [number, number] => {
    let value = 0
    for (let i = 0; i < 8; i++) {
      const byte = bytes[at + i]
      value = value * 128 + (byte & 127)
      if (byte < 128) return [value, i + 1]
    }
    return [value * 256 + bytes[at + 8], 9]
  }

  const overflow = (first: number, left: number, owner: number, from: number) => {
    let page = first
    while (left > 0 && claim(page, owner, 'overflow', left / (usable - 4), 0, from)) {
      left -= usable - 4
      from = page
      page = view.getUint32((page - 1) * pageSize)
    }
  }

  const walk = (root: number, owner: number) => {
    const todo: [page: number, parent: number][] = [[root, 0]]
    while (todo.length) {
      const [page, parent] = todo.pop()!
      if (page < 1 || page > count || seen[page]) continue
      const start = (page - 1) * pageSize
      const head = start + (page === 1 ? 100 : 0)
      const flag = bytes[head]
      const branch = flag === 5 || flag === 2
      const table = flag === 5 || flag === 13
      if (!branch && flag !== 13 && flag !== 10) continue

      const cells = view.getUint16(head + 3)
      const pointers = head + (branch ? 12 : 8)
      const content = view.getUint16(head + 5) || 65536
      let free = content - (pointers + cells * 2 - start) + bytes[head + 7]
      for (let at = view.getUint16(head + 1), n = 0; at && at + 4 <= pageSize && n < pageSize / 4; n++) {
        free += view.getUint16(start + at + 2)
        at = view.getUint16(start + at)
      }
      claim(page, owner, branch ? 'branch' : 'leaf', 1 - free / usable, cells, parent)
      if (!(table && branch)) owners[owner].rows += cells

      const most = table ? usable - 35 : Math.floor(((usable - 12) * 64) / 255) - 23
      const least = Math.floor(((usable - 12) * 32) / 255) - 23
      for (let i = 0; i < cells; i++) {
        let at = start + view.getUint16(pointers + i * 2)
        if (branch) {
          todo.push([view.getUint32(at), page])
          at += 4
        }
        if (table && branch) continue
        const [payload, read] = varint(at)
        at += read
        if (table) at += varint(at)[1]
        if (payload <= most) continue
        const spill = least + ((payload - least) % (usable - 4))
        const local = spill <= most ? spill : least
        overflow(view.getUint32(at + local), payload - local, owner, page)
      }
      if (branch) todo.push([view.getUint32(head + 8), page])
    }
  }

  // A damaged file can point anywhere; what was mapped until then still holds.
  const safely = (work: () => void) => {
    try {
      work()
    } catch (error) {
      if (!(error instanceof RangeError)) throw error
    }
  }

  owners.forEach((owner, i) => safely(() => walk(owner.root, i)))
  safely(() => {
    let trunk = view.getUint32(32)
    let before = 0
    while (claim(trunk, -1, 'free', 0, 0, before)) {
      const at = (trunk - 1) * pageSize
      const leaves = Math.min(view.getUint32(at + 4), pageSize / 4 - 2)
      for (let i = 0; i < leaves; i++) claim(view.getUint32(at + 8 + i * 4), -1, 'free', 0, 0, trunk)
      before = trunk
      trunk = view.getUint32(at)
    }
  })

  // Old versions of SQLite left the count alone; then these two differ.
  const declared = view.getUint32(24) === view.getUint32(92) ? view.getUint32(28) : count
  return { pageSize, size: bytes.length, header: Array.from(bytes.subarray(0, 100)), owners, pages, declared }
}

/** Page numbers in `after` whose bytes differ from `before`, or that are new. */
export function changedPages(before: Uint8Array, after: Uint8Array, pageSize: number): number[] {
  const changed: number[] = []
  for (let at = 0, page = 1; at < after.length; at += pageSize, page++) {
    let same = at + pageSize <= before.length
    for (let i = at; same && i < at + pageSize; i++) same = before[i] === after[i]
    if (!same) changed.push(page)
  }
  return changed
}

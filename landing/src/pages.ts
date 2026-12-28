export type Page = '/' | '/benchmarks/'

/** What each page says about itself in its <head>. The build uses it too. */
export const pages: Record<Page, { title: string; description: string }> = {
  '/': {
    title: 'XDB: a SQLite-compatible database in safe Rust',
    description:
      'XDB reads and writes ordinary SQLite 3 files from Rust programs and web pages. Written in safe Rust, open source, with a playground that runs in your browser.',
  },
  '/benchmarks/': {
    title: 'XDB and SQLite compared in your browser',
    description:
      'Run the same SQL in XDB and in SQLite’s own WebAssembly build, on your device. Every result is checked before any time is compared.',
  },
}

export const pageOf = (path: string): Page => (path.startsWith('/benchmarks') ? '/benchmarks/' : '/')

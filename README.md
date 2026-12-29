<p align="center">
  <a href="https://xdb.org"><img src=".github/readme/banner.png" width="100%" alt="XDB: a SQLite-compatible database, written in safe Rust"></a>
</p>

<p align="center">
  <a href="https://github.com/f2i-com/xdb.org/actions/workflows/ci.yml"><img src="https://github.com/f2i-com/xdb.org/actions/workflows/ci.yml/badge.svg?branch=main" alt="Tests"></a>
  <a href="https://github.com/f2i-com/xdb.org/releases/latest"><img src="https://img.shields.io/github/v/release/f2i-com/xdb.org?label=release&color=0b7fab" alt="Latest release"></a>
  <a href="#the-crates"><img src="https://img.shields.io/badge/unsafe-forbidden-0f8a78" alt="Unsafe code: forbidden"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-3b5366" alt="License: Apache 2.0"></a>
</p>

<p align="center">
  <b><a href="https://xdb.org">Try it in your browser</a></b>
  &nbsp;&nbsp;|&nbsp;&nbsp; <a href="#quick-start">Quick start</a>
  &nbsp;&nbsp;|&nbsp;&nbsp; <a href="#speed">Speed</a>
  &nbsp;&nbsp;|&nbsp;&nbsp; <a href="#what-works">What works</a>
  &nbsp;&nbsp;|&nbsp;&nbsp; <a href="https://github.com/f2i-com/xdb.org/releases">Releases</a>
</p>

XDB reads and writes ordinary SQLite 3 files, from Rust programs and from web pages. It understands the SQL of SQLite 3.54.1, and you decide how much work, memory and reading any piece of SQL may use. It is made for [ZIPP](https://github.com/f2i-com/zipp.org) and [SoftN](https://github.com/f2i-com/softn.com), and works just as well on its own.

<table>
  <tr>
    <td width="50%" valign="top"><b>🗄️ Ordinary files</b><br>Databases are SQLite 3 files, in both directions. Open one that SQLite made, or export one and open it with any SQLite tool.</td>
    <td width="50%" valign="top"><b>🦀 Safe Rust</b><br>Every crate has <code>#![forbid(unsafe_code)]</code>. There is no C code, and the engine depends on no other package.</td>
  </tr>
  <tr>
    <td width="50%" valign="top"><b>🛡️ Firm limits</b><br>Set the most steps, memory and page reads a connection may use. SQL that needs more <a href="#sql-you-didnt-write">stops with an error</a>.</td>
    <td width="50%" valign="top"><b>⚡ Quick</b><br>No slower than SQLite's own WebAssembly build in any of our 27 benchmarks, and clearly faster in 20. <a href="#speed">See the numbers.</a></td>
  </tr>
  <tr>
    <td width="50%" valign="top"><b>🌐 Made for the web</b><br>One WebAssembly file, a 1.2 MB download with Brotli. It also runs in Node.js, Bun and Deno.</td>
    <td width="50%" valign="top"><b>✂️ Shorter SQL</b><br>Start with <code>FROM</code>, write <code>GROUP BY ALL</code>, leave out columns with <code>EXCLUDE</code>. <a href="#shorter-sql-if-you-like">Only if you want to.</a></td>
  </tr>
</table>

## Quick start

### JavaScript

Download `xdb-0.1.9-wasm.js` and `xdb-0.1.9-wasm.wasm` from the [latest release](https://github.com/f2i-com/xdb.org/releases/latest) and put them next to each other.

```js
import init, { WasmConnection } from './xdb-0.1.9-wasm.js'

await init() // In Node.js: await init({ module_or_path: readFileSync('xdb-0.1.9-wasm.wasm') })

const db = new WasmConnection(
  undefined, undefined, undefined, // a new database; pass the bytes of a .db file to open one
  4096,                            // page size
  50_000_000n,                     // most steps
  64n * 1024n * 1024n,             // most memory, in bytes
  200_000n,                        // most page reads
)

db.execute_json(`
  CREATE TABLE tasks (id INTEGER PRIMARY KEY, title TEXT NOT NULL, done INTEGER NOT NULL DEFAULT 0);
  INSERT INTO tasks (title, done) VALUES ('Write the report', 1), ('Call Ada', 0);
`)

const open = JSON.parse(db.execute_json('SELECT id, title FROM tasks WHERE done = ?', '[0]'))
console.log(open.columns, open.rows) // ['id', 'title'] [[2, 'Call Ada']]

const file = db.export_bytes() // a Uint8Array: an ordinary SQLite file, ready to save or download
db.free()
```

### Rust

```sh
cargo add xdb-sqlite --git https://github.com/f2i-com/xdb.org --tag v0.1.9
```

```rust
use xdb_sqlite::{ConnectionOptions, QueryParams, SqlValue, SqliteConnection};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = SqliteConnection::open_in_memory(ConnectionOptions::default())?;

    db.execute(
        "CREATE TABLE tasks (id INTEGER PRIMARY KEY, title TEXT NOT NULL, done INTEGER NOT NULL DEFAULT 0);
         INSERT INTO tasks (title, done) VALUES ('Write the report', 1), ('Call Ada', 0);",
    )?;

    let open = db.execute_with_params(
        "SELECT id, title FROM tasks WHERE done = ?",
        &QueryParams::positional(vec![SqlValue::Int(0)]),
    )?;
    println!("{:?}: {} open", open.columns, open.rows.len());

    std::fs::write("tasks.db", db.to_bytes())?; // an ordinary SQLite file
    Ok(())
}
```

To set limits in Rust, put a `BudgetMeter` from `xdb-core` into `ConnectionOptions`.

## Speed

In Chrome, XDB 0.1.8 takes no longer than SQLite's own WebAssembly build in any of the 27 benchmarks on [xdb.org](https://xdb.org/benchmarks/). In 20 of them it is clearly faster, and the seven grey ones are too close to call.

<p align="center">
  <a href="https://xdb.org/benchmarks/"><img src=".github/readme/speed.svg" width="100%" alt="Bar chart: how many times as fast as SQLite XDB is in each of 27 benchmarks, from 26 times to the same time. The table below has the numbers."></a>
</p>

<details>
<summary><b>All 27 as a table</b></summary>
<br>

| Benchmark | SQLite | XDB 0.1.8 | XDB is | It was in 0.1.7 |
| :-- | --: | --: | --: | --: |
| The 12 piers | 2.89 ms | 0.111 ms | **26×** | 25× |
| Update 2,000 rows | 1.01 ms | 0.237 ms | **4.26×** | 4.44× |
| Count different fees | 31.3 ms | 10.2 ms | **3.07×** | 3.06× |
| Few groups | 21.6 ms | 7.30 ms | **2.96×** | 2.84× |
| The 14 lengths of stay | 15.8 ms | 5.80 ms | **2.72×** | 2.68× |
| Add 1,000 rows shuffled | 0.404 ms | 0.178 ms | **2.27×** | 1.97× |
| Running totals and places | 189.1 ms | 92.0 ms | **2.06×** | 2.06× |
| Update 95,000 rows | 15.8 ms | 9.00 ms | **1.76×** | 1.83× |
| Add 1,000 rows in order | 0.283 ms | 0.163 ms | **1.74×** | 1.66× |
| Names that start with “mari” | 0.171 ms | 0.108 ms | **1.58×** | 1.46× |
| Page 3,001, by OFFSET | 1.30 ms | 0.867 ms | **1.50×** | 1.49× |
| Page 3,001, by position | 0.0338 ms | 0.0237 ms | **1.43×** | 0.72× |
| Join on two columns | 31.7 ms | 22.3 ms | **1.42×** | 1.43× |
| Add or update 1,000 rows | 0.305 ms | 0.219 ms | **1.39×** | 1.38× |
| Move 250 keys | 0.221 ms | 0.163 ms | **1.36×** | 1.33× |
| One week of arrivals | 0.0216 ms | 0.0168 ms | **1.29×** | 1.21× |
| Many groups | 37.6 ms | 29.8 ms | **1.26×** | 1.31× |
| Three pairs of values | 0.408 ms | 0.364 ms | **1.12×** | 0.89× |
| Filter without an index | 2.75 ms | 2.45 ms | **1.12×** | 1.09× |
| Delete two months | 13.0 ms | 11.7 ms | **1.11×** | 1.07× |
| Update 2,000 indexed dates | 6.80 ms | 6.30 ms | **1.08×** | 1.05× |
| Filter with an index | 0.0735 ms | 0.0706 ms | **1.04×** | 0.84× |
| Find one stay | 0.0075 ms | 0.0071 ms | **1.04×** | 0.83× |
| Biggest spenders | 0.279 ms | 0.271 ms | **1.03×** | 0.70× |
| Add 300 stays | 0.457 ms | 0.457 ms | **1.00×** | 0.84× |
| Top ten, with costly columns | 5.10 ms | 5.10 ms | **1.00×** | 0.95× |
| Add 500 rows one by one | 2.15 ms | 2.15 ms | **1.00×** | 0.95× |

</details>

These are medians over four rounds with the released files, all on one computer, against SQLite 3.54.1. In a shorter run, 0.1.9 was as fast. Every call prepares its SQL again. Close results can go either way from one run to the next, and other computers and browsers give other numbers. [Run it on yours](https://xdb.org/benchmarks/): the full suite takes a minute or two.

## What works

| Part | Included |
| :-- | :-- |
| **Tables** | `STRICT`, `WITHOUT ROWID`, `AUTOINCREMENT`, `CHECK`, `UNIQUE`, `DEFAULT`, generated columns, foreign keys with all their actions |
| **Indexes** | On columns and expressions, unique and partial |
| **Views and triggers** | `BEFORE`, `AFTER` and `INSTEAD OF`, with `WHEN`, `OLD`, `NEW` and `RAISE()` |
| **Changing data** | `INSERT`, `UPDATE ... FROM`, `DELETE`, `ON CONFLICT`, `RETURNING` |
| **Queries** | All joins, subqueries, `WITH RECURSIVE`, `UNION`, `INTERSECT`, `EXCEPT`, window functions with every kind of frame |
| **Functions** | JSON, dates and times, maths, `printf`, `generate_series`, aggregates with `DISTINCT`, `FILTER` and `ORDER BY` |
| **Transactions** | Rollback journal, nested `SAVEPOINT`, recovery after a crash, reading of WAL files |
| **Upkeep** | `ALTER TABLE`, `VACUUM`, `REINDEX`, `ANALYZE`, `EXPLAIN QUERY PLAN`, `PRAGMA integrity_check` |

**Not there:** full-text search, R-trees and other virtual tables, `ATTACH`, temporary tables, the `jsonb` functions and loadable extensions.

### Shorter SQL, if you like

`execute_xdb_json` and `Dialect::Xdb` also accept these. Everything else stays SQLite's SQL.

```sql
FROM stays; -- every column of every row
FROM stays SELECT pier, sum(nights) GROUP BY ALL ORDER BY ALL;
SELECT * EXCLUDE (id) FROM stays WHERE boat ILIKE 'mar%';
SELECT * REPLACE (nights * 2 AS nights) FROM stays;
SELECT '42'::INTEGER + 1;
```

## SQL you didn't write

A query from a user, a plugin or a language model can run forever or fill the memory. Give it a connection of its own, with limits:

```js
// A copy of the database, 1,000,000 steps, 16 MiB of memory and 10,000 page reads
const guest = new WasmConnection(file, undefined, undefined, 4096, 1_000_000n, 16n << 20n, 10_000n)

try {
  guest.execute_json('WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n')
} catch (error) {
  console.log(error) // resource limit exceeded (step budget exceeded: used 1000001, limit 1000000)
}
guest.free()
```

Work is counted in steps, not in seconds, so a limit means the same on a slow phone as on a fast server. The limits are for everything a connection does. Once one is reached, that connection refuses all further work, `export_bytes` too, and you open a new one.

Always set a memory limit in a web page. Without one, a single query can use up the 4 GB that WebAssembly may have.

## How it is checked

- **Against SQLite's own data:** 25 databases made by SQLite 3.54.1 are read back and compared with SQLite's answers, all 957,246 values of them.
- **With broken files:** 11,210 damaged databases from SQLite's test suite are opened and read. None may crash XDB or make it hang.
- **With its results:** tests compare what queries return with SQLite's answers, and `integrity_check` has to find nothing wrong after changes, crashes and rollbacks.

[CI](https://github.com/f2i-com/xdb.org/actions/workflows/ci.yml) runs the tests for every change. The files for the first two are not in this repository, so those tests are skipped without them.

## The crates

| Crate | What it is for |
| :-- | :-- |
| [`xdb-sqlite`](crates/xdb-sqlite) | The database: files, transactions, tables and indexes. **Start here.** |
| [`xdb-sql`](crates/xdb-sql) | Runs queries, wherever the rows are stored |
| [`xdb-parser`](crates/xdb-parser) | Turns SQL into a syntax tree |
| [`xdb-core`](crates/xdb-core) | Values, comparisons, limits, and access to files |
| [`xdb-vfs-fs`](crates/xdb-vfs-fs) | Files on disk, with Rust's standard library |
| [`xdb-wasm`](crates/xdb-wasm) | The WebAssembly build. The only one with a dependency, `wasm-bindgen` |

The website is in [`landing`](landing), and [RUST_PLAN.md](RUST_PLAN.md) describes the design.

## Build it yourself

You need Rust 1.92.0. For WebAssembly also the target `wasm32-unknown-unknown`, `wasm-bindgen-cli` 0.2.126 and `wasm-opt` from Binaryen.

```sh
cargo test --locked --workspace          # all tests
bash crates/xdb-wasm/build-wasm.sh       # the files of a release
```

## License

[Apache License 2.0](LICENSE). See also [NOTICE](NOTICE).

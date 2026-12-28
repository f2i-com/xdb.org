# xdb.org

The website at [xdb.org](https://xdb.org), in React: a playground that runs the released WebAssembly build of XDB, and a comparison
of XDB with SQLite that visitors run in their own browser. There is no server part, and nothing loads from another site.

```sh
npm ci
npm run dev            # local server
npm test               # both engines in Node.js: the map, the examples, the comparison
npm run build          # the finished site, in dist/
npm run test:browser   # the finished site in Chrome
```

`npm run test:browser` uses the Chrome on your computer. For other browsers, run `npx playwright-core install firefox webkit` once and
then `npm run test:browser -- firefox` or `-- webkit`. Add `--pictures some/folder` to keep pictures of both pages at five widths.

To publish the site, copy everything in `dist/` to the web root, including `.htaccess`, which holds the Apache settings. The build
writes `index.html` and `benchmarks/index.html` with their text already in them, so direct links work on a plain file server.

## The engines

`engine.json` names both, with the SHA-256 of every file that is used. `npm run engine` (part of `dev`, `test` and `build`) stops if one
differs, and the comparison checks the WebAssembly files again in the browser.

| Engine | Where it comes from |
| --- | --- |
| XDB | The WebAssembly files of a [GitHub release](https://github.com/f2i-com/xdb.org/releases), downloaded into `src/engine/` |
| SQLite | [`@sqlite.org/sqlite-wasm`](https://www.npmjs.com/package/@sqlite.org/sqlite-wasm), SQLite's own build, from npm |

`dist/licenses.txt` holds the notices for everything the site serves.

### A new release of XDB

1. Put the version and the three checksums from the release's `SHA256SUMS` into `engine.json`.
2. Run `npm test`, `npm run build` and `npm run test:browser`.
3. If XDB now matches a newer SQLite, update SQLite too.
4. Check that "What's missing?" in `src/Home.tsx` is still true.
5. Capture a run for the [release history](#release-history).

### A new SQLite

1. `npm install --save-exact --save-dev @sqlite.org/sqlite-wasm@<version>`. Choose the version XDB is compatible with.
2. Put the package's version, the library's version, and the checksums of `dist/index.mjs` and `dist/sqlite3.wasm` into `engine.json`.
3. Run `npm test`. SQLite builds the test databases, so their files can change. If the first test says so, and the second still finds the
   same data in both engines, put the new digests into `src/bench/fixtures.ts`. Results from before and after can't share a chart.

## How the comparison measures

**What is timed.** The time from just before the public call until the last row is a JavaScript value, inside a worker, by
`performance.now()`. For XDB that is `execute_json` and reading its JSON; for SQLite it is `exec` of its JavaScript interface, which
fetches each value with a call of its own. That is what an application waits for. It is not the time of the engine alone.

**What is not timed.** Building the test database, copying and opening it, messages between the page and its workers, checking results,
and drawing. Downloading, starting WebAssembly, opening the database and the first query have times of their own.

**One statement's life.** Both engines prepare and run on every call. XDB keeps the parsed form of SQL it has seen, by its text, so each
call ends in a different comment, the same for both. XDB has no public prepared statements, so there is no comparison of those.

**One round.** Each engine has its own worker, and only one works at a time. They take turns going first, and the order is recorded.
There are at least two warm-ups, and more until each engine has worked for 150 ms (300 ms in the full suite), because browsers improve
WebAssembly while it runs. Then come 7 measured pairs, or 11 in the full suite. Work that is too short for the browser's timer is
repeated within a sample, equally often for both. Pairs during which the tab was hidden are thrown away and measured again.

**Writes.** Every sample, warm-ups included, starts from a new copy of the untouched database whose schema has been read. A short write
is repeated on up to 80 such copies, together at most 100 MB. The timed part
is `BEGIN`, the work and `COMMIT`.

**Results.** The table shows medians and the range of the middle half. The ratio is SQLite's time divided by XDB's: 12 ms against 8 ms
for XDB is 1.50×, so XDB was 1.50× as fast. If the middle halves overlap, or the medians are within 10% of each other, it says "too close
to call". If a sample is shorter than ten steps of the timer, there is no ratio. A middle half wider than a quarter of the median is
marked as varying a lot. None of this is a test of statistical significance, and nothing adds different workloads up.

**Correctness first.** Before any timing, both engines run the workload once, and column names, rows, types and values must match. NULL,
text, blobs, reals and all 64-bit integers are compared exactly. Rows without an `ORDER BY` are compared as a multiset. Writes must also
change the expected number of rows, give the same answers to queries afterwards, and pass `PRAGMA integrity_check`. Every timed sample is
then checked against the first by a fingerprint. If anything differs, there is no ratio, and the first difference is shown.

**What isn't equal.** XDB always counts steps, memory and page reads. SQLite has nothing like it. Both get the same pragmas
(`foreign_keys`, `journal_mode`, `synchronous`, `temp_store`, `cache_size`), but XDB doesn't report the last two back. Both may use
512 MB.

**The data** comes from SQL that uses only row numbers and a seed, in `src/bench/fixtures.ts`: the marina of the playground, and a harbour
with 10,000 and 100,000 visits. A few boats make most of the visits, dates repeat, and some values are NULL. The workloads are in
`src/bench/workloads.ts`. To add one, give it an `ORDER BY` that settles every tie, or mark it as unordered. `npm test` checks all of them.

## The exported results

The JSON file has `"format": "xdb-benchmark"` and `"formatVersion": 1`. `src/bench/report.ts` defines it and reads it back.

| Field | Contents |
| --- | --- |
| `method` | Goes up when the way of measuring changes |
| `createdAt`, `settings`, `settingsAsked` | When it ran, the rounds asked for, and the pragmas both engines got |
| `environment` | The browser's name for itself, number of cores, memory if known, and the step of the timer |
| `engines` | Version, checksum, loading times, and the settings each engine reported |
| `fixtures` | Id, seed, SHA-256, rows and SQL of each test database |
| `results[]` | One for each workload, with its SQL and verifying queries |
| `results[].status` | `ok`, `mismatch`, `timeout`, `crash`, `error` or `stopped`; anything but `ok` has a `reason` and no `comparison` |
| `results[].samplesMs`, `order`, `repeat` | Every sample in ms, which engine went first, and how many runs are in one sample |
| `results[].checked` | Rows, changes, integrity, file size before and after, XDB's steps, and both plans |
| `results[].comparison` | Medians, quartiles, ratio and verdict. Worked out again from the samples when a file is read |

The CSV file has one line for each workload. Neither file ever holds anything from the playground.

## Release history

The chart at the bottom of the comparison is drawn from the files in `history/`, and only from those. It appears once two releases of XDB
have a full run by the same method, with the same SQLite, test databases, SQL and settings, on the same computer and in the same version of
the same browser. Runs that differ in any of these never share a chart.

To collect the first two, on a computer that is otherwise idle and plugged in:

```sh
npm run build
npm run capture -- --machine "Desk PC, Ryzen 9"   # this release, a few minutes
# Put the version and checksums of the other release into engine.json, then
npm run build
npm run capture -- --machine "Desk PC, Ryzen 9"
# Put engine.json back, then
npm run build
```

The text after `--machine` is published, so leave out anything private. A run is saved only if every workload finished with matching
results. Commit the new files in `history/` to publish them. When the browser has updated, capture the earlier release again as well.

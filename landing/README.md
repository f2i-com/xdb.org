# xdb.org

The website at [xdb.org](https://xdb.org): one React page with a playground. The playground is the released WebAssembly build of
XDB, running in a web worker. Its map shows every page of the open database file.

```sh
npm ci
npm run dev      # local server
npm test         # the map, the examples and the limits, checked against SQLite
npm run build    # the finished site, in dist/
```

`npm run build` also renders the page into `index.html`, so it can be read before any script has run. To publish the site, copy
everything in `dist/` to the web root, including `.htaccess`, which holds the Apache settings.

## A new release of XDB

1. Put the version and the three checksums from the release's `SHA256SUMS` into `engine.json`.
2. Run `npm test` and `npm run build`. Both download the engine and stop if a checksum differs.
3. Check that "What's missing?" and the speed answer in `src/App.tsx` are still true.

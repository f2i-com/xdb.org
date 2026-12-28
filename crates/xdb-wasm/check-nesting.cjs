// Checks that statements nested as deep as they may be fit the stack of a browser's worker.
// Chrome gives its workers 500 KB, and running out of it leaves the WebAssembly instance unusable:
//   node --stack-size=480 check-nesting.cjs path/to/nodejs/xdb_wasm.js
const assert = require('node:assert/strict');
const { WasmConnection } = require(require('node:path').resolve(process.argv[2]));

const upTo = (n) => `WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < ${n})`;
const table = (n) => `
  CREATE TABLE t (a INTEGER PRIMARY KEY, b, c UNIQUE);
  INSERT INTO t ${upTo(n)} SELECT i, 0, i FROM c;`;
const views = `
  CREATE TABLE u (x, y);
  INSERT INTO u VALUES (1, 2), (2, 3), (3, 4);
  CREATE VIEW v AS SELECT x, (SELECT count(*) FROM u q WHERE q.x <= u.x) n FROM u;`;
const query = `(SELECT sum(n + (SELECT count(*) FROM (SELECT x FROM v WHERE x IN
  (SELECT y FROM u WHERE y > (SELECT min(x) FROM v JOIN u USING (x))) GROUP BY x ORDER BY 1))) FROM v)`;

// A chain of `n` levels each: the statements that prepare it, and the one that starts it.
const chains = {
  'INSERT in a trigger': (n) => [
    `CREATE TABLE t (a);
     CREATE TRIGGER r AFTER INSERT ON t WHEN NEW.a < ${n} BEGIN INSERT INTO t VALUES (NEW.a + 1); END`,
    'INSERT INTO t VALUES (1)',
  ],
  'INSERT with a query in a trigger': (n) => [
    `${views} CREATE TABLE t (a, b);
     CREATE TRIGGER r AFTER INSERT ON t WHEN NEW.a < ${n}
     BEGIN INSERT INTO t VALUES (NEW.a + 1, ${query}); END`,
    'INSERT INTO t VALUES (1, 1)',
  ],
  'UPDATE in a trigger': (n) => [
    `${table(n)} CREATE TRIGGER r BEFORE UPDATE ON t WHEN NEW.a < ${n}
     BEGIN UPDATE t SET b = b + 1 WHERE a = NEW.a + 1; END`,
    'UPDATE t SET b = b + 1 WHERE a = 1',
  ],
  'DELETE in a trigger': (n) => [
    `${table(n)} CREATE TRIGGER r AFTER DELETE ON t BEGIN DELETE FROM t WHERE a = OLD.a + 1; END`,
    'DELETE FROM t WHERE a = 1',
  ],
  'UPDATE of a view in a trigger': (n) => [
    `${table(n)} CREATE VIEW w AS SELECT a, b FROM t;
     CREATE TRIGGER r INSTEAD OF UPDATE ON w WHEN NEW.a < ${n}
     BEGIN UPDATE w SET b = 1 WHERE a = NEW.a + 1; END`,
    'UPDATE w SET b = 1 WHERE a = 1',
  ],
  'upsert in a trigger': (n) => [
    `${views} ${table(n)} CREATE TRIGGER r BEFORE UPDATE ON t WHEN NEW.a < ${n}
     BEGIN INSERT INTO t VALUES (NEW.a + 1, 1, 1) ON CONFLICT (a) DO UPDATE SET b = ${query}; END`,
    'INSERT INTO t VALUES (1, 1, 1) ON CONFLICT (a) DO UPDATE SET b = b + 1',
  ],
  'REPLACE in a trigger': (n) => [
    `${table(n)} CREATE TRIGGER r AFTER DELETE ON t WHEN OLD.a < ${n}
     BEGIN INSERT OR REPLACE INTO t VALUES (OLD.a + 1, 1, -OLD.a); END`,
    'INSERT OR REPLACE INTO t VALUES (1, 1, 0)',
  ],
  'UPDATE OR REPLACE in a trigger': (n) => [
    `${table(n)} INSERT INTO t ${upTo(n)} SELECT i + 10000, 0, -i FROM c;
     CREATE TRIGGER r AFTER DELETE ON t WHEN OLD.a < ${n}
     BEGIN UPDATE OR REPLACE t SET c = OLD.a + 1 WHERE a = OLD.a + 10000; END`,
    'DELETE FROM t WHERE a = 1',
  ],
  'ON DELETE CASCADE': (n) => [
    `CREATE TABLE f (id INTEGER PRIMARY KEY, p REFERENCES f (id) ON DELETE CASCADE);
     INSERT INTO f ${upTo(n)} SELECT i, nullif(i - 1, 0) FROM c`,
    'DELETE FROM f WHERE id = 1',
  ],
  'ON UPDATE CASCADE': (n) => [
    `CREATE TABLE f (o INT, p INT REFERENCES f (k) ON UPDATE CASCADE,
       k INT AS (ifnull(p, o) + 1) STORED UNIQUE);
     INSERT INTO f (o, p) ${upTo(n)} SELECT 0, nullif(i - 1, 0) FROM c`,
    'UPDATE f SET o = -10000 WHERE rowid = 1',
  ],
};

/** Runs a chain on a connection of its own, and returns its error if it has one. */
function run(chain, levels) {
  const conn = new WasmConnection(undefined, undefined, undefined, 4096, 0n, 0n, 0n);
  const [prepare, start] = chain(levels);
  conn.execute_json(`PRAGMA recursive_triggers = ON; PRAGMA foreign_keys = ON; ${prepare}`);
  let error;
  try {
    conn.execute_json(start);
  } catch (e) {
    error = e;
  }
  // After an error in SQL, a connection goes on. After a stack overflow it does not.
  assert.equal(typeof (error ?? ''), 'string', `the stack overflowed: ${error}`);
  assert.deepEqual(JSON.parse(conn.execute_json('SELECT 1')).rows, [[1]]);
  conn.close();
  conn.free();
  return error;
}

for (const [name, chain] of Object.entries(chains)) {
  try {
    // Optimised code, which runs after a while, needs more stack.
    for (let i = 0; i < 40; i++) assert.equal(run(chain, 60), undefined);
    assert.equal(run(chain, 140), undefined);
    for (let i = 0; i < 4; i++) assert.match(run(chain, 900) ?? 'no error', /nested too deep/);
  } catch (e) {
    throw new Error(`${name}: ${e.message ?? e}`);
  }
}
console.log(`ok: ${Object.keys(chains).length} kinds of nested statements end before the stack does`);

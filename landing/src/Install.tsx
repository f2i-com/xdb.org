import { useState } from 'react'
import first from './generated/first.json'

const { version } = first
const releases = 'https://github.com/f2i-com/xdb.org/releases'

const samples = {
  Rust: [
    {
      name: 'Cargo.toml',
      code: `[dependencies]
xdb-sqlite = { git = "https://github.com/f2i-com/xdb.org", tag = "v${version}" }`,
    },
    {
      name: 'main.rs',
      code: `use xdb_sqlite::{ConnectionOptions, QueryParams, SqlValue, SqliteConnection};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = SqliteConnection::open_in_memory(ConnectionOptions::default())?;
    db.execute(
        "CREATE TABLE boats (id INTEGER PRIMARY KEY, name TEXT, length_m REAL);
         INSERT INTO boats (name, length_m)
         VALUES ('Kittiwake', 9.4), ('Osprey', 14.2);",
    )?;

    let long = db.execute_with_params(
        "SELECT name FROM boats WHERE length_m > ?",
        &QueryParams::positional(vec![SqlValue::Real(10.0)]),
    )?;
    println!("{} boat over 10 metres", long.rows.len());

    // An ordinary SQLite 3 file
    std::fs::write("marina.db", db.to_bytes())?;
    Ok(())
}`,
    },
  ],
  'Web page': [
    {
      name: 'app.js',
      code: `import init, { WasmConnection } from './xdb-${version}-wasm.js'

// Loads xdb-${version}-wasm.wasm from the same folder
await init()

const db = new WasmConnection(
  undefined, undefined, undefined, // or a .db file, its WAL and its journal
  4096,              // page size
  50_000_000n,       // most steps
  64n * 1024n ** 2n, // most memory: 64 MB
  200_000n,          // most page reads
)

db.execute_json(\`
  CREATE TABLE boats (id INTEGER PRIMARY KEY, name TEXT, length_m REAL);
  INSERT INTO boats (name, length_m)
  VALUES ('Kittiwake', 9.4), ('Osprey', 14.2);
\`)

const long = 'SELECT name FROM boats WHERE length_m > ?'
const { columns, rows } = JSON.parse(db.execute_json(long, JSON.stringify([10])))

// An ordinary SQLite 3 file, as a Uint8Array
const bytes = db.export_bytes()`,
    },
  ],
}

type Kind = keyof typeof samples

function Copy({ code, name }: { code: string; name: string }) {
  const [label, setLabel] = useState('Copy')
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(code)
      setLabel('Copied')
    } catch {
      setLabel('Select the text to copy it')
    }
    setTimeout(() => setLabel('Copy'), 2000)
  }
  return (
    <button type="button" className="quiet" onClick={copy} aria-label={`${label} ${name}`}>
      {label}
    </button>
  )
}

export function Install() {
  const [kind, setKind] = useState<Kind>('Rust')
  return (
    <>
      <div className="kinds" role="group" aria-label="Where you’ll use XDB">
        {(Object.keys(samples) as Kind[]).map((name) => (
          <button key={name} type="button" aria-pressed={name === kind} onClick={() => setKind(name)}>
            {name}
          </button>
        ))}
      </div>
      {kind === 'Web page' && (
        <p>
          Download <code>xdb-{version}-wasm.js</code> and <code>xdb-{version}-wasm.wasm</code> from the{' '}
          <a href={`${releases}/tag/v${version}`}>{version} release</a> and put them beside your script. Node.js, Deno and Bun work too.
        </p>
      )}
      {samples[kind].map(({ name, code }) => (
        <div className="sample" key={name}>
          <header>
            <h3>{name}</h3>
            <Copy code={code} name={name} />
          </header>
          <pre className="code" tabIndex={0}>
            {code}
          </pre>
        </div>
      ))}
    </>
  )
}

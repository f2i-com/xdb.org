import type { Database as Oo1Database, Sqlite3Static } from '@sqlite.org/sqlite-wasm'
import { mostRows, settings, tooManyRows, type Database, type EngineModule, type Param } from './engine.ts'
import { memoryLimit } from '../reply.ts'

const hex = (bytes: Uint8Array) => Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('')

class SqliteDatabase implements Database {
  #sqlite3: Sqlite3Static
  #db: Oo1Database

  constructor(sqlite3: Sqlite3Static, db: Oo1Database) {
    this.#sqlite3 = sqlite3
    this.#db = db
  }

  run(sql: string, params?: Param[]) {
    // Names are asked for because XDB's answer always holds them.
    const columnNames: string[] = []
    const rows = this.#db.exec({ sql, bind: params, rowMode: 'array', returnValue: 'resultRows', columnNames }) as unknown[][]
    if (rows.length > mostRows) throw tooManyRows()
    return rows
  }

  read(sql: string) {
    const { capi } = this.#sqlite3
    const statement = this.#db.prepare(sql)
    try {
      const columns = statement.columnCount ? statement.getColumnNames([]) : []
      const rows: string[][] = []
      while (statement.step()) {
        if (rows.length >= mostRows) throw tooManyRows()
        rows.push(
          columns.map((_, i) => {
            switch (capi.sqlite3_column_type(statement, i)) {
              case capi.SQLITE_NULL:
                return 'n'
              case capi.SQLITE_INTEGER:
                return `i${capi.sqlite3_column_int64(statement, i)}`
              case capi.SQLITE_FLOAT:
                return `r${capi.sqlite3_column_double(statement, i)}`
              case capi.SQLITE_BLOB:
                return `b${hex(statement.getBlob(i) ?? new Uint8Array())}`
              default:
                return `t${statement.getString(i)}`
            }
          }),
        )
      }
      return { columns, rows }
    } finally {
      statement.finalize()
    }
  }

  changes() {
    return this.#db.changes(true) as number
  }

  bytes() {
    return this.#sqlite3.capi.sqlite3_js_db_export(this.#db)
  }

  close() {
    this.#db.close()
  }
}

export const sqliteEngine = (sqlite3: Sqlite3Static): EngineModule => {
  const { capi, oo1, wasm } = sqlite3
  const connect = () => new oo1.DB(':memory:')
  return {
    id: 'sqlite',
    open(bytes) {
      const db = connect()
      try {
        const copy = wasm.allocFromTypedArray(bytes)
        db.checkRc(
          capi.sqlite3_deserialize(
            db,
            'main',
            copy,
            bytes.length,
            bytes.length,
            capi.SQLITE_DESERIALIZE_FREEONCLOSE | capi.SQLITE_DESERIALIZE_RESIZEABLE,
          ),
        )
        db.exec(`PRAGMA hard_heap_limit = ${memoryLimit}`)
        const opened = new SqliteDatabase(sqlite3, db)
        for (const [name, value] of Object.entries(settings)) opened.run(`PRAGMA ${name} = ${value}`)
        return opened
      } catch (error) {
        db.close()
        throw error
      }
    },
    build(sql, pageSize) {
      const db = connect()
      try {
        db.exec(`PRAGMA page_size = ${pageSize}`)
        db.exec(sql)
        return capi.sqlite3_js_db_export(db)
      } finally {
        db.close()
      }
    },
  }
}

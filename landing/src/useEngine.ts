import { useCallback, useEffect, useRef, useState } from 'react'
import type { Request, Response } from './engine.worker.ts'
import { examples, sampleName } from './marina.ts'
import type { LimitReply, Reply } from './session.ts'
import first from './generated/first.json'
import { lastStatement } from './tokens.ts'

export type Phase = 'loading' | 'ready' | 'running' | 'failed'

const firstReply = first.reply as unknown as Reply

export function useEngine() {
  const [sql, setSql] = useState(examples[0].sql)
  const [phase, setPhase] = useState<Phase>('loading')
  const [reply, setReply] = useState<Reply>(firstReply)
  const [isPlan, setIsPlan] = useState(false)
  const [notice, setNotice] = useState('')
  const [limit, setLimit] = useState<LimitReply>()
  const worker = useRef<Worker>(undefined)
  const bytes = useRef<Uint8Array>(undefined)
  const name = useRef(sampleName)

  const post = useCallback((request: Request) => {
    setPhase((now) => (now === 'loading' ? now : 'running'))
    worker.current?.postMessage(request)
  }, [])

  const start = useCallback(() => {
    worker.current?.terminate()
    const next = new Worker(new URL('./engine.worker.ts', import.meta.url), { type: 'module' })
    worker.current = next
    next.onmessage = ({ data }: MessageEvent<Response>) => {
      if (data.type === 'state') {
        bytes.current = data.bytes
        name.current = data.reply.name
        if (!data.quiet) setReply(data.reply)
        if (data.sql) setSql(data.sql)
        setPhase('ready')
      } else if (data.type === 'limit') {
        setLimit(data.reply)
        setPhase('ready')
      } else if (data.type === 'unopened') {
        setNotice(`That file didn’t open: ${data.error}. Choose a SQLite 3 database.`)
        setPhase('ready')
      } else if (data.loading) {
        setPhase('failed')
      } else {
        restart(`The engine stopped with an error (${data.error}). The database is as it was before that run.`)
      }
    }
    next.onerror = () => setPhase('failed')
    return next
  }, [])

  // A new engine with the database as it was after the last finished run.
  const restart = useCallback(
    (message: string) => {
      const next = start()
      setNotice(message)
      setPhase('running')
      next.postMessage(
        bytes.current
          ? ({ type: 'open', name: name.current, bytes: bytes.current, quiet: true } satisfies Request)
          : ({ type: 'sample' } satisfies Request),
      )
    },
    [start],
  )

  useEffect(() => {
    const next = start()
    next.postMessage({ type: 'sample' } satisfies Request)
    // Not as part of the sample, which would undo what was typed meanwhile.
    next.postMessage({ type: 'run', sql: examples[0].sql } satisfies Request)
    return () => next.terminate()
  }, [start])

  const run = useCallback(
    (sql: string) => {
      setNotice('')
      setIsPlan(false)
      post({ type: 'run', sql })
    },
    [post],
  )

  const explain = useCallback(
    (sql: string) => {
      setNotice('')
      setIsPlan(true)
      post({ type: 'run', sql: `EXPLAIN QUERY PLAN ${lastStatement(sql)}` })
    },
    [post],
  )

  const reset = useCallback(
    (sql?: string) => {
      setNotice('')
      setIsPlan(false)
      post({ type: 'sample', sql })
    },
    [post],
  )

  const open = useCallback(
    async (file: File) => {
      setNotice('')
      if (file.size > 64 * 1024 * 1024) {
        setNotice('That file is larger than 64 MB, which is the most this page opens.')
        return
      }
      const bytes = new Uint8Array(await file.arrayBuffer())
      setIsPlan(false)
      post({ type: 'open', name: file.name, bytes, sql: 'SELECT type, name, sql FROM sqlite_schema;' })
    },
    [post],
  )

  const stop = useCallback(() => restart('Stopped. The database is as it was before that run.'), [restart])

  const save = useCallback(() => {
    if (!bytes.current) return
    const url = URL.createObjectURL(new Blob([bytes.current as BlobPart], { type: 'application/vnd.sqlite3' }))
    const link = document.createElement('a')
    link.href = url
    link.download = name.current
    link.click()
    setTimeout(() => URL.revokeObjectURL(url), 10_000)
  }, [])

  const tryLimit = useCallback((steps: number) => post({ type: 'limit', steps }), [post])

  return { sql, setSql, phase, reply, isPlan, notice, limit, run, explain, reset, open, stop, save, tryLimit }
}

export type Engine = ReturnType<typeof useEngine>

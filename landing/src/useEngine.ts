import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react'
import type { Request, Response } from './engine.worker.ts'
import { examples, sampleName } from './marina.ts'
import type { LimitReply, Reply } from './reply.ts'
import first from './generated/first.json'
import { readLink } from './share.ts'
import { lastStatement } from './tokens.ts'

export type Phase = 'loading' | 'ready' | 'running' | 'failed'

const firstReply = first.reply as unknown as Reply
const largestFile = 64 * 1024 * 1024

/** The playground's own engine. It loads once `wanted` is true. */
export function useEngine(wanted: boolean) {
  const [sql, setSql] = useState(examples[0].sql)
  const [phase, setPhase] = useState<Phase>('loading')
  const [reply, setReply] = useState<Reply>(firstReply)
  const [isPlan, setIsPlan] = useState(false)
  const [notice, setNotice] = useState('')
  const [limit, setLimit] = useState<LimitReply>()
  /** Changed since it was opened or downloaded. */
  const [unsaved, setUnsaved] = useState(false)
  /** What would discard those changes, waiting for a yes. */
  const [asking, setAsking] = useState<{ go: () => void }>()
  const worker = useRef<Worker>(undefined)
  const bytes = useRef<Uint8Array>(undefined)
  const name = useRef(sampleName)
  /** Requests without an answer yet. */
  const waiting = useRef(0)

  const post = useCallback((request: Request) => {
    waiting.current++
    setPhase((now) => (now === 'loading' ? now : 'running'))
    worker.current?.postMessage(request)
  }, [])

  const start = useCallback(() => {
    worker.current?.terminate()
    const next = new Worker(new URL('./engine.worker.ts', import.meta.url), { type: 'module' })
    worker.current = next
    waiting.current = 0
    next.onmessage = ({ data }: MessageEvent<Response>) => {
      const after = --waiting.current > 0 ? 'running' : 'ready'
      if (data.type === 'state') {
        bytes.current = data.bytes
        name.current = data.reply.name
        if (!data.quiet) {
          setReply(data.reply)
          setIsPlan(Boolean(data.plan))
        }
        if (data.sql) setSql(data.sql)
        if (data.fresh) setUnsaved(false)
        else if (data.reply.touched.length || data.reply.removed) setUnsaved(true)
        setPhase(after)
      } else if (data.type === 'limit') {
        setLimit(data.reply)
        setPhase(after)
      } else if (data.type === 'unopened') {
        setNotice(`That file didn’t open: ${data.error}. Choose a SQLite 3 database.`)
        setPhase(after)
      } else if (data.loading) {
        setPhase('failed')
      } else {
        restart(`The engine stopped with an error (${data.error}). The database is as it was before that run.`)
      }
    }
    next.onerror = () => setPhase('failed')
  }, [])

  // A new engine with the database as it was after the last finished run.
  const restart = useCallback(
    (message: string) => {
      start()
      setNotice(message)
      setPhase('running')
      post(bytes.current ? { type: 'open', name: name.current, bytes: bytes.current, quiet: true } : { type: 'sample' })
    },
    [start, post],
  )

  // Puts the SQL of a shared link into the editor. It never runs by itself.
  const takeLink = useCallback(() => {
    const link = readLink(location.hash)
    if (!link) return false
    if ('problem' in link) setNotice(`The shared link can’t be used: ${link.problem}.`)
    else if (name.current !== sampleName)
      setNotice(`The shared link is for ${sampleName}, and ${name.current} is open. Go back to ${sampleName} and follow the link again.`)
    else {
      setSql(link.sql)
      setNotice('This SQL came from a link and hasn’t run. Read it first, then press Run.')
    }
    document.getElementById('playground')?.scrollIntoView()
    return !('problem' in link)
  }, [])

  useEffect(() => {
    if (!wanted) return
    start()
    post({ type: 'sample' })
    // Not as part of the sample, which would undo what was typed meanwhile.
    if (!takeLink()) post({ type: 'run', sql: examples[0].sql })
    window.addEventListener('hashchange', takeLink)
    return () => {
      window.removeEventListener('hashchange', takeLink)
      worker.current?.terminate()
    }
  }, [wanted, start, post, takeLink])

  const isSample = reply.name === sampleName
  // In place as soon as the page shows the change, so not a plain effect.
  useLayoutEffect(() => {
    if (!unsaved || isSample) return
    const ask = (event: BeforeUnloadEvent) => event.preventDefault()
    window.addEventListener('beforeunload', ask)
    return () => window.removeEventListener('beforeunload', ask)
  }, [unsaved, isSample])

  const run = useCallback(
    (sql: string) => {
      setNotice('')
      post({ type: 'run', sql })
    },
    [post],
  )

  const explain = useCallback(
    (sql: string) => {
      setNotice('')
      post({ type: 'run', sql: `EXPLAIN QUERY PLAN ${lastStatement(sql)}`, plan: true })
    },
    [post],
  )

  /** Does it now, or asks first if changes would be lost. */
  const replacing = (go: () => void) => {
    const now = () => {
      setAsking(undefined)
      setNotice('')
      go()
    }
    if (unsaved) setAsking({ go: now })
    else now()
  }

  /** Back to an untouched sample. */
  const reset = (sql?: string) => replacing(() => post({ type: 'sample', sql }))

  const open = async (file: File) => {
    if (file.size > largestFile) return setNotice('That file is larger than 64 MB, which is the most this page opens.')
    const bytes = new Uint8Array(await file.arrayBuffer())
    replacing(() => post({ type: 'open', name: file.name, bytes, sql: 'SELECT type, name, sql FROM sqlite_schema;' }))
  }

  const stop = useCallback(() => restart('Stopped. The database is as it was before that run.'), [restart])

  const save = useCallback(() => {
    if (!bytes.current) return
    download(new Blob([bytes.current as BlobPart], { type: 'application/vnd.sqlite3' }), name.current)
    setUnsaved(false)
  }, [])

  const tryLimit = useCallback((steps: number) => post({ type: 'limit', steps }), [post])

  return {
    sql, setSql, phase, reply, isPlan, isSample, notice, limit, unsaved, asking,
    keep: () => setAsking(undefined),
    run, explain, reset, open, stop, save, tryLimit,
  }
}

export function download(blob: Blob, name: string) {
  const url = URL.createObjectURL(blob)
  const link = document.createElement('a')
  link.href = url
  link.download = name
  link.click()
  setTimeout(() => URL.revokeObjectURL(url), 10_000)
}

export type Engine = ReturnType<typeof useEngine>

// Links that carry SQL for the sample database, and nothing else. The part of
// an address after # stays in the browser: it isn't sent to the server.
import { sampleId } from './marina.ts'

export const longest = 4000
const linkVersion = '1'

// Letters that are invisible or turn the direction of text around could make
// SQL look like something else than what runs.
const hidden = /[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u200b-\u200f\u202a-\u202e\u2060-\u206f\ufeff\ufffd]/

const problemWith = (sql: string): string | null => {
  if (!sql.trim()) return 'there is no SQL in it'
  if (sql.length > longest) return `the SQL is longer than ${longest.toLocaleString('en-AU')} characters`
  if (hidden.test(sql)) return 'the SQL has invisible characters in it'
  return null
}

export type Link = { url: string } | { problem: string }

export function makeLink(sql: string, origin: string): Link {
  const text = sql.replace(/\r\n?/g, '\n')
  const problem = problemWith(text)
  if (problem) return { problem }
  return { url: `${origin}/#share=${linkVersion}&db=${sampleId}&sql=${encodeURIComponent(text)}` }
}

/** Null if the fragment isn't a shared link at all. */
export function readLink(fragment: string): { sql: string } | { problem: string } | null {
  if (!/^#share=/.test(fragment)) return null
  if (fragment.length > longest * 12) return { problem: 'it is too long' }
  const params = new URLSearchParams(fragment.slice(1).replaceAll('+', '%2B'))
  if (params.get('share') !== linkVersion) return { problem: 'it was made for another version of this page' }
  if (params.get('db') !== sampleId) return { problem: 'it is for a sample database this page doesn’t have' }
  const sql = params.get('sql') ?? ''
  const problem = problemWith(sql)
  return problem ? { problem } : { sql }
}

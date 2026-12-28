export type TokenKind = 'word' | 'key' | 'text' | 'number' | 'note' | 'mark' | 'space'
export type Token = [kind: TokenKind, text: string]

const keywords = new Set(
  `ABORT ACTION ADD AFTER ALL ALTER ANALYZE AND AS ASC AUTOINCREMENT BEFORE BEGIN BETWEEN BY CASCADE CASE CAST CHECK COLLATE
  COLUMN COMMIT CONFLICT CONSTRAINT CREATE CROSS CURRENT DEFAULT DEFERRABLE DEFERRED DELETE DESC DISTINCT DO DROP EACH ELSE END
  ESCAPE EXCEPT EXCLUDE EXISTS EXPLAIN FAIL FILTER FIRST FOLLOWING FOR FOREIGN FROM FULL GENERATED GLOB GROUP GROUPS HAVING IF
  IGNORE ILIKE IMMEDIATE IN INDEX INNER INSERT INSTEAD INTERSECT INTO IS ISNULL JOIN KEY LAST LEFT LIKE LIMIT MATERIALIZED
  NATURAL NOT NOTHING NOTNULL NULL NULLS OF OFFSET ON OR ORDER OUTER OVER PARTITION PLAN PRAGMA PRECEDING PRIMARY QUERY RAISE
  RANGE RECURSIVE REFERENCES REINDEX RELEASE RENAME REPLACE RETURNING RIGHT ROLLBACK ROW ROWS SAVEPOINT SELECT SET STRICT TABLE
  THEN TIES TO TRANSACTION TRIGGER UNBOUNDED UNION UNIQUE UPDATE USING VACUUM VALUES VIEW VIRTUAL WHEN WHERE WINDOW WITH WITHOUT`
    .split(/\s+/),
)

const pattern =
  /(--[^\n]*|\/\*[\s\S]*?(?:\*\/|$))|([xX]?'(?:[^']|'')*(?:'|$))|("(?:[^"]|"")*(?:"|$)|`[^`]*(?:`|$)|\[[^\]\n]*\]|[\p{L}_][\p{L}\p{N}_$]*)|(\d[\w.]*|\.\d\w*)|(\s+)|([\s\S])/gu

export function tokens(sql: string): Token[] {
  const out: Token[] = []
  for (const [all, note, text, word, number, space] of sql.matchAll(pattern)) {
    if (note) out.push(['note', all])
    else if (text) out.push(['text', all])
    else if (word) out.push([keywords.has(all.toUpperCase()) ? 'key' : 'word', all])
    else if (number) out.push(['number', all])
    else out.push([space ? 'space' : 'mark', all])
  }
  return out
}

/** The last statement of a script, without its semicolon. */
export function lastStatement(sql: string): string {
  const parts = ['']
  let filled = false
  for (const [kind, text] of tokens(sql)) {
    if (kind === 'mark' && text === ';') {
      if (filled) parts.push('')
      filled = false
    } else {
      if (kind !== 'space' && kind !== 'note') filled = true
      if (kind !== 'note') parts[parts.length - 1] += text
    }
  }
  if (!filled && parts.length > 1) parts.pop()
  return parts.at(-1)!.trim()
}

export const quoteName = (name: string) =>
  /^[a-z_][a-z0-9_]*$/i.test(name) && !keywords.has(name.toUpperCase()) ? name : `"${name.replaceAll('"', '""')}"`

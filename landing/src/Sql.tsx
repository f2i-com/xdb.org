import { tokens } from './tokens.ts'

export function Sql({ code }: { code: string }) {
  return tokens(code).map(([kind, text], i) =>
    kind === 'word' || kind === 'space' || kind === 'mark' ? text : <span key={i} className={`t-${kind}`}>{text}</span>,
  )
}

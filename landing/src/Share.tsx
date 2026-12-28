import { useState } from 'react'
import { sampleName } from './marina.ts'
import { makeLink } from './share.ts'

/** Shows exactly what a link holds before it is copied. */
export function Share({ sql, isSample, onClose }: { sql: string; isSample: boolean; onClose: () => void }) {
  const [copied, setCopied] = useState<'no' | 'yes' | 'failed'>('no')
  const link = makeLink(sql, location.origin)

  const copy = async (url: string) => {
    try {
      await navigator.clipboard.writeText(url)
      setCopied('yes')
    } catch {
      setCopied('failed')
    }
  }

  return (
    <div className="share" role="group" aria-label="Copy a link to this SQL">
      {'problem' in link ? (
        <p>This can’t be put into a link: {link.problem}.</p>
      ) : (
        <>
          <p>
            The link holds this SQL and the name of the sample database, {sampleName}. It holds no rows and no file.
            {!isSample && ' Whoever opens it gets the sample, not your file.'}
          </p>
          <p className="notice">Is there anything private in the SQL, such as a name or a number? Anyone with the link can read it.</p>
          <pre tabIndex={0} aria-label="SQL in the link">
            {sql}
          </pre>
          <label>
            Link
            <input readOnly value={link.url} onFocus={(event) => event.target.select()} />
          </label>
        </>
      )}
      <div className="controls">
        {'url' in link && (
          <button type="button" className="quiet" onClick={() => copy(link.url)}>
            Copy link
          </button>
        )}
        <button type="button" className="quiet" onClick={onClose}>
          Close
        </button>
        <span role="status">
          {copied === 'yes' && 'Copied.'}
          {copied === 'failed' && 'This browser didn’t allow copying. Select the link and copy it.'}
        </span>
      </div>
    </div>
  )
}

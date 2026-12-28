import { useState } from 'react'
import { count, time } from './format.ts'
import { endless } from './endless.ts'
import { Sql } from './Sql.tsx'
import type { Engine } from './useEngine.ts'

const choices = [100_000, 1_000_000, 5_000_000]

export function LimitDemo({ engine }: { engine: Engine }) {
  const [steps, setSteps] = useState(choices[1])
  const { limit, phase } = engine
  return (
    <div className="limit-demo">
      <pre className="code" tabIndex={0}>
        <Sql code={endless} />
      </pre>
      <fieldset>
        <legend>Stop it after</legend>
        {choices.map((choice) => (
          <label key={choice}>
            <input type="radio" name="steps" id={`steps-${choice}`} checked={steps === choice} onChange={() => setSteps(choice)} />
            <span>{count(choice)} steps</span>
          </label>
        ))}
      </fieldset>
      <button type="button" className="button" disabled={phase !== 'ready'} onClick={() => engine.tryLimit(steps)}>
        Run the endless query
      </button>
      <p className="limit-result" aria-live="polite">
        {limit
          ? `Stopped at ${count(limit.steps)} steps, after ${time(limit.ms)}. Run it again: the time varies, the step doesn’t.`
          : 'This query counts upwards and never reaches an end.'}
      </p>
    </div>
  )
}

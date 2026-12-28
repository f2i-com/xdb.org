import { planTree, type PlanStep } from './plan.ts'
import type { Cell } from './reply.ts'

const text = (cell: Cell | undefined) => (cell == null ? '' : typeof cell === 'string' ? cell : 'n' in cell ? cell.n : cell.hex)

function Step({ step }: { step: PlanStep }) {
  const line = (
    <>
      <code>{step.detail}</code>
      {step.meaning && <span>{step.meaning}</span>}
    </>
  )
  if (!step.steps.length) return <li className="step">{line}</li>
  return (
    <li>
      <details open>
        <summary className="step">{line}</summary>
        <Steps steps={step.steps} />
      </details>
    </li>
  )
}

const Steps = ({ steps }: { steps: PlanStep[] }) => (
  <ul>
    {steps.map((step) => (
      <Step key={step.id} step={step} />
    ))}
  </ul>
)

/** The answer to EXPLAIN QUERY PLAN, whose columns are id, parent, notused and detail. */
export function Plan({ rows }: { rows: Cell[][] }) {
  const steps = planTree(rows.map(([id, parent, , detail]) => ({ id: Number(text(id)), parent: Number(text(parent)), detail: text(detail) })))
  return (
    <div className="plan">
      {steps ? <Steps steps={steps} /> : <p>The steps of this plan don’t form a tree, so they are shown as the engine gave them.</p>}
      <details open={!steps}>
        <summary>The engine’s own output</summary>
        <pre>
          {['id  parent  detail', ...rows.map(([id, parent, , detail]) => `${text(id).padEnd(2)}  ${text(parent).padEnd(6)}  ${text(detail)}`)].join('\n')}
        </pre>
      </details>
    </div>
  )
}

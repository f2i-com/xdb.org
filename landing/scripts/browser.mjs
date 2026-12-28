// Starts a browser for the tests and captures. Chrome is taken from the
// computer. The others come from `npx playwright-core install firefox webkit`.
import { chromium, firefox, webkit } from 'playwright-core'

export function startBrowser(name = 'chrome', options = {}) {
  if (name === 'chrome' || name === 'msedge') return chromium.launch({ channel: name, ...options })
  const kind = { chromium, firefox, webkit }[name]
  if (!kind) throw new Error(`Unknown browser: ${name}. Use chrome, msedge, chromium, firefox or webkit.`)
  return kind.launch(options)
}

import { renderToString } from 'react-dom/server'
import { App } from './App.tsx'
import Benchmarks from './bench/Benchmarks.tsx'
import { pages, type Page } from './pages.ts'

export { pages }
export const render = (page: Page) => renderToString(<App page={page} Benchmarks={Benchmarks} />)

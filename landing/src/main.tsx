import { lazy } from 'react'
import { hydrateRoot } from 'react-dom/client'
import '@fontsource-variable/geologica/shrp.css'
import '@fontsource-variable/red-hat-mono/wght.css'
import './styles.css'
import './bench/benchmarks.css'
import { App } from './App.tsx'
import { pageOf } from './pages.ts'

// The comparison is a file of its own, loaded by those who go there.
const load = () => import('./bench/Benchmarks.tsx')
const page = pageOf(location.pathname)
const Benchmarks = page === '/benchmarks/' ? (await load()).default : lazy(load)

hydrateRoot(document.getElementById('app')!, <App page={page} Benchmarks={Benchmarks} />)

import { hydrateRoot } from 'react-dom/client'
import '@fontsource-variable/geologica/shrp.css'
import '@fontsource-variable/red-hat-mono/wght.css'
import './styles.css'
import { App } from './App.tsx'

hydrateRoot(document.getElementById('app')!, <App />)

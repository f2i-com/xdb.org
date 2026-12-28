import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { pageOf, pages, type Page } from './pages.ts'

// The server renders nothing that depends on this.
const useBrowserLayoutEffect = typeof document === 'undefined' ? useEffect : useLayoutEffect

/**
 * The page to show. Links between the pages change the address without loading
 * it again, so a database that is open in the playground stays open.
 */
export function useRoute(initial: Page): Page {
  const [page, setPage] = useState(initial)
  const followed = useRef(false)

  useEffect(() => {
    const go = () => setPage(pageOf(location.pathname))
    const click = (event: MouseEvent) => {
      if (event.defaultPrevented || event.button || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return
      const link = (event.target as Element).closest?.('a')
      if (!link || link.target || link.hasAttribute('download') || link.origin !== location.origin) return
      if (!(link.pathname in pages) || pageOf(link.pathname) === pageOf(location.pathname)) return
      event.preventDefault()
      followed.current = true
      history.pushState(null, '', link.href)
      go()
      // pushState changes the fragment without saying so.
      if (link.hash) window.dispatchEvent(new HashChangeEvent('hashchange'))
    }
    document.addEventListener('click', click)
    window.addEventListener('popstate', go)
    return () => {
      document.removeEventListener('click', click)
      window.removeEventListener('popstate', go)
    }
  }, [])

  useBrowserLayoutEffect(() => {
    document.title = pages[page].title
    // Back and Forward put the page where it was; a link starts at the top.
    if (!followed.current) return
    followed.current = false
    const target = /^#[a-z-]+$/.test(location.hash) ? document.querySelector(location.hash) : null
    if (target) target.scrollIntoView({ behavior: 'instant' })
    else {
      window.scrollTo({ top: 0, behavior: 'instant' })
      document.getElementById('main')?.focus({ preventScroll: true })
    }
  }, [page])

  return page
}

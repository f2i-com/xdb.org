const escape = (text) => text.replaceAll('&', '&amp;').replaceAll('"', '&quot;').replaceAll('<', '&lt;')

/** Puts one finished page and what its head says into the built HTML file. */
export function fillPage(html, path, { title, description }, body, font) {
  if (/\sstyle="/.test(body)) throw new Error('The Content-Security-Policy blocks style attributes in the page.')
  let page = html
  const put = (pattern, text) => {
    if (page.split(pattern).length !== 2) throw new Error(`dist/index.html is not as expected: ${pattern}`)
    page = page.replace(pattern, () => text)
  }
  put(/<title>[^<]*<\/title>/, `<title>${escape(title)}</title>\n    <link rel="preload" href="/assets/${font}" as="font" type="font/woff2" crossorigin />`)
  put(/<meta name="description" [^>]*>/, `<meta name="description" content="${escape(description)}" />`)
  put(/<link rel="canonical" [^>]*>/, `<link rel="canonical" href="https://xdb.org${path}" />`)
  put(/<meta property="og:url" [^>]*>/, `<meta property="og:url" content="https://xdb.org${path}" />`)
  if (path !== '/') {
    put(/<meta property="og:title" [^>]*>/, `<meta property="og:title" content="${escape(title)}" />`)
    put(/<meta property="og:description" [^>]*>/, `<meta property="og:description" content="${escape(description)}" />`)
  }
  // Last, because charts in the page have titles too.
  put('<!--app-->', body)
  return page
}

;(function () {
  try {
    var mode = localStorage.getItem('rd:console_theme') || 'system'
    var dark =
      mode === 'dark' ||
      (mode === 'system' && window.matchMedia && window.matchMedia('(prefers-color-scheme: dark)').matches)
    document.documentElement.setAttribute('theme-mode', dark ? 'dark' : 'light')
  } catch (e) {}
})()

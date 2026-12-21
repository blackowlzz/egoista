// Injected before the page runs. Recreates what Electron's preload gave the interface:
//  - window.yolren (DesktopBridge, see packages/host-contracts), backed by Tauri commands
//  - the host MessagePort: a MessageChannel whose far end is forwarded to the Rust host.
// Uint8Array does not survive JSON, so it is tagged {$u8: base64} on the way out and back.
(() => {
  if (window.yolren) return
  // The classic preload's `window.harness`: the engine reads `isDesktop` to turn the server
  // connection on. Every other member is optional in the UI and is simply absent here.
  window.harness = { isDesktop: true }
  const T = window.__TAURI__
  const invoke = (cmd, args) => T.core.invoke(cmd, args)
  const b64 = (u8) => { let s = ''; for (let i = 0; i < u8.length; i += 0x8000) s += String.fromCharCode(...u8.subarray(i, i + 0x8000)); return btoa(s) }
  const enc = (v) => v instanceof Uint8Array ? { $u8: b64(v) }
    : Array.isArray(v) ? v.map(enc)
    : v && typeof v === 'object' && Object.getPrototypeOf(v) === Object.prototype ? Object.fromEntries(Object.entries(v).map(([k, x]) => [k, enc(x)])) : v
  const dec = (v) => v && typeof v === 'object'
    ? ('$u8' in v && Object.keys(v).length === 1 ? Uint8Array.from(atob(v.$u8), (c) => c.charCodeAt(0))
      : Array.isArray(v) ? v.map(dec) : Object.fromEntries(Object.entries(v).map(([k, x]) => [k, dec(x)])))
    : v
  const listeners = { full: new Set(), max: new Set(), note: new Set() }
  let maximized = false
  let zoom = 1
  T.event.listen('shell://fullscreen', (e) => listeners.full.forEach((l) => l(e.payload === true)))
  T.event.listen('shell://maximized', (e) => { maximized = e.payload === true; listeners.max.forEach((l) => l(maximized)) })
  T.event.listen('shell://notification-click', (e) => listeners.note.forEach((l) => l(String(e.payload))))
  const platform = navigator.userAgent.includes('Mac') ? 'darwin' : navigator.userAgent.includes('Windows') ? 'win32' : 'linux'
  window.yolren = {
    platform,
    material: 'none',
    connect() {
      const { port1, port2 } = new MessageChannel()
      port2.onmessage = (m) => invoke('host_post', { message: enc(m.data) })
      const ch = new T.core.Channel()
      ch.onmessage = (msg) => port2.postMessage(dec(msg))
      invoke('host_connect', { onMessage: ch }).then(() => window.postMessage('yolren:host-port', '*', [port1]))
    },
    openFolder: () => invoke('open_folder'),
    onFullScreen: (l) => { listeners.full.add(l) },
    trash: (p) => invoke('trash', { path: p }),
    reveal: (p) => { invoke('reveal', { path: p }) },
    // Tauri hands the page no file paths from a File object; drops are resolved by `shell://drop`.
    pathForFile: (f) => f.__path ?? '',
    popOut: () => { invoke('pop_out') },
    setPinned: (pinned) => { invoke('set_pinned', { pinned: pinned === true }) },
    notify: (note) => { invoke('notify', { note }) },
    onNotificationClick: (l) => { listeners.note.add(l) },
    theme: (source) => invoke('set_theme', { source }),
    frame: {
      minimize: () => { invoke('frame_minimize') },
      toggleMaximize: () => { invoke('frame_toggle_maximize') },
      close: () => { invoke('frame_close') },
      onMaximized: (l) => { listeners.max.add(l); l(maximized); return () => listeners.max.delete(l) },
    },
    zoom: {
      get: () => zoom,
      set: (f) => { if (Number.isFinite(f) && f >= 0.25 && f <= 5) { zoom = f; invoke('set_zoom', { factor: f }) } },
    },
  }
  // A window with no frame: WebKitGTK ignores `-webkit-app-region`, so moving and resizing are
  // done here. The drag zone is the top bar (`--nd-head-h`) wherever nothing clickable is; the
  // edges and corners are thin invisible handles.
  const win = () => window.__TAURI__.window.getCurrentWindow()
  const CLICKABLE = 'button, a, input, textarea, select, [role="tab"], [role="button"], [role="menuitem"], [contenteditable], dialog, .yl-ptab, .nd-top button'
  const headHeight = () => {
    const root = document.querySelector('.nd') || document.documentElement
    const value = parseFloat(getComputedStyle(root).getPropertyValue('--nd-head-h'))
    return Number.isFinite(value) && value > 0 ? value : 44
  }
  const inTopBar = (e) => e.clientY <= headHeight() && !(e.target instanceof Element && e.target.closest(CLICKABLE))
  window.addEventListener('mousedown', (e) => {
    if (e.button !== 0 || !inTopBar(e)) return
    if (e.detail === 2) invoke('frame_toggle_maximize')
    else win().startDragging()
  }, true)

  const EDGE = 5
  const handles = [
    ['North', 'ns-resize', { top: 0, left: EDGE, right: EDGE, height: EDGE }],
    ['South', 'ns-resize', { bottom: 0, left: EDGE, right: EDGE, height: EDGE }],
    ['West', 'ew-resize', { left: 0, top: EDGE, bottom: EDGE, width: EDGE }],
    ['East', 'ew-resize', { right: 0, top: EDGE, bottom: EDGE, width: EDGE }],
    ['NorthWest', 'nwse-resize', { top: 0, left: 0, width: EDGE, height: EDGE }],
    ['NorthEast', 'nesw-resize', { top: 0, right: 0, width: EDGE, height: EDGE }],
    ['SouthWest', 'nesw-resize', { bottom: 0, left: 0, width: EDGE, height: EDGE }],
    ['SouthEast', 'nwse-resize', { bottom: 0, right: 0, width: EDGE, height: EDGE }],
  ]
  const mount = () => {
    for (const [direction, cursor, place] of handles) {
      const el = document.createElement('div')
      Object.assign(el.style, { position: 'fixed', zIndex: '2147483647', cursor, ...Object.fromEntries(Object.entries(place).map(([k, v]) => [k, typeof v === 'number' ? v + 'px' : v])) })
      el.addEventListener('mousedown', (e) => {
        if (e.button !== 0 || maximized) return
        e.preventDefault()
        win().startResizeDragging(direction)
      })
      document.documentElement.appendChild(el)
    }
  }
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', mount)
  else mount()
})()

// Injected before the page runs. Recreates what Electron's preload gave the interface:
//  - window.yolren (DesktopBridge, see packages/host-contracts), backed by Tauri commands
//  - window.harness: the few members of the classic preload this shell has; the interface treats
//    every other one as absent (apps/ui/src/shell.ts, engine/lib/server-bridge.ts)
//  - the host MessagePort: a MessageChannel whose far end is forwarded to the Rust host.
// Uint8Array does not survive JSON, so it is tagged {$u8: base64} on the way out and back.
// `windows.rs` wraps this file in a function of (SERVER_TOKEN, LITE).
;(() => {
  if (window.yolren) return
  if (LITE) document.documentElement.setAttribute('data-eg-lite', '')
  const T = window.__TAURI__
  const invoke = (cmd, args, options) => T.core.invoke(cmd, args, options)
  const win = () => T.window.getCurrentWindow()
  // This window's events only: the side chat has a window of its own.
  const hear = (event, listener) => {
    void T.webviewWindow.getCurrentWebviewWindow().listen(event, (e) => listener(e.payload))
  }
  const b64 = (u8) => {
    let s = ''
    for (let i = 0; i < u8.length; i += 0x8000)
      s += String.fromCharCode(...u8.subarray(i, i + 0x8000))
    return btoa(s)
  }
  const isPlain = (v) => Object.getPrototypeOf(v) === Object.prototype
  const each = (v, f) => Object.fromEntries(Object.entries(v).map(([k, x]) => [k, f(x)]))
  const enc = (v) => {
    if (v instanceof Uint8Array) return { $u8: b64(v) }
    if (Array.isArray(v)) return v.map(enc)
    return v && typeof v === 'object' && isPlain(v) ? each(v, enc) : v
  }
  const dec = (v) => {
    if (!v || typeof v !== 'object') return v
    if (Array.isArray(v)) return v.map(dec)
    if ('$u8' in v && Object.keys(v).length === 1)
      return Uint8Array.from(atob(v.$u8), (c) => c.charCodeAt(0))
    return each(v, dec)
  }

  const listeners = { full: new Set(), max: new Set(), note: new Set() }
  let maximized = false
  let zoom = 1
  const setMaximized = (now) => {
    maximized = now
    for (const el of edges) el.style.display = now ? 'none' : ''
    listeners.max.forEach((l) => l(now))
  }
  const edges = []
  hear('shell://fullscreen', (full) => listeners.full.forEach((l) => l(full === true)))
  hear('shell://maximized', (now) => setMaximized(now === true))
  hear('shell://notification-click', (tag) => listeners.note.forEach((l) => l(String(tag))))
  // The shell only tells changes, and the window may have started out maximised.
  void win()
    .isMaximized()
    .then((now) => now !== maximized && setMaximized(now))

  // Where the files of the drag over the window are on disk (windows.rs), and those of files
  // already dropped: a File says only its name.
  let dragged = []
  const paths = new WeakMap()
  const baseName = (path) => path.split(/[\\/]/).pop()
  hear('shell://dragged', (found) => (dragged = Array.isArray(found) ? found : []))
  window.addEventListener(
    'drop',
    (e) => {
      for (const file of e.dataTransfer?.files ?? []) {
        const path = dragged.find((one) => baseName(one) === file.name)
        if (path) paths.set(file, path)
      }
      dragged = []
    },
    true,
  )
  const pathForFile = (file) => paths.get(file) ?? ''

  // Messages go one batch at a time: two calls under way at once may arrive in either order,
  // which would swap letters typed into a terminal. What is posted meanwhile makes the next batch.
  const batches = () => {
    let waiting = []
    let sending = false
    const send = async () => {
      sending = true
      while (waiting.length > 0) {
        const messages = waiting
        waiting = []
        try {
          await invoke('host_post', { messages })
        } catch (error) {
          console.error('[host]', error)
        }
      }
      sending = false
    }
    return (message) => {
      waiting.push(message)
      if (!sending) void send()
    }
  }

  // The engine reads `isDesktop` to turn the server connection on. Without a token (a dev build
  // using a server that already runs) it connects to whichever server answers.
  window.harness = {
    isDesktop: true,
    droppedFolderPaths: (files) =>
      invoke('dropped_folders', { paths: files.map(pathForFile).filter(Boolean) }),
    ...(SERVER_TOKEN && {
      ownServerToken: SERVER_TOKEN,
      ownServerListening: () => invoke('server_listening'),
      ownServerFailure: () => invoke('server_failure'),
      onOwnServerFailure: (l) => {
        const stop = T.webviewWindow
          .getCurrentWebviewWindow()
          .listen('shell://server-failure', (e) => l(e.payload ?? null))
        return () => void stop.then((off) => off())
      },
      retryOwnServer: () => invoke('server_retry'),
    }),
  }

  const agent = navigator.userAgent
  window.yolren = {
    platform: agent.includes('Mac') ? 'darwin' : agent.includes('Windows') ? 'win32' : 'linux',
    material: 'none',
    connect() {
      const { port1, port2 } = new MessageChannel()
      const post = batches()
      port2.onmessage = (m) => post(enc(m.data))
      const ch = new T.core.Channel()
      ch.onmessage = (msg) => port2.postMessage(dec(msg))
      invoke('host_connect', { onMessage: ch }).then(() =>
        window.postMessage('yolren:host-port', '*', [port1]),
      )
    },
    openFolder: () => invoke('open_folder'),
    onFullScreen: (l) => void listeners.full.add(l),
    trash: (path) => invoke('trash', { path }),
    reveal: (path) => void invoke('reveal', { path }),
    pathForFile,
    keepFile: async (file) =>
      invoke('keep_file', new Uint8Array(await file.arrayBuffer()), {
        headers: { 'x-file-name': encodeURIComponent(file.name) },
      }),
    popOut: () => void invoke('pop_out'),
    setPinned: (pinned) => void invoke('set_pinned', { pinned: pinned === true }),
    notify: (note) => void invoke('notify', { note }),
    onNotificationClick: (l) => void listeners.note.add(l),
    theme: (source) => invoke('set_theme', { source }),
    frame: {
      minimize: () => void invoke('frame_minimize'),
      toggleMaximize: () => void invoke('frame_toggle_maximize'),
      close: () => void invoke('frame_close'),
      onMaximized: (l) => {
        listeners.max.add(l)
        l(maximized)
        return () => listeners.max.delete(l)
      },
    },
    zoom: {
      get: () => zoom,
      set: (f) => {
        if (!Number.isFinite(f) || f < 0.25 || f > 5) return
        zoom = f
        void invoke('set_zoom', { factor: f })
      },
    },
  }
  // A webview only lets a script close a window that a script opened.
  window.close = () => void invoke('frame_close')

  // A window with no frame: WebKitGTK ignores `-webkit-app-region`, so moving and resizing are
  // done here. The drag zone is the top bar (`--nd-head-h`) wherever nothing clickable is; the
  // edges and corners are thin invisible handles.
  const CLICKABLE =
    'button, a, input, textarea, select, [role="tab"], [role="button"], [role="menuitem"], [contenteditable], dialog, .yl-ptab, .nd-top button, [data-shell-edge]'
  const headHeight = () => {
    const root = document.querySelector('.nd') || document.documentElement
    const value = parseFloat(getComputedStyle(root).getPropertyValue('--nd-head-h'))
    return Number.isFinite(value) && value > 0 ? value : 44
  }
  const inTopBar = (e) =>
    e.clientY <= headHeight() && !(e.target instanceof Element && e.target.closest(CLICKABLE))
  window.addEventListener(
    'mousedown',
    (e) => {
      if (e.button !== 0 || !inTopBar(e)) return
      if (e.detail === 2) invoke('frame_toggle_maximize')
      else win().startDragging()
    },
    true,
  )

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
      el.dataset.shellEdge = direction
      el.style.display = maximized ? 'none' : ''
      Object.assign(el.style, {
        position: 'fixed',
        zIndex: '2147483647',
        cursor,
        ...Object.fromEntries(
          Object.entries(place).map(([k, v]) => [k, typeof v === 'number' ? v + 'px' : v]),
        ),
      })
      el.addEventListener('mousedown', (e) => {
        if (e.button !== 0) return
        e.preventDefault()
        win().startResizeDragging(direction)
      })
      edges.push(el)
      document.documentElement.appendChild(el)
    }
  }
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', mount)
  else mount()
})()

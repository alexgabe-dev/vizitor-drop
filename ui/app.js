'use strict'

const { invoke } = window.__TAURI__.core
const { listen } = window.__TAURI__.event
const webview = window.__TAURI__.webview.getCurrentWebview()

const $ = (id) => document.getElementById(id)
const zone = $('zone')
const rowsEl = $('rows')

const ui = { auth: { signedIn: false, pending: false, error: null }, items: [], busy: false, dragging: null }
const rows = new Map() // id -> element

// ---- A real spring as a CSS linear() easing (with a plain curve where linear() is missing) ---
function spring(stiffness, damping) {
  const dt = 1 / 240
  let x = 0, v = 0, t = 0
  const points = []
  while (t < 1.6) {
    v += (-stiffness * (x - 1) - damping * v) * dt
    x += v * dt
    t += dt
    points.push(x)
    if (t > 0.12 && Math.abs(x - 1) < 0.0008 && Math.abs(v) < 0.02) break
  }
  if (!CSS.supports('transition-timing-function', 'linear(0, 1)')) return 'cubic-bezier(.3, 1.35, .45, 1)'
  const step = Math.max(1, Math.floor(points.length / 56))
  const stops = ['0']
  for (let i = step; i < points.length - 1; i += step) stops.push(points[i].toFixed(4))
  stops.push('1')
  return `linear(${stops.join(', ')})`
}
document.documentElement.style.setProperty('--spring', spring(260, 20))

// ---- Zone --------------------------------------------------------------------------------
function renderZone() {
  const { signedIn, pending, error } = ui.auth
  zone.dataset.state = ui.dragging && signedIn ? 'drag' : pending ? 'busy' : signedIn ? 'idle' : 'locked'
  $('login-error').textContent = error ?? ''
  if (ui.dragging) $('drag-count').textContent = ui.dragging.count > 1 ? `${ui.dragging.count} elem` : ''
}

// ---- List ---------------------------------------------------------------------------------
const KIND = [
  ['img', /^(jpe?g|png|gif|webp|heic|heif|avif|svg|tiff?|bmp|raw|cr2|nef|arw|dng)$/],
  ['vid', /^(mp4|mov|webm|m4v|avi|mkv|3gp)$/],
  ['doc', /^(pdf|docx?|xlsx?|pptx?|txt|md|csv|rtf|odt|ods|pages|numbers|key)$/],
  ['zip', /^(zip|rar|7z|tar|gz|tgz|dmg|iso)$/],
]
const extOf = (name) => (/\.([a-z0-9]{1,5})$/i.exec(name)?.[1] ?? '').toLowerCase()
const kindOf = (ext) => KIND.find(([, re]) => re.test(ext))?.[0] ?? 'other'

function size(bytes) {
  const units = ['B', 'KB', 'MB', 'GB', 'TB']
  let value = bytes, unit = 0
  while (value >= 1000 && unit < units.length - 1) { value /= 1024; unit += 1 }
  const digits = unit === 0 || value >= 100 ? 0 : 1
  return `${value.toFixed(digits).replace('.', ',')} ${units[unit]}`
}

const SHEET = '<svg viewBox="0 0 24 30"><path class="sheet" d="M3.5 1h11.6L21 6.9V27a2 2 0 0 1-2 2H3.5a2 2 0 0 1-2-2V3a2 2 0 0 1 2-2Z"/><path class="fold" d="M15 1.2V5.6c0 .8.6 1.4 1.4 1.4h4.4"/></svg>'
const RING = '<svg class="ring" viewBox="0 0 22 22"><circle class="track" cx="11" cy="11" r="9"/><circle class="fill" cx="11" cy="11" r="9"/></svg>'
const OK = '<div class="ok"><svg viewBox="0 0 24 24" width="14" height="14"><path d="M6.5 12.4 10.3 16l7.2-8"/></svg></div>'
const BAD = '<div class="bad">!</div>'

function newRow(item) {
  const li = document.createElement('li')
  li.className = 'row enter'
  const ext = extOf(item.name)
  li.innerHTML = `<div class="file k-${kindOf(ext)}">${SHEET}${ext ? `<b>${ext.slice(0, 4)}</b>` : ''}</div>
    <div class="text"><span class="name"></span><span class="meta"></span></div>
    <div class="status"></div><div class="bar-line"><i></i></div>`
  li.querySelector('.name').textContent = item.name
  li.title = item.name
  li.addEventListener('animationend', () => li.classList.remove('enter'), { once: true })
  return li
}

function updateRow(li, item) {
  const ratio = item.size > 0 ? Math.min(1, item.sent / item.size) : 0
  const meta = {
    queued: `Várakozik · ${size(item.size)}`,
    uploading: `${Math.floor(ratio * 100)}% · ${size(item.sent)} / ${size(item.size)}`,
    done: `Feltöltve · ${size(item.size)}`,
    failed: item.reason ?? 'Nem sikerült',
  }[item.state]
  li.querySelector('.meta').textContent = meta
  if (li.dataset.state !== item.state) {
    li.dataset.state = item.state
    li.querySelector('.status').innerHTML = item.state === 'done' ? OK : item.state === 'failed' ? BAD : RING
  }
  const fill = li.querySelector('.ring .fill')
  if (fill) fill.style.strokeDashoffset = String(56.55 * (1 - ratio))
  li.querySelector('.bar-line i').style.transform = `scaleX(${ratio})`
}

function renderList() {
  const items = ui.items
  document.body.classList.toggle('has-list', items.length > 0)
  $('list').hidden = items.length === 0
  const seen = new Set()
  items.forEach((item, index) => {
    seen.add(item.id)
    let li = rows.get(item.id)
    if (!li) {
      li = newRow(item)
      rows.set(item.id, li)
    }
    updateRow(li, item)
    if (rowsEl.children[index] !== li) rowsEl.insertBefore(li, rowsEl.children[index] ?? null)
  })
  for (const [id, li] of rows) if (!seen.has(id)) { li.remove(); rows.delete(id) }

  const done = items.filter((item) => item.state === 'done').length
  const failed = items.filter((item) => item.state === 'failed').length
  const open = items.filter((item) => item.state === 'queued' || item.state === 'uploading').length
  $('summary').textContent = open ? `${done} / ${done + failed + open}` : `${done}`
  $('retry').hidden = !failed || ui.busy
  $('clear').hidden = items.length === open
}

function render() {
  renderZone()
  renderList()
}

// ---- Events from Rust ---------------------------------------------------------------------
listen('auth', (event) => { ui.auth = event.payload; render() })
listen('progress', (event) => { ui.items = event.payload.items; ui.busy = event.payload.busy; renderList() })
listen('pinned', (event) => $('pin').setAttribute('aria-pressed', String(event.payload)))

webview.onDragDropEvent((event) => {
  const { type, paths } = event.payload
  if (type === 'enter') ui.dragging = { count: paths?.length ?? 0 }
  else if (type === 'leave') ui.dragging = null
  else if (type === 'drop') {
    ui.dragging = null
    if (ui.auth.signedIn && paths?.length) invoke('upload', { paths })
    else if (!ui.auth.signedIn && !ui.auth.pending) invoke('login')
  }
  if (type !== 'over') renderZone()
})

// ---- Controls -------------------------------------------------------------------------------
zone.addEventListener('click', (event) => {
  if (event.target.closest('button')) return
  if (zone.dataset.state === 'idle') invoke('pick')
})
zone.addEventListener('keydown', (event) => {
  if ((event.key === 'Enter' || event.key === ' ') && zone.dataset.state === 'idle') { event.preventDefault(); invoke('pick') }
})
$('login').addEventListener('click', () => invoke('login'))
$('retry').addEventListener('click', () => invoke('retry'))
$('clear').addEventListener('click', () => invoke('clear'))
$('open').addEventListener('click', () => invoke('open_web'))
$('more').addEventListener('click', () => invoke('menu'))
$('pin').addEventListener('click', () => invoke('toggle_pin'))
$('min').addEventListener('click', () => invoke('minimize'))
$('close').addEventListener('click', () => invoke('hide'))
addEventListener('contextmenu', (event) => event.preventDefault())

invoke('ui_state').then((state) => {
  document.body.classList.toggle('mac', state.platform === 'macos')
  $('pin').setAttribute('aria-pressed', String(state.pinned))
  ui.auth = state.auth
  ui.items = state.snapshot.items
  ui.busy = state.snapshot.busy
  render()
})

'use strict'

const { invoke } = window.__TAURI__.core
const { listen } = window.__TAURI__.event
const webview = window.__TAURI__.webview.getCurrentWebview()

const $ = (id) => document.getElementById(id)
const capsule = $('capsule')
const layers = [...document.querySelectorAll('.layer')]
const reduced = matchMedia('(prefers-reduced-motion: reduce)').matches

const ORB = 56
const WIDTH = { drag: 196, 'drag-locked': 236, up: 304, done: 224, error: 316 }
const DONE_HOLD_MS = 2200

const ui = {
  signedIn: false,
  pending: false,
  drag: null, // { count }
  snap: null,
  phase: null, // 'done' | 'error' after a batch
  hover: false,
  shown: null,
  stackKey: '',
}
let doneTimer = 0
let hitTimer = 0

// ---- Springs: real spring curves as CSS linear() easings ------------------------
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
  const step = Math.max(1, Math.floor(points.length / 56))
  const stops = ['0']
  for (let i = step; i < points.length - 1; i += step) stops.push(points[i].toFixed(4))
  stops.push('1')
  // Older Safari (before 17.2) has no linear(): a close cubic-bezier instead.
  if (!CSS.supports('transition-timing-function', 'linear(0, 1)')) {
    const overshoot = Math.max(...points) > 1.01
    return { easing: overshoot ? 'cubic-bezier(.3, 1.35, .45, 1)' : 'cubic-bezier(.2, .9, .25, 1)', ms: Math.round(t * 1000) }
  }
  return { easing: `linear(${stops.join(', ')})`, ms: Math.round(t * 1000) }
}
const OPEN = spring(240, 21) // a little overshoot
const CLOSE = spring(320, 34) // settles without bouncing
const POP = spring(420, 14)

// ---- What to show -----------------------------------------------------------------
function stateNow() {
  if (ui.drag) return ui.signedIn ? 'drag' : 'drag-locked'
  if (ui.pending) return 'busy'
  if (!ui.signedIn) return 'locked'
  if (ui.snap?.busy) return 'up'
  if (ui.phase) return ui.phase
  return 'idle'
}

function render() {
  const state = stateNow()
  const previous = ui.shown
  ui.shown = state
  capsule.dataset.state = state

  for (const layer of layers) layer.classList.toggle('on', layer.dataset.for.split(' ').includes(state))

  const width = WIDTH[state] ?? ORB
  const opening = width > capsule.getBoundingClientRect().width + 1
  const curve = opening ? OPEN : CLOSE
  capsule.style.transition = reduced ? 'none' : `width ${curve.ms}ms ${curve.easing}, box-shadow .35s ease, background .35s ease`
  capsule.style.width = `${width}px`
  reportHit(width, opening ? 0 : curve.ms)

  if (state === 'up' || state === 'done') paintUpload(state)
  if (state === 'error') paintError()
  if (state === 'done' && previous !== 'done') pop()
  if (state === 'idle' && previous === 'busy') pop()
  if (state === 'error' && previous !== 'error') shake()
}

/** The part of the window that takes clicks and drops; the rest lets them through. */
function reportHit(width, delay) {
  clearTimeout(hitTimer)
  const send = () => {
    const pos = document.body.className.replace('pos-', '')
    const gap = 22
    const x = pos === 'left' ? gap : pos === 'center' ? (innerWidth - width) / 2 : innerWidth - gap - width
    invoke('set_hit', { x, y: innerHeight - gap - ORB, w: width, h: ORB }).catch(() => {})
  }
  if (delay) hitTimer = setTimeout(send, delay)
  else send()
}

function pop() {
  if (reduced) return
  capsule.animate([{ transform: 'scale(1)' }, { transform: 'scale(1.05)', offset: 0.35 }, { transform: 'scale(1)' }], { duration: POP.ms + 120, easing: 'ease-out' })
}

function shake() {
  capsule.classList.remove('shake')
  void capsule.offsetWidth
  capsule.classList.add('shake')
}

// ---- Upload row ---------------------------------------------------------------------
const KIND = [
  ['img', /^(jpe?g|png|gif|webp|heic|heif|avif|svg|tiff?|bmp|raw|cr2|nef|arw|dng)$/],
  ['vid', /^(mp4|mov|webm|m4v|avi|mkv|3gp)$/],
  ['doc', /^(pdf|docx?|xlsx?|pptx?|txt|md|csv|rtf|odt|ods|pages|numbers|key)$/],
  ['zip', /^(zip|rar|7z|tar|gz|tgz|dmg|iso)$/],
]
const extOf = (name) => (/\.([a-z0-9]{1,5})$/i.exec(name)?.[1] ?? '').toLowerCase()
const kindOf = (ext) => KIND.find(([, re]) => re.test(ext))?.[0] ?? 'other'

function fileGlyph(name) {
  const ext = extOf(name)
  const el = document.createElement('div')
  el.className = `file k-${kindOf(ext)}`
  // Inline, not <use>: the page's styles do not reach into a <use> copy.
  el.innerHTML = '<svg viewBox="0 0 24 30"><path class="sheet" d="M3.5 1h11.6L21 6.9V27a2 2 0 0 1-2 2H3.5a2 2 0 0 1-2-2V3a2 2 0 0 1 2-2Z"/><path class="fold" d="M15 1.2V5.6c0 .8.6 1.4 1.4 1.4h4.4"/></svg>'
  if (ext) {
    const tag = document.createElement('b')
    tag.textContent = ext.slice(0, 4)
    el.append(tag)
  }
  return el
}

function paintUpload(state) {
  const snap = ui.snap ?? { total: 0, done: 0, failed: 0, sent: 0, size: 0, stack: [] }
  const finished = snap.done + snap.failed
  $('name').textContent = snap.current ?? ''
  $('count').textContent = state === 'done'
    ? `${snap.done} fájl`
    : `${Math.min(finished + 1, snap.total)} / ${snap.total}`
  const ratio = snap.size > 0 ? Math.min(1, snap.sent / snap.size) : 0
  $('bar').style.transform = `scaleX(${state === 'done' ? 1 : Math.max(0.02, ratio)})`

  // Up to three sheets: the one going up now on top, the next ones behind it.
  const names = (snap.stack ?? []).slice(0, 3)
  const key = names.join('\u0000')
  if (state === 'up' && key !== ui.stackKey) {
    ui.stackKey = key
    const stack = $('stack')
    const known = new Map([...stack.children].map((el) => [el.dataset.name, el]))
    const next = names.slice().reverse().map((name) => {
      const el = known.get(name) ?? fileGlyph(name)
      el.dataset.name = name
      if (!known.has(name) && !reduced && !el.dataset.flown) {
        el.animate([{ opacity: 0, translate: '0 -18px', scale: '.6' }, { opacity: 1, translate: '0 0', scale: '1' }], { duration: OPEN.ms, easing: OPEN.easing })
      }
      return el
    })
    for (const [name, el] of known) if (!names.includes(name)) {
      if (reduced) { el.remove(); continue }
      el.animate([{ opacity: 1, translate: '0 0' }, { opacity: 0, translate: '0 -22px', scale: '.8' }], { duration: 320, easing: 'cubic-bezier(.4,0,1,1)' }).onfinish = () => el.remove()
    }
    for (const el of next) stack.append(el)
  }
}

/** On drop, sheets fly from the pointer into the capsule. */
function flyIn(paths, position) {
  if (reduced || !paths.length) return
  const ratio = devicePixelRatio || 1
  const from = position ? { x: position.x / ratio, y: position.y / ratio } : null
  const lead = capsule.querySelector('.up .lead').getBoundingClientRect()
  const target = { x: lead.left + 9, y: lead.top + 3 }
  paths.slice(0, 3).forEach((path, index) => {
    const name = path.split(/[\\/]/).pop()
    const ghost = fileGlyph(name)
    ghost.classList.add('ghost')
    ghost.style.left = `${target.x}px`
    ghost.style.top = `${target.y}px`
    document.body.append(ghost)
    const dx = (from ? from.x - target.x : 0) + (index - 1) * 16
    const dy = (from ? from.y - target.y : -30) - 10
    ghost.animate([
      { transform: `translate(${dx}px, ${dy}px) rotate(${(index - 1) * 14}deg) scale(1.35)`, opacity: 0 },
      { opacity: 1, offset: 0.15 },
      { transform: 'translate(0, 0) rotate(0) scale(1)', opacity: 1 },
    ], { duration: OPEN.ms + 80, delay: index * 45, easing: OPEN.easing, fill: 'backwards' }).onfinish = () => ghost.remove()
  })
}

// ---- Error row ----------------------------------------------------------------------
function paintError() {
  const snap = ui.snap ?? { failed: 0, errors: [] }
  const errors = snap.errors ?? []
  $('err-title').textContent = errors.length === 1 ? errors[0].name : `${errors.length} fájl nem ment fel`
  const reasons = [...new Set(errors.map((error) => error.reason))]
  $('err-sub').textContent = reasons.slice(0, 2).join(' · ')
}

// ---- Events from the Rust side --------------------------------------------------------
function onSnapshot(snap) {
  const wasBusy = ui.snap?.busy
  ui.snap = snap
  if (snap.busy) {
    ui.phase = null
    clearTimeout(doneTimer)
  } else if (wasBusy) {
    ui.stackKey = ''
    ui.phase = snap.errors?.length ? 'error' : 'done'
    if (ui.phase === 'done') holdDone()
  }
  render()
}

function holdDone() {
  clearTimeout(doneTimer)
  doneTimer = setTimeout(() => {
    if (ui.hover) return holdDone()
    if (ui.phase === 'done') { ui.phase = null; render() }
  }, DONE_HOLD_MS)
}

listen('progress', (event) => onSnapshot(event.payload))
listen('auth', (event) => {
  ui.signedIn = event.payload.signedIn
  ui.pending = event.payload.pending
  render()
})
listen('position', (event) => {
  document.body.className = `pos-${event.payload}`
  render()
})

// ---- Drag & drop (the OS hands us real paths) -----------------------------------------
webview.onDragDropEvent((event) => {
  const { type, paths, position } = event.payload
  if (type === 'enter') {
    ui.drag = { count: paths?.length ?? 0 }
    $('drag-count').textContent = ui.drag.count > 1 ? `${ui.drag.count} elem` : ''
    render()
  } else if (type === 'leave') {
    ui.drag = null
    render()
  } else if (type === 'drop') {
    ui.drag = null
    if (!ui.signedIn || !paths?.length) return render()
    ui.phase = null
    // Show the row at once; the first progress event fills it in.
    ui.snap = { ...(ui.snap ?? {}), busy: true, total: (ui.snap?.busy ? ui.snap.total : 0) + paths.length, done: ui.snap?.busy ? ui.snap.done : 0, failed: ui.snap?.busy ? ui.snap.failed : 0, sent: ui.snap?.busy ? ui.snap.sent : 0, size: ui.snap?.busy ? ui.snap.size : 1, stack: paths.slice(0, 3).map((path) => path.split(/[\\/]/).pop()), current: paths[0].split(/[\\/]/).pop() }
    render()
    requestAnimationFrame(() => flyIn(paths, position))
    for (const el of $('stack').children) el.dataset.flown = '1'
    invoke('upload', { paths }).catch(() => {})
  }
})

// ---- Pointer --------------------------------------------------------------------------
capsule.addEventListener('mouseenter', () => { ui.hover = true; capsule.classList.add('hover') })
capsule.addEventListener('mouseleave', () => { ui.hover = false; capsule.classList.remove('hover') })
capsule.addEventListener('click', (event) => {
  if (event.target.closest('button')) return
  const state = ui.shown
  if (state === 'idle') invoke('pick')
  else if (state === 'locked') invoke('login')
  else if (state === 'done') { ui.phase = null; render(); invoke('open_web') }
})
capsule.addEventListener('mousedown', (event) => {
  if (event.button !== 0 || event.target.closest('button')) return
  capsule.animate([{ transform: 'scale(1)' }, { transform: 'scale(.95)' }], { duration: 120, easing: 'ease-out', fill: 'forwards' })
  addEventListener('mouseup', () => capsule.animate([{ transform: 'scale(.95)' }, { transform: 'scale(1)' }], { duration: POP.ms, easing: POP.easing }), { once: true })
})
addEventListener('contextmenu', (event) => { event.preventDefault(); invoke('menu') })
$('retry').addEventListener('click', () => { ui.phase = null; invoke('retry') })
$('dismiss').addEventListener('click', () => { ui.phase = null; invoke('dismiss'); render() })

// ---- Start ---------------------------------------------------------------------------
invoke('ui_state').then((state) => {
  ui.signedIn = state.signedIn
  ui.pending = state.pending
  ui.snap = state.snapshot
  document.body.className = `pos-${state.position}`
  render()
})

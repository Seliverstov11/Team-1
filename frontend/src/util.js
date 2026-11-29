// Общие утилиты сайта и CRM: форматирование и работа с localStorage

const money = new Intl.NumberFormat('ru-RU', { maximumFractionDigits: 2 })
const dateFmt = new Intl.DateTimeFormat('ru-RU', { day: '2-digit', month: '2-digit' })
const dateLongFmt = new Intl.DateTimeFormat('ru-RU', { day: 'numeric', month: 'long', year: 'numeric' })
const timeFmt = new Intl.DateTimeFormat('ru-RU', { hour: '2-digit', minute: '2-digit' })
const weekdayFmt = new Intl.DateTimeFormat('ru-RU', { weekday: 'short' })

export const fmt = {
  price: value => `${money.format(Number(value))} ₸`,
  num: value => money.format(Number(value)),
  plural(n, one, few, many) {
    const m10 = n % 10, m100 = n % 100
    if (m10 === 1 && m100 !== 11) return one
    if (m10 >= 2 && m10 <= 4 && (m100 < 12 || m100 > 14)) return few
    return many
  },
  count(n, one, few, many) { return `${money.format(n)} ${fmt.plural(n, one, few, many)}` },
  date: iso => (iso ? dateFmt.format(new Date(iso)) : ''),
  dateLong: iso => (iso ? dateLongFmt.format(new Date(iso)) : ''),
  time: iso => (iso ? timeFmt.format(new Date(iso)) : ''),
  dateTime: iso => (iso ? `${dateFmt.format(new Date(iso))}, ${timeFmt.format(new Date(iso))}` : ''),
  weekday: iso => weekdayFmt.format(new Date(iso)).replace('.', ''),
  // «+12%», «−5%»; null — сравнивать не с чем
  delta(cur, prev) {
    if (!prev) return null
    return Math.round(((cur - prev) / prev) * 100)
  },
  initials: name => name.replace(/[«»"]/g, '').split(/\s+/).filter(Boolean).slice(0, 2).map(w => w[0]).join('').toUpperCase(),
}

// Мягкая маска казахстанского номера: +7 (7XX) XXX-XX-XX.
// «+7» — фиксированный префикс: всё, что набрано после него, — местный номер из 10 цифр.
// Вставка понимает форматы 8 701…, +7 701…, 7 701… и просто 701….
export function formatPhone(value) {
  const raw = String(value ?? '')
  let d = raw.replace(/\D/g, '')
  if (raw === '+') return '+'
  if (raw === '+7' || raw === '8') return '+7 (' // начали набирать «+7 701…» или «8 701…»
  if (raw.trimStart().startsWith('+7')) d = d.slice(1)
  else if (d.length === 11 && (d[0] === '7' || d[0] === '8')) d = d.slice(1)
  d = d.slice(0, 10)
  if (!d) return ''
  let out = `+7 (${d.slice(0, 3)}`
  if (d.length > 3) out += `) ${d.slice(3, 6)}`
  if (d.length > 6) out += `-${d.slice(6, 8)}`
  if (d.length > 8) out += `-${d.slice(8, 10)}`
  return out
}
export const phoneDigits = value => String(value ?? '').replace(/\D/g, '').replace(/^8/, '7')
export const isPhone = value => /^7\d{10}$/.test(phoneDigits(value))

export function persisted(key, fallback) {
  try { return JSON.parse(localStorage.getItem(key)) ?? fallback } catch { return fallback }
}
export const save = (key, value) => localStorage.setItem(key, JSON.stringify(value))

export const startOfDay = (d = new Date()) => { const x = new Date(d); x.setHours(0, 0, 0, 0); return x }
export const addDays = (d, n) => { const x = new Date(d); x.setDate(x.getDate() + n); return x }
export const sameDay = (a, b) => startOfDay(a).getTime() === startOfDay(b).getTime()

// Переходы между страницами (@view-transition): если браузер пропустил анимацию (страница не успела,
// вкладка в фоне), Chrome отклоняет её промисы и пишет «Uncaught (in promise) InvalidStateError».
// Переход при этом проходит как обычно — гасим только шум в консоли.
const quietTransition = e => {
  const vt = e.viewTransition
  if (!vt) return
  for (const p of [vt.ready, vt.finished, vt.updateCallbackDone]) p?.catch(() => {})
}
window.addEventListener('pageswap', quietTransition)
window.addEventListener('pagereveal', quietTransition)

export function initPageProgress() {
  let bar = document.getElementById('page-progress')
  if (!bar) {
    bar = document.createElement('div')
    bar.id = 'page-progress'
    bar.className = 'page-progress-bar'
    document.body.prepend(bar)
  }
  // Круглая плашка со спиннером — при переходе, который дольше 0,35 с
  const disc = document.createElement('div')
  disc.className = 'nav-spinner'
  disc.setAttribute('aria-hidden', 'true')
  disc.innerHTML = '<span class="spinner"></span>'
  document.body.append(disc)

  let timer = null
  let discTimer = null
  let progress = 0

  function set(p) {
    progress = p
    bar.style.transform = `scaleX(${p})`
    if (p > 0) bar.classList.add('is-active')
  }

  function start() {
    clearInterval(timer)
    set(0.2)
    timer = setInterval(() => {
      if (progress < 0.85) {
        set(progress + (0.85 - progress) * 0.2)
      }
    }, 200)
  }

  function done() {
    clearInterval(timer)
    if (progress > 0) {
      set(1)
      setTimeout(() => {
        bar.classList.remove('is-active')
        setTimeout(() => set(0), 250)
      }, 150)
    }
  }

  function navigate() {
    start()
    clearTimeout(discTimer)
    discTimer = setTimeout(() => disc.classList.add('is-visible'), 350)
  }

  function reset() {
    clearTimeout(discTimer)
    disc.classList.remove('is-visible')
    done()
  }

  document.addEventListener('click', e => {
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return
    const a = e.target.closest('a')
    if (!a || a.target === '_blank' || a.hasAttribute('download')) return
    const href = a.getAttribute('href')
    if (!href || href.startsWith('#') || href.startsWith('javascript:') || href.startsWith('tel:') || href.startsWith('mailto:')) return
    try {
      const u = new URL(a.href, location.origin)
      if (u.origin !== location.origin) return
      if (u.pathname === location.pathname && u.search === location.search) return
      navigate()
    } catch {}
  })

  window.addEventListener('beforeunload', () => navigate())
  // «Назад» из кэша браузера (bfcache): страница возвращается как была — с полосой и спиннером. Сбрасываем.
  window.addEventListener('pageshow', e => { if (e.persisted) reset() })

  // Без переходов между страницами (Firefox) — мягкое появление контента
  if (!('onpagereveal' in window)) document.documentElement.classList.add('page-enter')

  initRipple()
  return { start, done }
}

// Волна от нажатия (Material ripple): кнопки, пункты нижней панели и всё с data-ripple
const RIPPLE = '.btn-primary, .btn-outline, .btn-gold, .bnav-link, [data-ripple]'
function initRipple() {
  if (matchMedia('(prefers-reduced-motion: reduce)').matches) return
  document.addEventListener('pointerdown', e => {
    const el = e.target.closest(RIPPLE)
    if (!el || el.disabled || el.classList.contains('is-disabled')) return
    if (getComputedStyle(el).position === 'static') el.style.position = 'relative'
    let box = el.querySelector(':scope > .ripple-box')
    if (!box) {
      box = document.createElement('span')
      box.className = 'ripple-box'
      el.append(box)
    }
    const r = el.getBoundingClientRect()
    const size = Math.hypot(r.width, r.height) * 2
    const wave = document.createElement('span')
    wave.className = 'ripple'
    wave.style.cssText = `width:${size}px;height:${size}px;left:${e.clientX - r.left - size / 2}px;top:${e.clientY - r.top - size / 2}px`
    box.append(wave)
    const release = () => {
      wave.classList.add('is-out')
      setTimeout(() => wave.remove(), 650)
      window.removeEventListener('pointerup', release)
      window.removeEventListener('pointercancel', release)
    }
    window.addEventListener('pointerup', release)
    window.addEventListener('pointercancel', release)
  }, { passive: true })
}

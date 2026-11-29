// 2ГИС на сайте и в CRM.
// - Карта — Maps API 2ГИС (maps.api.2gis.ru/2.0) с браузерным ключом DGIS_MAP_KEY с сервера.
//   Скрипт грузится только когда карта видна. Без ключа карты нет — показываем адрес и кнопки 2ГИС.
// - Подсказки адреса — через наш backend (/api/geo/suggest), ключ DGIS_API_KEY хранится на сервере.
//   Без ключа подсказок нет, но ссылка «Проверить на карте 2ГИС» работает всегда.
import { api } from './api.js'
import { SHOP_CITY } from './catalog.js'

const LOADER = 'https://maps.api.2gis.ru/2.0/loader.js?pkg=full&lazy=true'

let dgPromise = null
// Загружает 2ГИС один раз. Отдаёт { DG }, а не сам DG: у DG есть метод then,
// и Promise принял бы его за «обещание» и развернул в undefined.
export function loadDG() {
  dgPromise ??= new Promise((resolve, reject) => {
    const ready = () => window.DG.then(() => resolve({ DG: window.DG }))
    if (window.DG?.then) return ready()
    const s = document.createElement('script')
    s.src = LOADER
    s.async = true
    s.onload = ready
    s.onerror = () => { dgPromise = null; reject(new Error('2ГИС недоступен')) }
    document.head.append(s)
  })
  return dgPromise
}

let configPromise = null
// { suggest: bool, map_key, city, shop: { lat, lon } } — один запрос на страницу
export const geoConfig = () => (configPromise ??= api.geoConfig().catch(() => ({ suggest: false, map_key: null, shop: null })))

// Поиск адреса в 2ГИС с городом (без города — город магазина)
export function dgisSearchUrl(city, address) {
  const a = String(address ?? '').trim()
  if (!a) return null
  return `https://2gis.kz/search/${encodeURIComponent(`${city?.trim() || SHOP_CITY}, ${a}`)}`
}

// Маршрут до точки: 2ГИС сам подставит «откуда» — текущее место
export const dgisRouteUrl = (lat, lon) => `https://2gis.kz/directions/points/%7C${lon}%2C${lat}`

// «Маршрут в 2ГИС» для заказа: в точку из подсказки, иначе поиск по адресу
export const orderRouteUrl = o =>
  o.delivery_lat != null && o.delivery_lon != null ? dgisRouteUrl(o.delivery_lat, o.delivery_lon) : dgisSearchUrl(o.city, o.delivery_address)

// Карта, созданная в скрытом блоке (display: none, страница ещё грузится), получает размер 0×0:
// тайлы не грузятся, центр уезжает в угол — серый квадрат. Создаём, когда блок виден и с размером,
// а при каждом изменении размера пересчитываем карту.
function whenVisible(el, cb) {
  const io = new IntersectionObserver(entries => {
    if (!entries.some(e => e.isIntersecting && e.boundingClientRect.width > 0 && e.boundingClientRect.height > 0)) return
    io.disconnect()
    cb()
  }, { rootMargin: '200px' })
  io.observe(el)
}

function keepSized(el, map, center) {
  new ResizeObserver(() => {
    if (!el.clientWidth || !el.clientHeight) return
    map.invalidateSize()
    const c = typeof center === 'function' ? center() : center
    if (c) map.setView(c, map.getZoom(), { animate: false })
  }).observe(el)
}

export function registerDgis(Alpine) {
  // Карта магазина на «Контактах»: <div x-data="shopMap" class="h-72"></div>
  Alpine.data('shopMap', (label = 'BAKELOOM') => ({
    ready: false,
    failed: false,
    noKey: false,
    route: null,
    async init() {
      const cfg = await geoConfig()
      const shop = cfg?.shop
      if (!shop) { this.failed = true; return }
      this.route = dgisRouteUrl(shop.lat, shop.lon)
      if (!cfg.map_key) { this.noKey = true; return }
      // Не грузим карту, пока до неё не доскроллили и пока блок скрыт
      whenVisible(this.$refs.map, async () => {
        try {
          const { DG } = await loadDG()
          const center = [shop.lat, shop.lon]
          const map = DG.map(this.$refs.map, { key: cfg.map_key, center, zoom: 16, fullscreenControl: false, scrollWheelZoom: false })
          DG.marker(center).addTo(map).bindPopup(label)
          keepSized(this.$refs.map, map, center)
          this.ready = true
        } catch (e) { console.warn('2ГИС: карта не загрузилась', e); this.failed = true }
      })
    },
  }))

  // Мини-карта точки доставки в карточке заказа CRM: <div x-data="pointMap(lat, lon)">
  Alpine.data('pointMap', (lat, lon, label = 'Доставка') => ({
    ready: false,
    noKey: false,
    async init() {
      const cfg = await geoConfig()
      if (!cfg?.map_key) { this.noKey = true; return }
      whenVisible(this.$refs.map, async () => {
        try {
          const { DG } = await loadDG()
          const center = [lat, lon]
          const map = DG.map(this.$refs.map, { key: cfg.map_key, center, zoom: 16, fullscreenControl: false, zoomControl: false, scrollWheelZoom: false })
          DG.marker(center).addTo(map).bindPopup(label)
          keepSized(this.$refs.map, map, center)
          this.ready = true
        } catch (e) { console.warn('2ГИС: карта заказа не загрузилась', e) }
      })
    },
  }))

  // Подсказки адреса: оформление на сайте и новый заказ в CRM. Читает и пишет form.city / form.address / form.lat / form.lon.
  Alpine.data('addressSuggest', () => ({
    enabled: false,
    items: [],
    open: false,
    active: -1,
    picked: null,
    loading: false,
    timer: null,
    seq: 0,
    map: null,
    marker: null,
    mapKey: null,
    async init() {
      const cfg = await geoConfig()
      this.enabled = Boolean(cfg?.suggest)
      this.mapKey = cfg?.map_key ?? null
    },
    get searchUrl() { return dgisSearchUrl(this.form.city, this.form.address) },
    get outOfZone() { return this.picked?.in_zone === false && this.form.delivery_method === 'courier' },
    onInput() {
      this.picked = null
      this.form.lat = null
      this.form.lon = null
      clearTimeout(this.timer)
      const q = this.form.address.trim()
      if (!this.enabled || q.length < 3) { this.items = []; this.open = false; return }
      this.timer = setTimeout(() => this.fetch(q), 250)
    },
    async fetch(q) {
      const my = ++this.seq
      this.loading = true
      try {
        const city = this.form.city?.trim() || SHOP_CITY
        const r = await api.geoSuggest(`${city}, ${q}`)
        if (my !== this.seq) return
        this.items = r?.items ?? []
        this.open = this.items.length > 0
        this.active = -1
      } catch {
        this.items = []
        this.open = false
      } finally {
        if (my === this.seq) this.loading = false
      }
    },
    pick(i) {
      const s = this.items[i]
      if (!s) return
      this.form.address = s.address
      this.form.lat = s.lat ?? null
      this.form.lon = s.lon ?? null
      if (s.in_zone && !this.form.city?.trim()) this.form.city = SHOP_CITY
      this.picked = s
      this.open = false
      this.items = []
      if (s.lat != null && this.mapKey) this.$nextTick(() => this.showPoint(s))
    },
    key(e) {
      if (!this.open) return
      if (e.key === 'ArrowDown') { e.preventDefault(); this.active = (this.active + 1) % this.items.length }
      else if (e.key === 'ArrowUp') { e.preventDefault(); this.active = (this.active - 1 + this.items.length) % this.items.length }
      else if (e.key === 'Enter' && this.active >= 0) { e.preventDefault(); this.pick(this.active) }
      else if (e.key === 'Escape') { this.open = false }
    },
    async showPoint(s) {
      // Мини-карта есть только там, где под неё есть место (оформление на сайте), в форме CRM — нет
      if (!this.$refs.map) return
      try {
        const { DG } = await loadDG()
        const el = this.$refs.map
        // Блок с картой только что показан (x-show) — ждём, пока у него появится размер
        for (let i = 0; i < 20 && !(el.clientWidth && el.clientHeight); i++) await new Promise(r => setTimeout(r, 50))
        if (!this.map) {
          this.map = DG.map(el, { key: this.mapKey, center: [s.lat, s.lon], zoom: 16, fullscreenControl: false, zoomControl: false, scrollWheelZoom: false })
          keepSized(el, this.map, () => this.marker?.getLatLng())
        } else {
          this.map.invalidateSize()
          this.map.setView([s.lat, s.lon], 16)
        }
        this.marker?.remove()
        this.marker = DG.marker([s.lat, s.lon]).addTo(this.map)
      } catch (e) { console.warn('2ГИС: мини-карта не загрузилась', e) }
    },
  }))
}

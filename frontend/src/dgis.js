// 2ГИС на сайте и в CRM.
// - Карта — Maps API 2ГИС (maps.api.2gis.ru/2.0) с браузерным ключом DGIS_MAP_KEY с сервера.
//   Скрипт грузится только когда карта видна. Без ключа карты нет — показываем адрес и кнопки 2ГИС.
// - Подсказки адреса — через наш backend (/api/geo/suggest), ключ DGIS_API_KEY хранится на сервере.
//   Без ключа подсказок нет, но ссылка «Проверить на карте 2ГИС» работает всегда.
import { api } from './api.js'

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

const isAstana = city => !city?.trim() || /астана|astana/i.test(city)

// Поиск адреса в 2ГИС: Астана — в городе, иначе по Казахстану
export function dgisSearchUrl(city, address) {
  const a = String(address ?? '').trim()
  if (!a) return null
  return isAstana(city)
    ? `https://2gis.kz/astana/search/${encodeURIComponent(a)}`
    : `https://2gis.kz/search/${encodeURIComponent(`${city.trim()}, ${a}`)}`
}

// Маршрут до точки: 2ГИС сам подставит «откуда» — текущее место
export const dgisRouteUrl = (lat, lon) => `https://2gis.kz/astana/directions/points/%7C${lon}%2C${lat}`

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
      // Не грузим карту, пока до неё не доскроллили
      const io = new IntersectionObserver(async entries => {
        if (!entries.some(e => e.isIntersecting)) return
        io.disconnect()
        try {
          const { DG } = await loadDG()
          const map = DG.map(this.$refs.map, { key: cfg.map_key, center: [shop.lat, shop.lon], zoom: 16, fullscreenControl: false, scrollWheelZoom: false })
          DG.marker([shop.lat, shop.lon]).addTo(map).bindPopup(label)
          this.ready = true
        } catch (e) { console.warn('2ГИС: карта не загрузилась', e); this.failed = true }
      }, { rootMargin: '200px' })
      io.observe(this.$el)
    },
  }))

  // Подсказки адреса в оформлении заказа. Работает внутри checkoutPage: читает и пишет form.city / form.address.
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
      clearTimeout(this.timer)
      const q = this.form.address.trim()
      if (!this.enabled || q.length < 3) { this.items = []; this.open = false; return }
      this.timer = setTimeout(() => this.fetch(q), 250)
    },
    async fetch(q) {
      const my = ++this.seq
      this.loading = true
      try {
        const city = isAstana(this.form.city) ? 'Астана' : this.form.city.trim()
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
      if (s.in_zone && !this.form.city?.trim()) this.form.city = 'Астана'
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
      try {
        const { DG } = await loadDG()
        if (!this.map) {
          this.map = DG.map(this.$refs.map, { key: this.mapKey, center: [s.lat, s.lon], zoom: 16, fullscreenControl: false, zoomControl: false, scrollWheelZoom: false })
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

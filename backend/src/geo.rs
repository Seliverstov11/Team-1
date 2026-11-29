//! 2ГИС: подсказки адреса при оформлении доставки и ссылки на маршрут.
//!
//! - Карта на сайте (контакты, оформление) — Maps API 2ГИС на фронтенде.
//!   Нужен браузерный ключ DGIS_MAP_KEY (бесплатный демо-ключ, ограничен доменом).
//!   Без ключа карты нет: остаются кнопки «Маршрут в 2ГИС» и «Открыть в 2ГИС».
//! - Подсказки адреса — Places API 2ГИС (catalog.api.2gis.com) через этот
//!   сервер: ключ DGIS_API_KEY остаётся на сервере и не попадает в браузер.
//!   Бесплатный демо-ключ — platform.2gis.ru (НФТ-04: только бесплатное).
//!   Без ключа подсказок нет, адрес вводится как раньше.
//! - Ссылка «Маршрут в 2ГИС» для курьера — в CRM и в Telegram-уведомлении: в точку
//!   из подсказки (сохраняется с заказом), без неё — поиск по адресу.

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{db::Db, error::ApiResult};

/// Город магазина и курьерской доставки.
pub const CITY: &str = "Щучинск";

/// Магазин: Щучинск, улица Абылай хана, 50 — точка из 2ГИС.
pub const SHOP_LAT: f64 = 52.937183;
pub const SHOP_LON: f64 = 70.203691;

/// Город — Щучинск (пустой тоже: по умолчанию доставка по городу магазина).
/// Курьер по Щучинску 1 200 ₸, в другие города — 2 500 ₸ (ФТ-О-04).
pub fn is_local_city(city: Option<&str>) -> bool {
    city.map(str::trim).filter(|c| !c.is_empty()).is_none_or(|c| {
        let c = c.to_lowercase();
        c.contains("щучинск") || c.contains("shchuchinsk") || c.contains("shuchinsk")
    })
}

/// Точка внутри Щучинска — прямоугольник с запасом по границам города.
pub fn in_zone(lat: f64, lon: f64) -> bool {
    (52.89..=52.98).contains(&lat) && (70.12..=70.29).contains(&lon)
}

/// Поиск адреса в 2ГИС с городом: без города — Щучинск.
pub fn dgis_link(city: Option<&str>, address: &str) -> String {
    let city = city.map(str::trim).filter(|c| !c.is_empty()).unwrap_or(CITY);
    let mut u = reqwest::Url::parse("https://2gis.kz/search/").expect("постоянный адрес");
    u.path_segments_mut().expect("https-адрес").pop_if_empty().push(&format!("{city}, {}", address.trim()));
    u.to_string()
}

/// Маршрут в 2ГИС до точки: «откуда» 2ГИС подставит сам — текущее место.
pub fn dgis_route(lat: f64, lon: f64) -> String {
    format!("https://2gis.kz/directions/points/%7C{lon}%2C{lat}")
}

/// Ссылка «Маршрут в 2ГИС» для заказа: в точку, если она есть, иначе поиск по адресу.
pub fn order_route(lat: Option<f64>, lon: Option<f64>, city: Option<&str>, address: &str) -> String {
    match lat.zip(lon) {
        Some((a, b)) => dgis_route(a, b),
        None => dgis_link(city, address),
    }
}

/// Точка по тексту адреса — 2ГИС Geocoder (тот же ключ DGIS_API_KEY).
/// Нужна, когда адрес набрали без подсказки: менеджер из WhatsApp или покупатель.
pub async fn geocode(city: Option<&str>, address: &str) -> Option<(f64, f64)> {
    let cfg = crate::config::get();
    let key = cfg.dgis_api_key.as_deref()?;
    let city = city.map(str::trim).filter(|c| !c.is_empty()).unwrap_or(CITY);
    let q = format!("{city}, {}", address.trim());
    let location = format!("{SHOP_LON},{SHOP_LAT}");
    let res = reqwest::Client::new()
        .get(format!("{}/3.0/items/geocode", cfg.dgis_api_base))
        .query(&[("q", q.as_str()), ("key", key), ("location", location.as_str()), ("fields", "items.point"), ("locale", "ru_KZ")])
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .ok()?;
    let v: Value = res.json().await.ok()?;
    parse_suggestions(&v).into_iter().find_map(|s| s.lat.zip(s.lon))
}

/// Найти точку доставки заказа в фоне и сохранить, если её ещё нет и адрес тот же.
/// Без ключа 2ГИС ничего не делает; ссылка «Маршрут» тогда ищет по адресу.
pub fn geocode_order_later(db: &Db, order_id: &str, city: Option<String>, address: String) {
    if crate::config::get().dgis_api_key.is_none() || address.trim().is_empty() || address == "Уточнить у клиента" {
        return;
    }
    let (db, id) = (db.clone(), order_id.to_string());
    tokio::spawn(async move {
        let Some((lat, lon)) = geocode(city.as_deref(), &address).await else {
            tracing::debug!("2ГИС: точка для заказа {id} не найдена");
            return;
        };
        let res = match db.connect() {
            Ok(conn) => conn
                .execute(
                    "UPDATE orders SET delivery_lat = ?1, delivery_lon = ?2
                      WHERE id = ?3 AND delivery_lat IS NULL AND delivery_method != 'pickup' AND delivery_address = ?4",
                    libsql::params![lat, lon, id.clone(), address],
                )
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = res {
            tracing::warn!("2ГИС: точку заказа {id} не сохранили: {e}");
        }
    });
}

pub fn router() -> Router<Db> {
    Router::new().route("/config", get(config)).route("/suggest", get(suggest))
}

#[derive(Serialize)]
struct Point {
    lat: f64,
    lon: f64,
}

#[derive(Serialize)]
struct GeoConfig {
    /// Есть ли подсказки адреса (задан DGIS_API_KEY).
    suggest: bool,
    /// Браузерный ключ карты 2ГИС; null — карту не показываем.
    map_key: Option<String>,
    city: &'static str,
    shop: Point,
}

async fn config() -> Json<GeoConfig> {
    Json(GeoConfig {
        suggest: crate::config::get().dgis_api_key.is_some(),
        map_key: crate::config::get().dgis_map_key.clone(),
        city: CITY,
        shop: Point { lat: SHOP_LAT, lon: SHOP_LON },
    })
}

#[derive(Deserialize)]
struct SuggestQuery {
    q: String,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Suggestion {
    /// Что подставить в поле адреса: «улица, дом».
    pub address: String,
    /// Подпись мельче: район, город.
    pub subtitle: Option<String>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// Внутри Щучинска — курьер за 1 200 ₸; снаружи — межгород.
    pub in_zone: Option<bool>,
}

#[derive(Serialize)]
struct SuggestView {
    enabled: bool,
    items: Vec<Suggestion>,
}

/// Разбор ответа Places API 2ГИС (/3.0/suggests и /3.0/items).
pub fn parse_suggestions(v: &Value) -> Vec<Suggestion> {
    let Some(items) = v["result"]["items"].as_array() else { return vec![] };
    items
        .iter()
        .filter_map(|i| {
            let name = i["address_name"].as_str().or(i["name"].as_str())?.trim().to_string();
            if name.is_empty() {
                return None;
            }
            let full = i["full_name"].as_str().map(str::to_string);
            let subtitle = full.filter(|f| f != &name).or_else(|| i["purpose_name"].as_str().map(str::to_string));
            let lat = i["point"]["lat"].as_f64();
            let lon = i["point"]["lon"].as_f64();
            let in_zone = lat.zip(lon).map(|(a, b)| in_zone(a, b));
            Some(Suggestion { address: name, subtitle, lat, lon, in_zone })
        })
        .take(7)
        .collect()
}

async fn suggest(State(_db): State<Db>, Query(q): Query<SuggestQuery>) -> ApiResult<Json<SuggestView>> {
    let cfg = crate::config::get();
    let Some(key) = cfg.dgis_api_key.as_deref() else {
        return Ok(Json(SuggestView { enabled: false, items: vec![] }));
    };
    let text: String = q.q.trim().chars().take(120).collect();
    if text.chars().count() < 3 {
        return Ok(Json(SuggestView { enabled: true, items: vec![] }));
    }
    let location = format!("{SHOP_LON},{SHOP_LAT}");
    let res = reqwest::Client::new()
        .get(format!("{}/3.0/suggests", cfg.dgis_api_base))
        .query(&[
            ("q", text.as_str()),
            ("key", key),
            ("location", location.as_str()),
            ("sort_point", location.as_str()),
            ("type", "building,street,adm_div.settlement"),
            ("suggest_type", "address"),
            ("fields", "items.point,items.full_name,items.address_name"),
            ("locale", "ru_KZ"),
        ])
        .timeout(Duration::from_secs(5))
        .send()
        .await;
    let items = match res {
        Ok(r) => match r.json::<Value>().await {
            Ok(v) => {
                if v["meta"]["code"].as_i64().is_some_and(|c| c != 200) {
                    tracing::warn!("2ГИС ответил {}: {}", v["meta"]["code"], v["meta"]["error"]["message"]);
                }
                parse_suggestions(&v)
            }
            Err(e) => {
                tracing::warn!("2ГИС: непонятный ответ: {e}");
                vec![]
            }
        },
        Err(e) => {
            tracing::warn!("2ГИС недоступен: {e}");
            vec![]
        }
    };
    Ok(Json(SuggestView { enabled: true, items }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ссылки_2гис_поиск_и_маршрут() {
        assert_eq!(
            dgis_link(None, "Абылай хана, 50"),
            "https://2gis.kz/search/%D0%A9%D1%83%D1%87%D0%B8%D0%BD%D1%81%D0%BA,%20%D0%90%D0%B1%D1%8B%D0%BB%D0%B0%D0%B9%20%D1%85%D0%B0%D0%BD%D0%B0,%2050"
        );
        assert!(dgis_link(Some("Кокшетау"), "Абая 10").starts_with("https://2gis.kz/search/%D0%9A%D0%BE%D0%BA%D1%88%D0%B5%D1%82%D0%B0%D1%83"));
        assert_eq!(dgis_route(52.937183, 70.203691), "https://2gis.kz/directions/points/%7C70.203691%2C52.937183");
        assert_eq!(order_route(Some(52.9), Some(70.2), None, "x"), "https://2gis.kz/directions/points/%7C70.2%2C52.9");
        assert!(order_route(None, None, Some("Щучинск"), "Ленина 1").starts_with("https://2gis.kz/search/"));
    }

    #[test]
    fn город_и_зона_доставки() {
        assert!(in_zone(SHOP_LAT, SHOP_LON));
        assert!(!in_zone(51.128, 71.430)); // Астана
        assert!(!in_zone(53.284, 69.396)); // Кокшетау
        assert!(is_local_city(None) && is_local_city(Some(" ")) && is_local_city(Some("г. Щучинск")));
        assert!(!is_local_city(Some("Астана")));
    }

    #[test]
    fn разбор_подсказок_2гис() {
        let v = json!({ "meta": { "code": 200 }, "result": { "items": [
            { "type": "building", "name": "Абылай хана, 50", "address_name": "Абылай хана, 50",
              "full_name": "Щучинск, Абылай хана, 50", "point": { "lat": 52.937183, "lon": 70.203691 } },
            { "type": "street", "name": "Абая", "full_name": "Алматы, Абая", "point": { "lat": 43.24, "lon": 76.9 } },
            { "type": "adm_div", "name": "" }
        ] } });
        let s = parse_suggestions(&v);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].address, "Абылай хана, 50");
        assert_eq!(s[0].subtitle.as_deref(), Some("Щучинск, Абылай хана, 50"));
        assert_eq!(s[0].in_zone, Some(true));
        assert_eq!(s[1].in_zone, Some(false));
        assert!(parse_suggestions(&json!({ "meta": { "code": 403 } })).is_empty());
    }
}

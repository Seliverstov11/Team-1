//! 2ГИС: подсказки адреса при оформлении доставки и ссылки на маршрут.
//!
//! - Карта на сайте (контакты, оформление) — Maps API 2ГИС на фронтенде.
//!   Нужен браузерный ключ DGIS_MAP_KEY (бесплатный демо-ключ, ограничен доменом).
//!   Без ключа карты нет: остаются кнопки «Маршрут в 2ГИС» и «Открыть в 2ГИС».
//! - Подсказки адреса — Places API 2ГИС (catalog.api.2gis.com) через этот
//!   сервер: ключ DGIS_API_KEY остаётся на сервере и не попадает в браузер.
//!   Бесплатный демо-ключ — platform.2gis.ru (НФТ-04: только бесплатное).
//!   Без ключа подсказок нет, адрес вводится как раньше.
//! - Ссылка «Маршрут в 2ГИС» для курьера — в CRM и в Telegram-уведомлении.

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{db::Db, error::ApiResult};

/// Магазин для карты: проспект Абылай хана, 50, Астана. Точка — по улице,
/// уточнить у заказчика вместе с городом самовывоза (shop-info.js).
pub const SHOP_LAT: f64 = 51.144935;
pub const SHOP_LON: f64 = 71.511130;

/// Зона курьерской доставки — Астана (ФТ-О-04: курьер по Астане 1 200 ₸).
/// Прямоугольник с запасом по границам города.
pub fn in_astana(lat: f64, lon: f64) -> bool {
    (50.98..=51.32).contains(&lat) && (71.18..=71.78).contains(&lon)
}

/// Поиск адреса в 2ГИС: Астана — в городе, остальное — по всему Казахстану.
pub fn dgis_link(city: Option<&str>, address: &str) -> String {
    let city = city.map(str::trim).filter(|c| !c.is_empty());
    let astana = city.is_none_or(|c| {
        let c = c.to_lowercase();
        c.contains("астана") || c.contains("astana")
    });
    let (base, query) = if astana {
        ("https://2gis.kz/astana/search/", address.trim().to_string())
    } else {
        ("https://2gis.kz/search/", format!("{}, {}", city.unwrap_or_default(), address.trim()))
    };
    let mut u = reqwest::Url::parse(base).expect("постоянный адрес");
    u.path_segments_mut().expect("https-адрес").pop_if_empty().push(&query);
    u.to_string()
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
        city: "Астана",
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
    /// Внутри Астаны — курьер за 1 200 ₸; снаружи — межгород.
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
            let in_zone = lat.zip(lon).map(|(a, b)| in_astana(a, b));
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
    fn ссылка_2гис_астана_и_межгород() {
        assert_eq!(
            dgis_link(Some("Астана"), "ул. Тестовая, 1"),
            "https://2gis.kz/astana/search/%D1%83%D0%BB.%20%D0%A2%D0%B5%D1%81%D1%82%D0%BE%D0%B2%D0%B0%D1%8F,%201"
        );
        assert!(dgis_link(None, "Кенесары 40").starts_with("https://2gis.kz/astana/search/"));
        assert!(dgis_link(Some("Алматы"), "Абая 10").starts_with("https://2gis.kz/search/%D0%90%D0%BB%D0%BC%D0%B0%D1%82%D1%8B"));
    }

    #[test]
    fn зона_доставки() {
        assert!(in_astana(SHOP_LAT, SHOP_LON));
        assert!(in_astana(51.128, 71.430)); // Байтерек
        assert!(!in_astana(43.238, 76.889)); // Алматы
    }

    #[test]
    fn разбор_подсказок_2гис() {
        let v = json!({ "meta": { "code": 200 }, "result": { "items": [
            { "type": "building", "name": "Кенесары, 40", "address_name": "Кенесары, 40",
              "full_name": "Астана, Кенесары, 40", "point": { "lat": 51.1655, "lon": 71.4272 } },
            { "type": "street", "name": "Абая", "full_name": "Алматы, Абая", "point": { "lat": 43.24, "lon": 76.9 } },
            { "type": "adm_div", "name": "" }
        ] } });
        let s = parse_suggestions(&v);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].address, "Кенесары, 40");
        assert_eq!(s[0].subtitle.as_deref(), Some("Астана, Кенесары, 40"));
        assert_eq!(s[0].in_zone, Some(true));
        assert_eq!(s[1].in_zone, Some(false));
        assert!(parse_suggestions(&json!({ "meta": { "code": 403 } })).is_empty());
    }
}

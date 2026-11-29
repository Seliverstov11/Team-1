//! Точка доставки по тексту адреса: заказ без подсказки → сервер спрашивает
//! 2ГИС Geocoder (подставной) и сохраняет координаты. Отдельный процесс —
//! ключ и адрес 2ГИС задаются переменными до первого чтения настроек.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Body,
    extract::{Query, State},
    http::{Method, Request, StatusCode},
    routing::get,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use tower::ServiceExt;

const PW: &str = "test-pass";

async fn geocode(State(log): State<Arc<Mutex<Vec<String>>>>, Query(q): Query<HashMap<String, String>>) -> Json<Value> {
    let text = q.get("q").cloned().unwrap_or_default();
    log.lock().unwrap().push(text.clone());
    let items = if text.contains("Ленина") {
        json!([{ "name": "улица Ленина, 12", "address_name": "улица Ленина, 12", "point": { "lat": 52.9401, "lon": 70.1911 } }])
    } else {
        json!([])
    };
    Json(json!({ "meta": { "code": 200 }, "result": { "items": items } }))
}

async fn call(app: &Router, method: Method, uri: &str, token: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri).header("content-type", "application/json");
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    let res = app.clone().oneshot(b.body(body.map(|v| Body::from(v.to_string())).unwrap_or_else(Body::empty)).unwrap()).await.unwrap();
    let s = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (s, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn point(db: &bakeloom_api::db::Db, id: &str) -> Option<(f64, f64)> {
    for _ in 0..100 {
        let conn = db.connect().unwrap();
        let mut r = conn.query("SELECT delivery_lat, delivery_lon FROM orders WHERE id = ?1", libsql::params![id]).await.unwrap();
        let row = r.next().await.unwrap().unwrap();
        if let (Ok(Some(a)), Ok(Some(b))) = (row.get::<Option<f64>>(0), row.get::<Option<f64>>(1)) {
            return Some((a, b));
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    None
}

#[tokio::test]
async fn точка_по_адресу_находится_сама() {
    let log = Arc::new(Mutex::new(vec![]));
    let mock = Router::new().route("/3.0/items/geocode", get(geocode)).with_state(log.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    // Единственный тест в этом процессе: переменные задаются до первого чтения настроек.
    unsafe {
        std::env::set_var("DGIS_API_KEY", "test-key");
        std::env::set_var("DGIS_API_BASE", format!("http://{addr}"));
    }

    let path = std::env::temp_dir().join(format!("bakeloom-geo-{}.db", uuid::Uuid::new_v4()));
    let db = bakeloom_api::db::connect_local(path.to_str().unwrap()).await.unwrap();
    let hash = bakeloom_api::auth::hash_password(PW).await.unwrap();
    db.connect().unwrap().execute("UPDATE employees SET password_hash = ?1", libsql::params![hash]).await.unwrap();
    let app = bakeloom_api::app(db.clone());
    let conn = db.connect().unwrap();
    let mut r = conn
        .query("SELECT id FROM products WHERE stock_milli - reserved_milli >= 20000 AND min_order_milli = 1000 AND order_step_milli = 1000 AND is_archived = 0 LIMIT 1", ())
        .await
        .unwrap();
    let pid: String = r.next().await.unwrap().unwrap().get(0).unwrap();

    // Покупатель набрал адрес без подсказки — точку находит сервер.
    let (s, o) = call(&app, Method::POST, "/api/orders", None, Some(json!({
        "client_name": "Гость", "client_phone": "+77015550002", "delivery_method": "courier",
        "city": "Щучинск", "delivery_address": "Ленина 12", "items": [{ "product_id": pid, "quantity": "1" }] }))).await;
    assert_eq!(s, StatusCode::OK, "{o}");
    assert!(o["delivery_lat"].is_null(), "в ответе точки ещё нет — ищется в фоне");
    let id = o["id"].as_str().unwrap().to_string();
    assert_eq!(point(&db, &id).await, Some((52.9401, 70.1911)));
    assert!(log.lock().unwrap().iter().any(|q| q == "Щучинск, Ленина 12"), "{:?}", log.lock().unwrap());

    // 2ГИС не знает адрес — точки нет, заказ в порядке.
    let (_, o2) = call(&app, Method::POST, "/api/orders", None, Some(json!({
        "client_name": "Гость", "client_phone": "+77015550003", "delivery_method": "courier",
        "city": "Щучинск", "delivery_address": "Неведомая, 1", "items": [{ "product_id": pid, "quantity": "1" }] }))).await;
    let id2 = o2["id"].as_str().unwrap_or_else(|| panic!("{o2}")).to_string();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut r = db.connect().unwrap().query("SELECT delivery_lat FROM orders WHERE id = ?1", libsql::params![id2.clone()]).await.unwrap();
    assert!(r.next().await.unwrap().unwrap().get::<Option<f64>>(0).unwrap().is_none());

    // Старый заказ без точки: менеджер открыл карточку — точка найдена.
    db.connect().unwrap().execute("UPDATE orders SET delivery_address = 'Ленина, 12', delivery_lat = NULL, delivery_lon = NULL WHERE id = ?1", libsql::params![id2.clone()]).await.unwrap();
    let (_, v) = call(&app, Method::POST, "/api/auth/login", None, Some(json!({ "login": "dana", "password": PW }))).await;
    let dana = v["token"].as_str().unwrap().to_string();
    let (s, _) = call(&app, Method::GET, &format!("/api/orders/{id2}"), Some(&dana), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(point(&db, &id2).await, Some((52.9401, 70.1911)));
}

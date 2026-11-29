//! Telegram-бот на подставном сервере Bot API: привязка сотрудника кодом,
//! уведомление о заказе с кнопками, смена статуса кнопкой, права ролей,
//! комментарий и ответ в поддержку через reply, команды.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI64, Ordering},
};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{Method, Request, StatusCode},
    routing::post,
};
use bakeloom_api::{
    db::Db,
    telegram::{self, Bot, Update},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const PW: &str = "test-pass";
const CHAT: i64 = -100_500;

#[derive(Clone, Default)]
struct Mock {
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    next_id: Arc<AtomicI64>,
}

impl Mock {
    fn calls(&self, method: &str) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).map(|(_, b)| b.clone()).collect()
    }
    /// Ждём сообщение, отправленное из фоновой задачи.
    async fn wait_sent(&self, needle: &str) -> Value {
        for _ in 0..100 {
            if let Some(b) = self.calls("sendMessage").into_iter().find(|b| b["text"].as_str().unwrap_or("").contains(needle)) {
                return b;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("бот не отправил «{needle}»; отправлено: {:#?}", self.calls("sendMessage"));
    }
    fn last_sent(&self) -> Value {
        self.calls("sendMessage").pop().expect("ничего не отправлено")
    }
}

async fn api(State(m): State<Mock>, Path((_token, method)): Path<(String, String)>, Json(body): Json<Value>) -> Json<Value> {
    m.calls.lock().unwrap().push((method.clone(), body));
    let result = match method.as_str() {
        "sendMessage" => json!({ "message_id": 1000 + m.next_id.fetch_add(1, Ordering::SeqCst) }),
        "getMe" => json!({ "id": 1, "is_bot": true, "username": "bakeloom_test_bot" }),
        _ => json!(true),
    };
    Json(json!({ "ok": true, "result": result }))
}

async fn mock_telegram() -> (Mock, String) {
    let m = Mock::default();
    // Bot API: /bot<токен>/<метод> — токен склеен с «bot», режем его ниже.
    let app = Router::new().route("/{token}/{method}", post(api)).with_state(m.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (m, format!("http://{addr}"))
}

struct T {
    app: Router,
    db: Db,
}

impl T {
    async fn call(&self, method: Method, uri: &str, token: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
        let mut b = Request::builder().method(method).uri(uri).header("content-type", "application/json");
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        let req = b.body(body.map(|v| Body::from(v.to_string())).unwrap_or_else(Body::empty)).unwrap();
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes).to_string();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
    async fn login(&self, login: &str) -> String {
        let (s, v) = self.call(Method::POST, "/api/auth/login", None, Some(json!({ "login": login, "password": PW }))).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        v["token"].as_str().unwrap().to_string()
    }
    async fn one(&self, sql: &str) -> String {
        let conn = self.db.connect().unwrap();
        let mut r = conn.query(sql, ()).await.unwrap();
        r.next().await.unwrap().unwrap().get::<String>(0).unwrap()
    }
    async fn update(&self, bot: &Bot, u: Value) {
        let upd: Update = serde_json::from_value(u).unwrap();
        telegram::handle_update(bot, &self.db, upd).await;
    }
    /// Привязка: код из CRM → /start <код> от пользователя Telegram.
    async fn link(&self, bot: &Bot, mock: &Mock, login: &str, tg: i64) {
        let token = self.login(login).await;
        let (s, v) = self.call(Method::POST, "/api/telegram/link", Some(&token), None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let code = v["code"].as_str().unwrap().to_string();
        assert_eq!(v["url"], format!("https://t.me/bakeloom_test_bot?start={code}"));
        self.update(bot, msg(tg, tg, &format!("/start {code}"), None)).await;
        assert!(mock.last_sent()["text"].as_str().unwrap().starts_with("Готово"), "{}", mock.last_sent());
    }
}

fn msg(chat: i64, from: i64, text: &str, reply_to: Option<i64>) -> Value {
    let kind = if chat > 0 { "private" } else { "supergroup" };
    let mut m = json!({ "message_id": 1, "chat": { "id": chat, "type": kind }, "from": { "id": from, "first_name": "Тест" }, "text": text });
    if let Some(r) = reply_to {
        m["reply_to_message"] = json!({ "message_id": r, "chat": { "id": chat, "type": kind } });
    }
    json!({ "update_id": 1, "message": m })
}

fn press(from: i64, data: &str, message_id: i64) -> Value {
    json!({ "update_id": 2, "callback_query": { "id": "cb", "from": { "id": from, "first_name": "Тест" }, "data": data,
            "message": { "message_id": message_id, "chat": { "id": CHAT, "type": "supergroup" } } } })
}

#[tokio::test]
async fn бот_заказы_статусы_и_поддержка() {
    let (mock, base) = mock_telegram().await;
    let bot = Bot::new(&base, "TEST", Some(CHAT.to_string()), Some("https://bakeloom.example".into()));
    assert!(telegram::install(bot.clone()), "бот уже создан из окружения");

    let path = std::env::temp_dir().join(format!("bakeloom-tg-{}.db", uuid::Uuid::new_v4()));
    let db = bakeloom_api::db::connect_local(path.to_str().unwrap()).await.unwrap();
    let hash = bakeloom_api::auth::hash_password(PW).await.unwrap();
    db.connect().unwrap().execute("UPDATE employees SET password_hash = ?1", libsql::params![hash]).await.unwrap();
    let t = T { app: bakeloom_api::app(db.clone()), db };

    // Статус привязки до и после.
    let owner = t.login("owner").await;
    let (_, st) = t.call(Method::GET, "/api/telegram/status", Some(&owner), None).await;
    assert_eq!(st, json!({ "enabled": true, "linked": false, "bot_username": "bakeloom_test_bot" }));
    t.link(&bot, &mock, "owner", 111).await;
    assert_eq!(t.one("SELECT telegram_id FROM employees WHERE login = 'owner'").await, "111");
    let (_, st) = t.call(Method::GET, "/api/telegram/status", Some(&owner), None).await;
    assert_eq!(st["linked"], true);
    // Код одноразовый.
    t.update(&bot, msg(222, 222, "/start NOPE1234", None)).await;
    assert!(mock.last_sent()["text"].as_str().unwrap().contains("Код не подошёл"));

    // Новый заказ с сайта → накладная с кнопками в рабочий чат.
    let product = t
        .one("SELECT id FROM products WHERE stock_milli - reserved_milli >= 20000 AND min_order_milli = 1000
                AND order_step_milli = 1000 AND is_archived = 0 ORDER BY id LIMIT 1")
        .await;
    let (s, o) = t
        .call(Method::POST, "/api/orders", None, Some(json!({
            "client_name": "Тест Покупатель", "client_phone": "+7 701 555 00 11", "delivery_method": "courier",
            "city": "Щучинск", "delivery_address": "улица Абылай хана, 50", "delivery_lat": 52.937183, "delivery_lon": 70.203691,
            "items": [{ "product_id": product, "quantity": "2" }] })))
        .await;
    assert_eq!(s, StatusCode::OK, "{o}");
    let id = o["id"].as_str().unwrap().to_string();
    let no = o["order_no"].as_str().unwrap().to_string();
    let note = mock.wait_sent(&format!("Новый заказ №{no}")).await;
    assert_eq!(note["chat_id"], CHAT.to_string());
    let kb = note["reply_markup"]["inline_keyboard"].to_string();
    assert!(kb.contains(&format!("st:{id}:confirmed")) && kb.contains(&format!("st:{id}:cancelled")), "{kb}");
    assert!(kb.contains("https://2gis.kz/directions/points/%7C70.203691%2C52.937183"), "маршрут ровно в точку: {kb}");
    assert!(kb.contains(&format!("https://bakeloom.example/crm/order.html?id={id}")), "{kb}");
    // Ждём, пока фоновая задача запомнит сообщение.
    let mut notice_id = 0;
    for _ in 0..100 {
        let conn = t.db.connect().unwrap();
        let mut r = conn.query("SELECT message_id FROM telegram_messages WHERE kind = 'order'", ()).await.unwrap();
        if let Some(row) = r.next().await.unwrap() {
            notice_id = row.get(0).unwrap();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(notice_id > 0, "сообщение заказа не запомнено");

    // Чужой (не привязан) нажимает кнопку — отказ, статус прежний.
    t.update(&bot, press(999, &format!("st:{id}:confirmed"), notice_id)).await;
    let ans = mock.calls("answerCallbackQuery").pop().unwrap();
    assert_eq!(ans["show_alert"], true);
    assert_eq!(t.one(&format!("SELECT status FROM orders WHERE id = '{id}'")).await, "new");

    // Владелец подтверждает кнопкой → статус, журнал, сообщение обновлено.
    t.update(&bot, press(111, &format!("st:{id}:confirmed"), notice_id)).await;
    assert_eq!(t.one(&format!("SELECT status FROM orders WHERE id = '{id}'")).await, "confirmed");
    assert_eq!(
        t.one(&format!("SELECT actor_name FROM order_events WHERE order_id = '{id}' AND kind = 'status'")).await,
        "Владелец"
    );
    let edit = mock.calls("editMessageText").pop().unwrap();
    assert_eq!(edit["message_id"], notice_id);
    assert!(edit["text"].as_str().unwrap().contains("Подтверждён"));
    assert!(edit["reply_markup"].to_string().contains(&format!("st:{id}:assembled")));

    // Повторное нажатие той же кнопки — понятная ошибка, а не второй переход.
    t.update(&bot, press(111, &format!("st:{id}:confirmed"), notice_id)).await;
    assert_eq!(mock.calls("answerCallbackQuery").pop().unwrap()["show_alert"], true);

    // Кладовщик не может отменить заказ: роль проверяется как в CRM.
    t.link(&bot, &mock, "sklad", 333).await;
    t.update(&bot, press(333, &format!("st:{id}:cancelled"), notice_id)).await;
    let ans = mock.calls("answerCallbackQuery").pop().unwrap();
    assert!(ans["text"].as_str().unwrap().contains("недостаточно прав"), "{ans}");
    assert_eq!(t.one(&format!("SELECT status FROM orders WHERE id = '{id}'")).await, "confirmed");
    // …а отметить сборку может.
    t.update(&bot, press(333, &format!("st:{id}:assembled"), notice_id)).await;
    assert_eq!(t.one(&format!("SELECT status FROM orders WHERE id = '{id}'")).await, "assembled");

    // Ответ на уведомление → комментарий в журнале заказа.
    t.update(&bot, msg(CHAT, 111, "Клиент просит после 18:00", Some(notice_id))).await;
    assert_eq!(
        t.one(&format!("SELECT message FROM order_events WHERE order_id = '{id}' AND kind = 'comment'")).await,
        "Клиент просит после 18:00 (из Telegram)"
    );

    // Команды.
    t.update(&bot, msg(111, 111, "/orders", None)).await;
    let list = mock.last_sent();
    assert!(list["text"].as_str().unwrap().contains(&format!("№{no}")), "{list}");
    assert!(list["reply_markup"].to_string().contains(&format!("ord:{id}")));
    t.update(&bot, msg(111, 111, &format!("/order {no}"), None)).await;
    assert!(mock.last_sent()["text"].as_str().unwrap().starts_with(&format!("🧾 Заказ №{no} · 📦 Собран")));
    t.update(&bot, msg(111, 111, "/order 999999", None)).await;
    assert!(mock.last_sent()["text"].as_str().unwrap().contains("не найден"));
    t.update(&bot, msg(111, 111, "/stock", None)).await;
    let stock = mock.last_sent()["text"].as_str().unwrap().to_string();
    assert!(stock.starts_with("Закупить") || stock.starts_with("Всего хватает"), "{stock}");
    t.update(&bot, msg(444, 444, "/orders", None)).await;
    assert!(mock.last_sent()["text"].as_str().unwrap().starts_with("Сначала привяжите"));
    // Команда другому боту в группе — молчим.
    let before = mock.calls("sendMessage").len();
    t.update(&bot, msg(CHAT, 111, "/orders@other_bot", None)).await;
    assert_eq!(mock.calls("sendMessage").len(), before);

    // Поддержка: покупатель пишет на сайте → сообщение в чат → reply уходит покупателю.
    let (_, d) = t.call(Method::GET, "/api/support/dialog", None, None).await;
    let token = d["token"].as_str().unwrap().to_string();
    let dialog = d["id"].as_str().unwrap().to_string();
    let (s, v) = t
        .call(Method::POST, "/api/support/messages", None,
              Some(json!({ "token": token, "text": "Есть ли доставка в воскресенье?", "name": "Айгуль", "phone": "+7 701 111 22 33" })))
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let sup = mock.wait_sent("Есть ли доставка в воскресенье?").await;
    assert!(sup["text"].as_str().unwrap().starts_with("💬 Поддержка · Айгуль"));
    let mut sup_id = 0;
    for _ in 0..100 {
        let conn = t.db.connect().unwrap();
        let mut r = conn.query("SELECT message_id FROM telegram_messages WHERE kind = 'support'", ()).await.unwrap();
        if let Some(row) = r.next().await.unwrap() {
            sup_id = row.get(0).unwrap();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    // Кладовщику отвечать покупателям нельзя, владельцу — можно.
    t.update(&bot, msg(CHAT, 333, "Да", Some(sup_id))).await;
    assert!(mock.last_sent()["text"].as_str().unwrap().starts_with("Не получилось"));
    t.update(&bot, msg(CHAT, 111, "Да, с 10 до 18", Some(sup_id))).await;
    assert_eq!(mock.last_sent()["text"], "✅ Ответ отправлен покупателю");
    let (_, msgs) = t.call(Method::GET, &format!("/api/support/messages?token={token}"), None, None).await;
    let last = msgs.as_array().map(|a| a.last().cloned()).unwrap_or(msgs["messages"].as_array().and_then(|a| a.last().cloned())).unwrap();
    assert_eq!(last["text"], "Да, с 10 до 18");
    assert_eq!(last["sender_type"], "staff");
    let _ = dialog;

    // Отвязка из CRM.
    let (_, st) = t.call(Method::DELETE, "/api/telegram/link", Some(&owner), None).await;
    assert_eq!(st["linked"], false);
    // Вебхук без секрета выключен.
    let (s, _) = t.call(Method::POST, "/api/telegram/webhook", None, Some(json!({ "update_id": 5 }))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

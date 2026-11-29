//! Telegram-бот для сотрудников (ФТ-М-13, НФТ-04). Бесплатный Bot API.
//!
//! - О каждом новом заказе в рабочий чат (TELEGRAM_CHAT_ID) приходит накладная
//!   с кнопками смены статуса, «Маршрут в 2ГИС» и «Открыть в CRM».
//! - Сотрудник один раз привязывает свой Telegram кодом из CRM, дальше бот
//!   действует от его имени и с его ролью: те же проверки и журнал, что в CRM.
//! - Ответ (reply) на уведомление о заказе пишется комментарием в журнал,
//!   на сообщение из чата поддержки — уходит покупателю на сайт.
//! - Команды: /orders, /order 1001, /stock, /id, /unlink, /help.
//!
//! Без TELEGRAM_BOT_TOKEN бот выключен, остальное работает как прежде.
//! Сбой Telegram не мешает оформлению заказа: всё уже сохранено в базе.

use std::{sync::OnceLock, time::Duration};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::OnceCell;

use crate::{
    auth::{Role, Staff},
    db::Db,
    error::{ApiError, ApiResult},
    models::OrderDetail,
    num::{milli_to_string, tiyn_to_string},
    routes::{new_id, now, orders, support},
};

const NOT_LINKED: &str = "Сначала привяжите Telegram к CRM: в CRM откройте меню профиля → «Подключить Telegram» \
и отправьте боту полученный код.";

const HELP: &str = "Я бот BAKELOOM для сотрудников.\n\n\
/orders — заказы в работе\n\
/order 1001 — карточка заказа с кнопками статуса\n\
/stock — что заканчивается на складе\n\
/id — ID этого чата (для TELEGRAM_CHAT_ID)\n\
/unlink — отвязать Telegram от CRM\n\n\
Ответьте (reply) на уведомление о заказе — текст попадёт в журнал заказа.\n\
Ответьте на сообщение из поддержки — покупатель увидит ответ на сайте.";

const LINK_TTL_MINUTES: i64 = 15;

// ─── Клиент Bot API ──────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct Bot {
    base: String,
    token: String,
    /// Рабочий чат сотрудников для уведомлений.
    pub chat_id: Option<String>,
    site_url: Option<String>,
    http: reqwest::Client,
    username: std::sync::Arc<OnceCell<String>>,
}

impl Bot {
    pub fn new(base: &str, token: &str, chat_id: Option<String>, site_url: Option<String>) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            chat_id,
            site_url,
            http: reqwest::Client::new(),
            username: Default::default(),
        }
    }

    pub async fn call(&self, method: &str, body: Value) -> anyhow::Result<Value> {
        let url = format!("{}/bot{}/{method}", self.base, self.token);
        let res: Value = self
            .http
            .post(url)
            .json(&body)
            .timeout(Duration::from_secs(40))
            .send()
            .await?
            .json()
            .await?;
        if res["ok"].as_bool() != Some(true) {
            anyhow::bail!("{method}: {}", res["description"].as_str().unwrap_or("ошибка Telegram"));
        }
        Ok(res["result"].clone())
    }

    async fn send(&self, chat: &str, text: &str, markup: Option<Value>, reply_to: Option<i64>) -> anyhow::Result<i64> {
        let mut body = json!({ "chat_id": chat, "text": clip(text), "link_preview_options": { "is_disabled": true } });
        if let Some(m) = markup {
            body["reply_markup"] = m;
        }
        if let Some(r) = reply_to {
            body["reply_parameters"] = json!({ "message_id": r, "allow_sending_without_reply": true });
        }
        let r = self.call("sendMessage", body).await?;
        Ok(r["message_id"].as_i64().unwrap_or_default())
    }

    async fn edit(&self, chat: &str, message_id: i64, text: &str, markup: Value) {
        let body = json!({ "chat_id": chat, "message_id": message_id, "text": clip(text), "reply_markup": markup,
                           "link_preview_options": { "is_disabled": true } });
        if let Err(e) = self.call("editMessageText", body).await {
            // «message is not modified» — норма, когда нажали «Обновить» без изменений.
            tracing::debug!("Telegram: не удалось обновить сообщение: {e}");
        }
    }

    async fn answer(&self, callback_id: &str, text: &str, alert: bool) {
        let body = json!({ "callback_query_id": callback_id, "text": text, "show_alert": alert });
        if let Err(e) = self.call("answerCallbackQuery", body).await {
            tracing::debug!("Telegram: answerCallbackQuery: {e}");
        }
    }

    /// Имя бота для ссылки t.me/<имя>?start=<код>. Неудачу не запоминаем.
    pub async fn username(&self) -> Option<String> {
        if let Some(u) = self.username.get() {
            return Some(u.clone());
        }
        let me = tokio::time::timeout(Duration::from_secs(5), self.call("getMe", json!({}))).await.ok()?.ok()?;
        let u = me["username"].as_str()?.to_string();
        let _ = self.username.set(u.clone());
        Some(u)
    }

    /// Ссылки в кнопках Telegram принимает только с https: localhost не годится.
    fn site(&self) -> Option<&str> {
        self.site_url.as_deref().filter(|s| s.starts_with("https://"))
    }
}

/// Telegram принимает до 4096 символов: длинную накладную обрезаем, а не теряем.
fn clip(text: &str) -> String {
    const MAX: usize = 4000;
    if text.chars().count() <= MAX {
        return text.to_string();
    }
    let cut: String = text.chars().take(MAX).collect();
    format!("{cut}\n… полный состав — в CRM")
}

static BOT: OnceLock<Option<Bot>> = OnceLock::new();

/// Бот из переменных окружения; None — бот выключен.
pub fn bot() -> Option<&'static Bot> {
    BOT.get_or_init(|| {
        let c = crate::config::get();
        c.telegram_token
            .as_deref()
            .map(|t| Bot::new(&c.telegram_api_base, t, c.telegram_chat_id.clone(), c.site_url.clone()))
    })
    .as_ref()
}

/// Подставить бота (тесты: подставной сервер Bot API). Только до первого bot().
pub fn install(b: Bot) -> bool {
    BOT.set(Some(b)).is_ok()
}

// ─── Типы Telegram ───────────────────────────────────────────────────────────

#[derive(Deserialize, Debug)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
    pub callback_query: Option<CallbackQuery>,
}

#[derive(Deserialize, Debug)]
pub struct Message {
    pub message_id: i64,
    pub chat: Chat,
    pub from: Option<User>,
    pub text: Option<String>,
    pub reply_to_message: Option<Box<Message>>,
}

#[derive(Deserialize, Debug)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type", default)]
    pub kind: String,
}

#[derive(Deserialize, Debug)]
pub struct User {
    pub id: i64,
    #[serde(default)]
    pub first_name: String,
}

#[derive(Deserialize, Debug)]
pub struct CallbackQuery {
    pub id: String,
    pub from: User,
    pub message: Option<Message>,
    pub data: Option<String>,
}

// ─── Тексты и кнопки ─────────────────────────────────────────────────────────

fn status_icon(s: &str) -> &'static str {
    match s {
        "new" => "🆕",
        "confirmed" => "✅",
        "assembled" => "📦",
        "handed_over" => "🚚",
        "shipped" => "📮",
        "delivered" => "🏁",
        "completed" => "✔️",
        "cancelled" => "❌",
        _ => "•",
    }
}

/// Карточка заказа: статус сверху, ниже — накладная как в уведомлении.
pub fn order_card(d: &OrderDetail) -> String {
    let o = &d.order;
    let mut t = format!(
        "🧾 Заказ №{} · {} {}\n",
        o.order_no.as_deref().unwrap_or("—"),
        status_icon(&o.status),
        orders::status_title(&o.status)
    );
    t.push_str(&crate::notify::order_body(d));
    if let Some(p) = &o.payment_status {
        let title = match p.as_str() {
            "paid" => "оплачен",
            "partial" => "оплачен частично",
            "refunded" => "возврат",
            _ => "не оплачен",
        };
        t.push_str(&format!("\nОплата: {title}"));
    }
    t
}

/// Кнопки под заказом: все переходы из текущего статуса. Роль проверяется
/// при нажатии — кнопки одинаковые для всех в общем чате.
pub fn order_keyboard(bot: &Bot, d: &OrderDetail) -> Value {
    let o = &d.order;
    let mut rows: Vec<Vec<Value>> = vec![];
    let mut forward = vec![];
    let mut cancel = vec![];
    for to in orders::next_statuses(&o.status) {
        let b = json!({
            "text": format!("{} {}", status_icon(to), if *to == "cancelled" { "Отменить" } else { orders::status_title(to) }),
            "callback_data": format!("st:{}:{to}", o.id),
        });
        if *to == "cancelled" { cancel.push(b) } else { forward.push(b) }
    }
    for chunk in forward.chunks(2) {
        rows.push(chunk.to_vec());
    }
    if !cancel.is_empty() {
        rows.push(cancel);
    }
    let mut links = vec![json!({ "text": "🔄 Обновить", "callback_data": format!("ref:{}", o.id) })];
    if o.delivery_method != "pickup"
        && let Some(a) = o.delivery_address.as_deref().filter(|a| !a.trim().is_empty() && *a != "Уточнить у клиента")
    {
        let url = crate::geo::order_route(o.delivery_lat, o.delivery_lon, o.city.as_deref(), a);
        links.push(json!({ "text": "🗺 Маршрут в 2ГИС", "url": url }));
    }
    rows.push(links);
    if let Some(site) = bot.site() {
        rows.push(vec![json!({ "text": "Открыть в CRM", "url": format!("{site}/crm/order.html?id={}", o.id) })]);
    }
    json!({ "inline_keyboard": rows })
}

// ─── Уведомления ─────────────────────────────────────────────────────────────

async fn remember(db: &Db, chat: &str, message_id: i64, kind: &str, ref_id: &str) -> ApiResult<()> {
    db.connect()?
        .execute(
            "INSERT OR REPLACE INTO telegram_messages (chat_id, message_id, kind, ref_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            libsql::params![chat.to_string(), message_id, kind.to_string(), ref_id.to_string(), now()],
        )
        .await?;
    Ok(())
}

async fn lookup(db: &Db, chat: &str, message_id: i64) -> ApiResult<Option<(String, String)>> {
    let mut r = db
        .connect()?
        .query(
            "SELECT kind, ref_id FROM telegram_messages WHERE chat_id = ?1 AND message_id = ?2",
            libsql::params![chat.to_string(), message_id],
        )
        .await?;
    Ok(match r.next().await? {
        Some(row) => Some((row.get(0)?, row.get(1)?)),
        None => None,
    })
}

/// Новый заказ → накладная с кнопками в рабочий чат.
pub fn notify_order(db: &Db, d: &OrderDetail) {
    let Some(bot) = bot() else { return };
    let Some(chat) = bot.chat_id.clone() else { return };
    let text = crate::notify::order_text(d);
    let markup = order_keyboard(bot, d);
    let (db, id, no) = (db.clone(), d.order.id.clone(), d.order.order_no.clone().unwrap_or_default());
    tokio::spawn(async move {
        match bot.send(&chat, &text, Some(markup), None).await {
            Ok(mid) => {
                tracing::info!("Telegram: заказ №{no} отправлен");
                if let Err(e) = remember(&db, &chat, mid, "order", &id).await {
                    tracing::warn!("Telegram: не запомнили сообщение заказа №{no}: {e}");
                }
            }
            Err(e) => tracing::warn!("Telegram: заказ №{no} не отправлен: {e}"),
        }
    });
}

/// Покупатель написал в чат поддержки → сообщение в рабочий чат, ответ — reply.
pub fn support_message(db: &Db, dialog_id: &str, name: &str, phone: Option<&str>, text: &str) {
    let Some(bot) = bot() else { return };
    let Some(chat) = bot.chat_id.clone() else { return };
    let phone = phone.map(|p| format!(", {p}")).unwrap_or_default();
    let body = format!(
        "💬 Поддержка · {name}{phone}\n\n{text}\n\n↩️ Ответьте на это сообщение — покупатель увидит ответ на сайте."
    );
    let markup = bot.site().map(|site| {
        json!({ "inline_keyboard": [[{ "text": "Открыть диалог в CRM", "url": format!("{site}/crm/support.html?dialog={dialog_id}") }]] })
    });
    let (db, id) = (db.clone(), dialog_id.to_string());
    tokio::spawn(async move {
        match bot.send(&chat, &body, markup, None).await {
            Ok(mid) => {
                if let Err(e) = remember(&db, &chat, mid, "support", &id).await {
                    tracing::warn!("Telegram: не запомнили сообщение поддержки: {e}");
                }
            }
            Err(e) => tracing::warn!("Telegram: сообщение поддержки не отправлено: {e}"),
        }
    });
}

// ─── Обработка входящих ──────────────────────────────────────────────────────

async fn employee_by_tg(db: &Db, tg: i64) -> ApiResult<Option<Staff>> {
    let mut r = db
        .connect()?
        .query(
            "SELECT id, name, role FROM employees WHERE telegram_id = ?1 AND is_active = 1",
            libsql::params![tg.to_string()],
        )
        .await?;
    let Some(row) = r.next().await? else { return Ok(None) };
    let role: String = row.get(2)?;
    Ok(Role::parse(&role).map(|role| Staff { id: row.get(0).unwrap_or_default(), name: row.get(1).unwrap_or_default(), role }))
}

/// «/order@bakeloom_bot 1001» → ("order", Some("bakeloom_bot"), "1001").
fn split_command(line: &str) -> (String, Option<String>, String) {
    let (head, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let (cmd, target) = match head.split_once('@') {
        Some((c, t)) => (c, Some(t.to_string())),
        None => (head, None),
    };
    (cmd.to_lowercase(), target, arg.trim().to_string())
}

pub async fn handle_update(bot: &Bot, db: &Db, u: Update) {
    let res = if let Some(q) = u.callback_query {
        on_callback(bot, db, q).await
    } else if let Some(m) = u.message {
        on_message(bot, db, m).await
    } else {
        Ok(())
    };
    if let Err(e) = res {
        tracing::warn!("Telegram: ошибка обработки обновления {}: {e}", u.update_id);
    }
}

async fn reply(bot: &Bot, m: &Message, text: &str) -> anyhow::Result<()> {
    bot.send(&m.chat.id.to_string(), text, None, Some(m.message_id)).await?;
    Ok(())
}

async fn on_message(bot: &Bot, db: &Db, m: Message) -> anyhow::Result<()> {
    let Some(text) = m.text.as_deref().map(str::trim).filter(|t| !t.is_empty()) else { return Ok(()) };
    let Some(from) = &m.from else { return Ok(()) };
    let chat = m.chat.id.to_string();
    let staff = employee_by_tg(db, from.id).await?;

    if let Some(line) = text.strip_prefix('/') {
        let (cmd, target, arg) = split_command(line);
        // Команда другому боту в общем чате — не наша.
        if let Some(t) = target
            && bot.username().await.is_some_and(|me| !me.eq_ignore_ascii_case(&t))
        {
            return Ok(());
        }
        return match cmd.as_str() {
            "start" => cmd_start(bot, db, &m, from, staff, &arg).await,
            "help" => reply(bot, &m, HELP).await,
            "id" | "chatid" => reply(bot, &m, &format!("ID этого чата: {chat}\nВаш ID в Telegram: {}", from.id)).await,
            "orders" | "order" | "stock" | "unlink" => {
                let Some(s) = staff else { return reply(bot, &m, NOT_LINKED).await };
                match cmd.as_str() {
                    "orders" => cmd_orders(bot, db, &m, &s).await,
                    "order" => cmd_order(bot, db, &m, &s, &arg).await,
                    "stock" => cmd_stock(bot, db, &m).await,
                    _ => {
                        db.connect()?
                            .execute("UPDATE employees SET telegram_id = NULL WHERE id = ?1", libsql::params![s.id.clone()])
                            .await?;
                        reply(bot, &m, "Telegram отвязан от CRM. Привязать снова — кодом из CRM.").await
                    }
                }
            }
            _ if m.chat.kind == "private" => reply(bot, &m, "Не знаю такой команды. Список — /help").await,
            _ => Ok(()),
        };
    }

    // Ответ на сообщение бота: комментарий к заказу или ответ покупателю.
    if let Some(r) = &m.reply_to_message
        && let Some((kind, ref_id)) = lookup(db, &chat, r.message_id).await?
    {
        let Some(s) = staff else { return reply(bot, &m, NOT_LINKED).await };
        let done = match kind.as_str() {
            "support" => support::reply_as(db, &ref_id, text, &s).await.map(|_| "✅ Ответ отправлен покупателю"),
            _ => orders::comment_as(db, &ref_id, text, &s).await.map(|_| "📝 Записано в журнал заказа"),
        };
        return match done {
            Ok(msg) => reply(bot, &m, msg).await,
            Err(e) => reply(bot, &m, &format!("Не получилось: {e}")).await,
        };
    }

    if m.chat.kind == "private" {
        reply(bot, &m, HELP).await?;
    }
    Ok(())
}

async fn cmd_start(bot: &Bot, db: &Db, m: &Message, from: &User, staff: Option<Staff>, arg: &str) -> anyhow::Result<()> {
    let code = arg.trim().to_uppercase();
    if code.is_empty() {
        let who = match &staff {
            Some(s) => format!("Вы вошли как {} ({}).", s.name, s.role.title()),
            None => NOT_LINKED.to_string(),
        };
        let hi = if from.first_name.is_empty() { "Здравствуйте!".to_string() } else { format!("Здравствуйте, {}!", from.first_name) };
        return reply(bot, m, &format!("{hi} {who}\n\n{HELP}\n\nID этого чата: {}", m.chat.id)).await;
    }
    let conn = db.connect()?;
    let mut r = conn
        .query(
            "SELECT c.employee_id, e.name FROM telegram_link_codes c JOIN employees e ON e.id = c.employee_id
             WHERE c.code = ?1 AND c.expires_at > ?2 AND e.is_active = 1",
            libsql::params![code.clone(), now()],
        )
        .await?;
    let Some(row) = r.next().await? else {
        return reply(bot, m, "Код не подошёл или устарел. Получите новый в CRM: меню профиля → «Подключить Telegram».").await;
    };
    let (employee_id, name): (String, String) = (row.get(0)?, row.get(1)?);
    let tg = from.id.to_string();
    conn.execute("UPDATE employees SET telegram_id = NULL WHERE telegram_id = ?1", libsql::params![tg.clone()]).await?;
    conn.execute("UPDATE employees SET telegram_id = ?1 WHERE id = ?2", libsql::params![tg, employee_id.clone()]).await?;
    conn.execute("DELETE FROM telegram_link_codes WHERE employee_id = ?1", libsql::params![employee_id]).await?;
    reply(bot, m, &format!("Готово, {name}! Telegram привязан к CRM.\n\n{HELP}")).await
}

async fn cmd_orders(bot: &Bot, db: &Db, m: &Message, s: &Staff) -> anyhow::Result<()> {
    let mut r = db
        .connect()?
        .query(
            "SELECT o.id, IFNULL(o.order_no, '—'), IFNULL(c.name, 'Без имени'), o.status, o.total_tiyn, o.is_urgent
               FROM orders o LEFT JOIN clients c ON c.id = o.client_id
              WHERE o.status IN ('new', 'confirmed', 'assembled')
              ORDER BY o.is_urgent DESC, o.created_at DESC LIMIT 15",
            (),
        )
        .await?;
    let money = !s.is(Role::Warehouse);
    let mut lines = vec![];
    let mut buttons = vec![];
    while let Some(row) = r.next().await? {
        let (id, no, client, status): (String, String, String, String) = (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
        let total: i64 = row.get(4)?;
        let urgent: i64 = row.get(5)?;
        let sum = if money { format!(" · {} ₸", tiyn_to_string(total)) } else { String::new() };
        lines.push(format!(
            "{} №{no} · {client}{sum} · {}{}",
            status_icon(&status),
            orders::status_title(&status),
            if urgent != 0 { " ⚡" } else { "" }
        ));
        buttons.push(json!({ "text": format!("№{no}"), "callback_data": format!("ord:{id}") }));
    }
    if lines.is_empty() {
        return reply(bot, m, "Заказов в работе нет 🎉").await;
    }
    let rows: Vec<Vec<Value>> = buttons.chunks(4).map(|c| c.to_vec()).collect();
    let text = format!("Заказы в работе ({}):\n\n{}\n\nНажмите номер — откроется карточка.", lines.len(), lines.join("\n"));
    bot.send(&m.chat.id.to_string(), &text, Some(json!({ "inline_keyboard": rows })), None).await?;
    Ok(())
}

async fn send_card(bot: &Bot, db: &Db, chat: &str, id: &str, s: &Staff) -> anyhow::Result<()> {
    let d = orders::detail_for(db, id, Some(s)).await?;
    let mid = bot.send(chat, &order_card(&d), Some(order_keyboard(bot, &d)), None).await?;
    remember(db, chat, mid, "order", id).await?;
    Ok(())
}

async fn cmd_order(bot: &Bot, db: &Db, m: &Message, s: &Staff, arg: &str) -> anyhow::Result<()> {
    let no = arg.trim().trim_start_matches(['№', '#']).trim();
    if no.is_empty() {
        return reply(bot, m, "Укажите номер: /order 1001").await;
    }
    let mut r = db
        .connect()?
        .query("SELECT id FROM orders WHERE order_no = ?1", libsql::params![no.to_string()])
        .await?;
    let Some(row) = r.next().await? else {
        return reply(bot, m, &format!("Заказ №{no} не найден")).await;
    };
    let id: String = row.get(0)?;
    send_card(bot, db, &m.chat.id.to_string(), &id, s).await
}

async fn cmd_stock(bot: &Bot, db: &Db, m: &Message) -> anyhow::Result<()> {
    let mut r = db
        .connect()?
        .query(
            "SELECT name, variant_name, unit, stock_milli - reserved_milli AS free, min_stock_milli
               FROM products
              WHERE is_archived = 0
                AND (stock_milli - reserved_milli <= 0
                     OR (min_stock_milli IS NOT NULL AND stock_milli - reserved_milli < min_stock_milli))
              ORDER BY free LIMIT 25",
            (),
        )
        .await?;
    let mut lines = vec![];
    while let Some(row) = r.next().await? {
        let name: String = row.get(0)?;
        let variant: Option<String> = row.get(1)?;
        let unit: String = row.get(2)?;
        let free: i64 = row.get(3)?;
        let min: Option<i64> = row.get(4)?;
        let title = match variant {
            Some(v) if !v.is_empty() => format!("{name} ({v})"),
            _ => name,
        };
        let state = if free <= 0 {
            "нет в наличии".to_string()
        } else {
            format!("{} {unit}, минимум {}", milli_to_string(free), milli_to_string(min.unwrap_or(0)))
        };
        lines.push(format!("{} {title} — {state}", if free <= 0 { "🔴" } else { "🟡" }));
    }
    if lines.is_empty() {
        return reply(bot, m, "Всего хватает: ниже минимума ничего нет ✅").await;
    }
    reply(bot, m, &format!("Закупить ({}):\n\n{}", lines.len(), lines.join("\n"))).await
}

async fn on_callback(bot: &Bot, db: &Db, q: CallbackQuery) -> anyhow::Result<()> {
    let data = q.data.clone().unwrap_or_default();
    let Some(staff) = employee_by_tg(db, q.from.id).await? else {
        bot.answer(&q.id, "Сначала привяжите Telegram в CRM: меню профиля → «Подключить Telegram».", true).await;
        return Ok(());
    };
    let msg = q.message.as_ref().map(|m| (m.chat.id.to_string(), m.message_id));

    if let Some(rest) = data.strip_prefix("st:") {
        let Some((id, to)) = rest.rsplit_once(':') else { return Ok(()) };
        match orders::set_status_as(db, id, to, &staff).await {
            Ok(d) => {
                bot.answer(&q.id, &format!("Статус: {}", orders::status_title(to)), false).await;
                if let Some((chat, mid)) = msg {
                    let text = format!(
                        "{}\n\n{} {} — {}",
                        order_card(&d),
                        status_icon(to),
                        orders::status_title(to),
                        staff.name
                    );
                    bot.edit(&chat, mid, &text, order_keyboard(bot, &d)).await;
                }
            }
            Err(e) => bot.answer(&q.id, &e.to_string(), true).await,
        }
    } else if let Some(id) = data.strip_prefix("ref:") {
        match orders::detail_for(db, id, Some(&staff)).await {
            Ok(d) => {
                bot.answer(&q.id, "Обновлено", false).await;
                if let Some((chat, mid)) = msg {
                    bot.edit(&chat, mid, &order_card(&d), order_keyboard(bot, &d)).await;
                }
            }
            Err(e) => bot.answer(&q.id, &e.to_string(), true).await,
        }
    } else if let Some(id) = data.strip_prefix("ord:") {
        bot.answer(&q.id, "", false).await;
        if let Some((chat, _)) = msg {
            send_card(bot, db, &chat, id, &staff).await?;
        }
    } else {
        bot.answer(&q.id, "", false).await;
    }
    Ok(())
}

// ─── Запуск: long polling или вебхук ─────────────────────────────────────────

const COMMANDS: &[(&str, &str)] = &[
    ("orders", "Заказы в работе"),
    ("order", "Карточка заказа: /order 1001"),
    ("stock", "Что заканчивается на складе"),
    ("id", "ID этого чата"),
    ("help", "Что умеет бот"),
];

/// Запускает бота фоном, если задан TELEGRAM_BOT_TOKEN.
pub fn start(db: Db) {
    let Some(bot) = bot() else {
        tracing::info!("Telegram-бот выключен: TELEGRAM_BOT_TOKEN не задан");
        return;
    };
    tokio::spawn(async move { run(bot, db).await });
}

async fn run(bot: &'static Bot, db: Db) {
    let commands: Vec<Value> = COMMANDS.iter().map(|(c, d)| json!({ "command": c, "description": d })).collect();
    if let Err(e) = bot.call("setMyCommands", json!({ "commands": commands })).await {
        tracing::warn!("Telegram недоступен: {e}");
    }
    let cfg = crate::config::get();
    match (&cfg.telegram_webhook_url, &cfg.telegram_webhook_secret) {
        (Some(url), Some(secret)) => {
            let body = json!({ "url": url, "secret_token": webhook_token(secret),
                               "allowed_updates": ["message", "callback_query"] });
            match bot.call("setWebhook", body).await {
                Ok(_) => {
                    tracing::info!("Telegram-бот: вебхук {url}");
                    return;
                }
                // Бот не должен молчать: вебхук не принят — работаем опросом.
                Err(e) => tracing::warn!("Telegram-бот: вебхук не установлен ({e}) — работаю опросом"),
            }
        }
        (Some(_), None) => tracing::warn!("TELEGRAM_WEBHOOK_URL без TELEGRAM_WEBHOOK_SECRET небезопасен — работаю опросом"),
        _ => {}
    }
    let _ = bot.call("deleteWebhook", json!({})).await;
    tracing::info!("Telegram-бот: опрос (long polling)");
    let mut offset = 0i64;
    loop {
        let body = json!({ "offset": offset, "timeout": 25, "allowed_updates": ["message", "callback_query"] });
        match bot.call("getUpdates", body).await {
            Ok(Value::Array(updates)) => {
                for u in updates {
                    if let Some(id) = u["update_id"].as_i64() {
                        offset = id + 1;
                    }
                    match serde_json::from_value::<Update>(u) {
                        Ok(upd) => handle_update(bot, &db, upd).await,
                        Err(e) => tracing::debug!("Telegram: непонятное обновление: {e}"),
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!("Telegram: getUpdates: {e}");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

// ─── HTTP: вебхук и привязка из CRM ──────────────────────────────────────────

/// Telegram принимает в secret_token только A-Z, a-z, 0-9, «_» и «-». Секрет из
/// панели хостинга (кнопка Generate в Render) бывает с «+», «/», «=» — и вебхук
/// не ставится. Поэтому Telegram получает sha256 секрета в hex: подходит любой.
pub fn webhook_token(secret: &str) -> String {
    crate::auth::token_hash(secret)
}

pub fn router() -> Router<Db> {
    Router::new()
        .route("/webhook", post(webhook))
        .route("/link", post(create_link).delete(unlink))
        .route("/status", get(status))
}

async fn webhook(State(db): State<Db>, headers: HeaderMap, Json(u): Json<Value>) -> StatusCode {
    let (Some(bot), Some(secret)) = (bot(), crate::config::get().telegram_webhook_secret.as_deref()) else {
        return StatusCode::NOT_FOUND;
    };
    let got = headers.get("x-telegram-bot-api-secret-token").and_then(|v| v.to_str().ok());
    if got != Some(webhook_token(secret).as_str()) {
        return StatusCode::FORBIDDEN;
    }
    if let Ok(upd) = serde_json::from_value::<Update>(u) {
        tokio::spawn(async move { handle_update(bot, &db, upd).await });
    }
    StatusCode::OK
}

#[derive(Serialize)]
struct LinkView {
    code: String,
    expires_at: String,
    /// Ссылка t.me/<бот>?start=<код> — открыть и нажать «Запустить».
    url: Option<String>,
    bot_username: Option<String>,
}

async fn create_link(staff: Staff, State(db): State<Db>) -> ApiResult<Json<LinkView>> {
    let Some(bot) = bot() else {
        return Err(ApiError::Conflict("Telegram-бот не настроен: на сервере не задан TELEGRAM_BOT_TOKEN".into()));
    };
    let code: String = new_id().replace('-', "").chars().take(8).collect::<String>().to_uppercase();
    let expires_at = (chrono::Utc::now() + chrono::Duration::minutes(LINK_TTL_MINUTES))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    let conn = db.connect()?;
    conn.execute(
        "DELETE FROM telegram_link_codes WHERE employee_id = ?1 OR expires_at <= ?2",
        libsql::params![staff.id.clone(), now()],
    )
    .await?;
    conn.execute(
        "INSERT INTO telegram_link_codes (code, employee_id, expires_at) VALUES (?1, ?2, ?3)",
        libsql::params![code.clone(), staff.id.clone(), expires_at.clone()],
    )
    .await?;
    let bot_username = bot.username().await;
    let url = bot_username.as_ref().map(|u| format!("https://t.me/{u}?start={code}"));
    Ok(Json(LinkView { code, expires_at, url, bot_username }))
}

#[derive(Serialize)]
struct StatusView {
    enabled: bool,
    linked: bool,
    bot_username: Option<String>,
}

async fn status(staff: Staff, State(db): State<Db>) -> ApiResult<Json<StatusView>> {
    let mut r = db
        .connect()?
        .query("SELECT telegram_id IS NOT NULL FROM employees WHERE id = ?1", libsql::params![staff.id.clone()])
        .await?;
    let linked = match r.next().await? {
        Some(row) => row.get::<i64>(0)? != 0,
        None => false,
    };
    let bot_username = match bot() {
        Some(b) => b.username().await,
        None => None,
    };
    Ok(Json(StatusView { enabled: bot().is_some(), linked, bot_username }))
}

async fn unlink(staff: Staff, State(db): State<Db>) -> ApiResult<Json<StatusView>> {
    db.connect()?
        .execute("UPDATE employees SET telegram_id = NULL WHERE id = ?1", libsql::params![staff.id.clone()])
        .await?;
    status(staff, State(db)).await
}

#[cfg(test)]
mod tests {
    use super::split_command;

    #[test]
    fn длинный_текст_обрезается_под_лимит_telegram() {
        let long = "я".repeat(5000);
        let c = super::clip(&long);
        assert!(c.chars().count() < 4096);
        assert!(c.ends_with("полный состав — в CRM"));
        assert_eq!(super::clip("коротко"), "коротко");
    }

    #[test]
    fn секрет_вебхука_всегда_в_допустимых_символах() {
        let t = super::webhook_token("aB+/x==9 любой секрет");
        assert_eq!(t.len(), 64);
        assert!(t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        assert_eq!(t, super::webhook_token("aB+/x==9 любой секрет"));
    }

    #[test]
    fn команды_с_именем_бота_и_аргументом() {
        assert_eq!(split_command("order@bake_bot 1001"), ("order".into(), Some("bake_bot".into()), "1001".into()));
        assert_eq!(split_command("Orders"), ("orders".into(), None, String::new()));
        assert_eq!(split_command("start  AB12CD34 "), ("start".into(), None, "AB12CD34".into()));
    }
}

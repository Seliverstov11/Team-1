//! Внутренний чат поддержки: покупатель общается со службой заботы,
//! сотрудник CRM видит входящие диалоги и отвечает клиентам.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::HeaderMap,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};

use super::{collect, first, new_id, now, phone_norm};
use crate::{
    auth::{MaybeActor, OFFICE, Staff},
    db::Db,
    error::{ApiError, ApiResult, bad},
};

const MAX_MESSAGE_LEN: usize = 2000;
const MAX_MESSAGES_PER_MINUTE: i64 = 10;

pub fn router() -> Router<Db> {
    Router::new()
        // Покупатель (гость или авторизованный)
        .route("/dialog", get(get_or_create_dialog).post(create_dialog))
        .route("/messages", get(list_messages).post(send_client_message))
        .route("/unread", get(check_client_unread))
        // CRM (только владелец и менеджеры)
        .route("/summary", get(crm_summary))
        .route("/dialogs", get(crm_list_dialogs))
        .route("/dialogs/{id}/messages", get(crm_dialog_messages).post(crm_reply))
        .route("/dialogs/{id}/close", post(crm_close_dialog))
}

// ─── Модели ──────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DialogView {
    pub id: String,
    pub token: String,
    pub client_id: Option<String>,
    pub guest_name: Option<String>,
    pub guest_phone: Option<String>,
    pub status: String,
    pub unread_count: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MessageView {
    pub id: String,
    pub dialog_id: String,
    pub sender_type: String, // "client" | "staff"
    pub sender_name: String,
    pub employee_id: Option<String>,
    pub text: String,
    pub is_read: bool,
    pub read_at: Option<String>,
    pub created_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CrmDialogView {
    pub id: String,
    pub token: String,
    pub client_id: Option<String>,
    pub client_name: String,
    pub client_phone: String,
    pub status: String,
    pub unread_count: i64,
    pub last_message_text: Option<String>,
    pub last_message_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CrmSummaryView {
    pub unread_dialogs: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClientUnreadView {
    pub has_unread: bool,
    pub unread_count: i64,
}

// ─── Вспомогательные функции ─────────────────────────────────────────────────

fn extract_token(headers: &HeaderMap, query_token: Option<&str>) -> Option<String> {
    if let Some(t) = query_token.filter(|s| !s.trim().is_empty()) {
        return Some(t.trim().to_string());
    }
    if let Some(val) = headers.get("x-support-token") {
        if let Ok(s) = val.to_str() {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

async fn find_or_create_client_dialog(
    conn: &libsql::Connection,
    actor: &MaybeActor,
    token_opt: Option<&str>,
) -> ApiResult<DialogView> {
    if let Some(me) = actor.customer() {
        // Авторизованный покупатель: ищем его диалог
        let rows = conn
            .query(
                "SELECT d.id, d.token, d.client_id, d.guest_name, d.guest_phone, d.status,
                        (SELECT COUNT(*) FROM support_messages m WHERE m.dialog_id = d.id AND m.sender_type = 'staff' AND m.is_read = 0) AS unread_count,
                        d.created_at, d.updated_at
                 FROM support_dialogs d
                 WHERE d.client_id = ?1
                 LIMIT 1",
                libsql::params![me.id.clone()],
            )
            .await?;
        if let Some(d) = first::<DialogDbRow>(rows).await? {
            return Ok(d.into());
        }

        // Если у покупателя был диалог по токену гостя, связываем его с аккаунтом
        if let Some(token) = token_opt {
            let rows = conn
                .query(
                    "SELECT d.id, d.token, d.client_id, d.guest_name, d.guest_phone, d.status,
                            (SELECT COUNT(*) FROM support_messages m WHERE m.dialog_id = d.id AND m.sender_type = 'staff' AND m.is_read = 0) AS unread_count,
                            d.created_at, d.updated_at
                     FROM support_dialogs d
                     WHERE d.token = ?1 AND d.client_id IS NULL
                     LIMIT 1",
                    libsql::params![token],
                )
                .await?;
            if let Some(d) = first::<DialogDbRow>(rows).await? {
                conn.execute(
                    "UPDATE support_dialogs SET client_id = ?1 WHERE id = ?2",
                    libsql::params![me.id.clone(), d.id.clone()],
                )
                .await?;
                let mut view: DialogView = d.into();
                view.client_id = Some(me.id.clone());
                return Ok(view);
            }
        }

        // Создаём новый диалог для авторизованного клиента
        let id = new_id();
        let token = uuid::Uuid::new_v4().to_string();
        let at = now();
        conn.execute(
            "INSERT INTO support_dialogs (id, token, client_id, guest_name, guest_phone, guest_phone_norm, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, 'open', ?5, ?5)",
            libsql::params![id.clone(), token.clone(), me.id.clone(), me.name.clone(), at.clone()],
        )
        .await?;
        return Ok(DialogView {
            id,
            token,
            client_id: Some(me.id.clone()),
            guest_name: Some(me.name.clone()),
            guest_phone: None,
            status: "open".into(),
            unread_count: 0,
            created_at: at.clone(),
            updated_at: at,
        });
    }

    // Гость: ищем по токену
    if let Some(token) = token_opt {
        let rows = conn
            .query(
                "SELECT d.id, d.token, d.client_id, d.guest_name, d.guest_phone, d.status,
                        (SELECT COUNT(*) FROM support_messages m WHERE m.dialog_id = d.id AND m.sender_type = 'staff' AND m.is_read = 0) AS unread_count,
                        d.created_at, d.updated_at
                 FROM support_dialogs d
                 WHERE d.token = ?1
                 LIMIT 1",
                libsql::params![token],
            )
            .await?;
        if let Some(d) = first::<DialogDbRow>(rows).await? {
            return Ok(d.into());
        }
    }

    // Создаём новый диалог для гостя
    let id = new_id();
    let token = uuid::Uuid::new_v4().to_string();
    let at = now();
    conn.execute(
        "INSERT INTO support_dialogs (id, token, client_id, guest_name, guest_phone, guest_phone_norm, status, created_at, updated_at)
         VALUES (?1, ?2, NULL, NULL, NULL, NULL, 'open', ?3, ?3)",
        libsql::params![id.clone(), token.clone(), at.clone()],
    )
    .await?;

    Ok(DialogView {
        id,
        token,
        client_id: None,
        guest_name: None,
        guest_phone: None,
        status: "open".into(),
        unread_count: 0,
        created_at: at.clone(),
        updated_at: at,
    })
}

#[derive(Deserialize)]
struct DialogDbRow {
    id: String,
    token: String,
    client_id: Option<String>,
    guest_name: Option<String>,
    guest_phone: Option<String>,
    status: String,
    unread_count: i64,
    created_at: String,
    updated_at: String,
}

impl From<DialogDbRow> for DialogView {
    fn from(r: DialogDbRow) -> Self {
        Self {
            id: r.id,
            token: r.token,
            client_id: r.client_id,
            guest_name: r.guest_name,
            guest_phone: r.guest_phone,
            status: r.status,
            unread_count: r.unread_count,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

#[derive(Deserialize)]
struct MessageDbRow {
    id: String,
    dialog_id: String,
    sender_type: String,
    sender_name: String,
    employee_id: Option<String>,
    text: String,
    is_read: i64,
    read_at: Option<String>,
    created_at: String,
}

impl From<MessageDbRow> for MessageView {
    fn from(r: MessageDbRow) -> Self {
        Self {
            id: r.id,
            dialog_id: r.dialog_id,
            sender_type: r.sender_type,
            sender_name: r.sender_name,
            employee_id: r.employee_id,
            text: r.text,
            is_read: r.is_read != 0,
            read_at: r.read_at,
            created_at: r.created_at,
        }
    }
}

// ─── Обработчики покупателя ──────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct DialogQuery {
    token: Option<String>,
}

async fn get_or_create_dialog(
    actor: MaybeActor,
    headers: HeaderMap,
    Query(q): Query<DialogQuery>,
    State(db): State<Db>,
) -> ApiResult<Json<DialogView>> {
    let token = extract_token(&headers, q.token.as_deref());
    let conn = db.connect()?;
    let dialog = find_or_create_client_dialog(&conn, &actor, token.as_deref()).await?;
    Ok(Json(dialog))
}

#[derive(Deserialize)]
pub struct CreateDialogInput {
    token: Option<String>,
    name: Option<String>,
    phone: Option<String>,
}

async fn create_dialog(
    actor: MaybeActor,
    headers: HeaderMap,
    State(db): State<Db>,
    Json(b): Json<CreateDialogInput>,
) -> ApiResult<Json<DialogView>> {
    let token = extract_token(&headers, b.token.as_deref());
    let conn = db.connect()?;
    let mut dialog = find_or_create_client_dialog(&conn, &actor, token.as_deref()).await?;

    if let (Some(name), Some(phone)) = (b.name, b.phone) {
        let name = name.trim();
        let p_norm = phone_norm(&phone).ok_or_else(|| bad("номер телефона должен содержать от 10 цифр"))?;
        if !name.is_empty() {
            conn.execute(
                "UPDATE support_dialogs SET guest_name = ?1, guest_phone = ?2, guest_phone_norm = ?3 WHERE id = ?4",
                libsql::params![name.to_string(), phone.trim().to_string(), p_norm, dialog.id.clone()],
            )
            .await?;
            dialog.guest_name = Some(name.to_string());
            dialog.guest_phone = Some(phone.trim().to_string());
        }
    }

    Ok(Json(dialog))
}

#[derive(Deserialize)]
pub struct MessagesQuery {
    token: Option<String>,
    after: Option<String>,
}

async fn list_messages(
    actor: MaybeActor,
    headers: HeaderMap,
    Query(q): Query<MessagesQuery>,
    State(db): State<Db>,
) -> ApiResult<Json<Vec<MessageView>>> {
    let token = extract_token(&headers, q.token.as_deref());
    let conn = db.connect()?;
    let dialog = find_or_create_client_dialog(&conn, &actor, token.as_deref()).await?;

    let after_rowid: Option<i64> = if let Some(after) = q.after.as_deref().filter(|s| !s.is_empty()) {
        let mut row = conn
            .query(
                "SELECT rowid FROM support_messages WHERE id = ?1 AND dialog_id = ?2",
                libsql::params![after, dialog.id.clone()],
            )
            .await?;
        if let Some(r) = row.next().await? {
            Some(r.get::<i64>(0)?)
        } else {
            None
        }
    } else {
        None
    };

    let rows = if let Some(rid) = after_rowid {
        conn.query(
            "SELECT id, dialog_id, sender_type, sender_name, employee_id, text, is_read, read_at, created_at
             FROM support_messages
             WHERE dialog_id = ?1 AND rowid > ?2
             ORDER BY rowid ASC",
            libsql::params![dialog.id.clone(), rid],
        )
        .await?
    } else if let Some(after_ts) = q.after.as_deref().filter(|s| !s.is_empty()) {
        conn.query(
            "SELECT id, dialog_id, sender_type, sender_name, employee_id, text, is_read, read_at, created_at
             FROM support_messages
             WHERE dialog_id = ?1 AND created_at > ?2
             ORDER BY rowid ASC",
            libsql::params![dialog.id.clone(), after_ts],
        )
        .await?
    } else {
        conn.query(
            "SELECT id, dialog_id, sender_type, sender_name, employee_id, text, is_read, read_at, created_at
             FROM support_messages
             WHERE dialog_id = ?1
             ORDER BY rowid ASC",
            libsql::params![dialog.id.clone()],
        )
        .await?
    };

    let raw: Vec<MessageDbRow> = collect(rows).await?;
    let messages: Vec<MessageView> = raw.into_iter().map(MessageView::from).collect();

    // Отмечаем сообщения сотрудников как прочитанные покупателем
    let at = now();
    conn.execute(
        "UPDATE support_messages SET is_read = 1, read_at = IFNULL(read_at, ?1)
         WHERE dialog_id = ?2 AND sender_type = 'staff' AND is_read = 0",
        libsql::params![at, dialog.id],
    )
    .await?;

    Ok(Json(messages))
}

#[derive(Deserialize)]
pub struct SendMessageInput {
    token: Option<String>,
    text: String,
    name: Option<String>,
    phone: Option<String>,
}

async fn send_client_message(
    actor: MaybeActor,
    headers: HeaderMap,
    State(db): State<Db>,
    Json(b): Json<SendMessageInput>,
) -> ApiResult<Json<MessageView>> {
    let text = b.text.trim();
    if text.is_empty() {
        return Err(bad("сообщение не может быть пустым"));
    }
    if text.chars().count() > MAX_MESSAGE_LEN {
        return Err(bad(format!("длина сообщения не должна превышать {MAX_MESSAGE_LEN} символов")));
    }

    let token = extract_token(&headers, b.token.as_deref());
    let conn = db.connect()?;
    let mut dialog = find_or_create_client_dialog(&conn, &actor, token.as_deref()).await?;

    // Простой лимит частоты: не больше 10 сообщений в минуту на диалог
    let one_min_ago = (chrono::Utc::now() - chrono::Duration::minutes(1)).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let mut count_rows = conn
        .query(
            "SELECT COUNT(*) FROM support_messages WHERE dialog_id = ?1 AND sender_type = 'client' AND created_at > ?2",
            libsql::params![dialog.id.clone(), one_min_ago],
        )
        .await?;
    let recent_count: i64 = count_rows.next().await?.map(|r| r.get(0).unwrap_or(0)).unwrap_or(0);
    if recent_count >= MAX_MESSAGES_PER_MINUTE {
        return Err(ApiError::TooManyRequests(
            "слишком много сообщений, пожалуйста, подождите минуту перед следующей отправкой".into(),
        ));
    }

    // Если гость пишет впервые, требуем имя и телефон
    let sender_name = if let Some(me) = actor.customer() {
        me.name.clone()
    } else {
        if let (Some(name), Some(phone)) = (&b.name, &b.phone) {
            let name_trimmed = name.trim();
            if name_trimmed.is_empty() {
                return Err(bad("укажите ваше имя"));
            }
            let p_norm = phone_norm(phone).ok_or_else(|| bad("номер телефона должен содержать от 10 цифр"))?;
            conn.execute(
                "UPDATE support_dialogs SET guest_name = ?1, guest_phone = ?2, guest_phone_norm = ?3 WHERE id = ?4",
                libsql::params![name_trimmed.to_string(), phone.trim().to_string(), p_norm, dialog.id.clone()],
            )
            .await?;
            dialog.guest_name = Some(name_trimmed.to_string());
            dialog.guest_phone = Some(phone.trim().to_string());
            name_trimmed.to_string()
        } else if let Some(name) = &dialog.guest_name {
            name.clone()
        } else {
            return Err(bad("для отправки сообщения укажите имя и номер телефона"));
        }
    };

    let msg_id = new_id();
    let at = now();

    conn.execute(
        "INSERT INTO support_messages (id, dialog_id, sender_type, sender_name, employee_id, text, is_read, read_at, created_at)
         VALUES (?1, ?2, 'client', ?3, NULL, ?4, 0, NULL, ?5)",
        libsql::params![msg_id.clone(), dialog.id.clone(), sender_name.clone(), text.to_string(), at.clone()],
    )
    .await?;

    // Открываем диалог, если он был закрыт, и обновляем время
    conn.execute(
        "UPDATE support_dialogs SET updated_at = ?1, status = 'open' WHERE id = ?2",
        libsql::params![at.clone(), dialog.id.clone()],
    )
    .await?;

    crate::telegram::support_message(&db, &dialog.id, &sender_name, dialog.guest_phone.as_deref(), text);

    Ok(Json(MessageView {
        id: msg_id,
        dialog_id: dialog.id,
        sender_type: "client".into(),
        sender_name,
        employee_id: None,
        text: text.to_string(),
        is_read: false,
        read_at: None,
        created_at: at,
    }))
}

async fn check_client_unread(
    actor: MaybeActor,
    headers: HeaderMap,
    Query(q): Query<DialogQuery>,
    State(db): State<Db>,
) -> ApiResult<Json<ClientUnreadView>> {
    let token = extract_token(&headers, q.token.as_deref());
    let conn = db.connect()?;

    let dialog_id_opt: Option<String> = if let Some(me) = actor.customer() {
        let mut rows = conn
            .query("SELECT id FROM support_dialogs WHERE client_id = ?1 LIMIT 1", libsql::params![me.id.clone()])
            .await?;
        rows.next().await?.map(|r| r.get(0).ok()).flatten()
    } else if let Some(token) = token {
        let mut rows = conn
            .query("SELECT id FROM support_dialogs WHERE token = ?1 LIMIT 1", libsql::params![token])
            .await?;
        rows.next().await?.map(|r| r.get(0).ok()).flatten()
    } else {
        None
    };

    let Some(dialog_id) = dialog_id_opt else {
        return Ok(Json(ClientUnreadView { has_unread: false, unread_count: 0 }));
    };

    let mut rows = conn
        .query(
            "SELECT COUNT(*) FROM support_messages WHERE dialog_id = ?1 AND sender_type = 'staff' AND is_read = 0",
            libsql::params![dialog_id],
        )
        .await?;
    let count: i64 = rows.next().await?.map(|r| r.get(0).unwrap_or(0)).unwrap_or(0);

    Ok(Json(ClientUnreadView {
        has_unread: count > 0,
        unread_count: count,
    }))
}

// ─── Обработчики CRM (Сотрудники) ────────────────────────────────────────────

#[derive(Deserialize)]
pub struct CrmDialogsQuery {
    status: Option<String>,
}

async fn crm_summary(staff: Staff, State(db): State<Db>) -> ApiResult<Json<CrmSummaryView>> {
    staff.require(OFFICE)?;
    let conn = db.connect()?;
    let mut rows = conn
        .query(
            "SELECT COUNT(DISTINCT dialog_id) FROM support_messages WHERE sender_type = 'client' AND is_read = 0",
            (),
        )
        .await?;
    let unread_dialogs: i64 = rows.next().await?.map(|r| r.get(0).unwrap_or(0)).unwrap_or(0);
    Ok(Json(CrmSummaryView { unread_dialogs }))
}

#[derive(Deserialize)]
struct CrmDialogDbRow {
    id: String,
    token: String,
    client_id: Option<String>,
    client_name: Option<String>,
    client_phone: Option<String>,
    status: String,
    unread_count: i64,
    last_message_text: Option<String>,
    last_message_at: Option<String>,
    created_at: String,
    updated_at: String,
}

async fn crm_list_dialogs(
    staff: Staff,
    Query(q): Query<CrmDialogsQuery>,
    State(db): State<Db>,
) -> ApiResult<Json<Vec<CrmDialogView>>> {
    staff.require(OFFICE)?;
    let conn = db.connect()?;

    let status_filter = match q.status.as_deref() {
        Some("open") => "WHERE d.status = 'open'",
        Some("closed") => "WHERE d.status = 'closed'",
        _ => "",
    };

    let sql = format!(
        "SELECT d.id, d.token, d.client_id,
                COALESCE(c.name, d.guest_name, 'Гость') AS client_name,
                COALESCE(c.phone, d.guest_phone, '—') AS client_phone,
                d.status,
                (SELECT COUNT(*) FROM support_messages m WHERE m.dialog_id = d.id AND m.sender_type = 'client' AND m.is_read = 0) AS unread_count,
                (SELECT text FROM support_messages m WHERE m.dialog_id = d.id ORDER BY m.created_at DESC LIMIT 1) AS last_message_text,
                (SELECT created_at FROM support_messages m WHERE m.dialog_id = d.id ORDER BY m.created_at DESC LIMIT 1) AS last_message_at,
                d.created_at, d.updated_at
         FROM support_dialogs d
         LEFT JOIN clients c ON c.id = d.client_id
         {status_filter}
         ORDER BY (SELECT COUNT(*) FROM support_messages m WHERE m.dialog_id = d.id AND m.sender_type = 'client' AND m.is_read = 0) > 0 DESC,
                  COALESCE((SELECT created_at FROM support_messages m WHERE m.dialog_id = d.id ORDER BY m.created_at DESC LIMIT 1), d.updated_at) DESC"
    );

    let rows = conn.query(&sql, ()).await?;
    let raw: Vec<CrmDialogDbRow> = collect(rows).await?;
    let list = raw
        .into_iter()
        .map(|r| CrmDialogView {
            id: r.id,
            token: r.token,
            client_id: r.client_id,
            client_name: r.client_name.unwrap_or_else(|| "Гость".into()),
            client_phone: r.client_phone.unwrap_or_else(|| "—".into()),
            status: r.status,
            unread_count: r.unread_count,
            last_message_text: r.last_message_text,
            last_message_at: r.last_message_at,
            created_at: r.created_at,
            updated_at: r.updated_at,
        })
        .collect();

    Ok(Json(list))
}

async fn crm_dialog_messages(
    staff: Staff,
    Path(id): Path<String>,
    State(db): State<Db>,
) -> ApiResult<Json<Vec<MessageView>>> {
    staff.require(OFFICE)?;
    let conn = db.connect()?;

    // Проверяем, существует ли диалог
    let mut check = conn
        .query("SELECT id FROM support_dialogs WHERE id = ?1", libsql::params![id.clone()])
        .await?;
    if check.next().await?.is_none() {
        return Err(ApiError::NotFound);
    }

    let rows = conn
        .query(
            "SELECT id, dialog_id, sender_type, sender_name, employee_id, text, is_read, read_at, created_at
             FROM support_messages
             WHERE dialog_id = ?1
             ORDER BY created_at ASC",
            libsql::params![id.clone()],
        )
        .await?;
    let raw: Vec<MessageDbRow> = collect(rows).await?;
    let messages: Vec<MessageView> = raw.into_iter().map(MessageView::from).collect();

    // Отмечаем сообщения клиента как прочитанные сотрудником
    let at = now();
    conn.execute(
        "UPDATE support_messages SET is_read = 1, read_at = IFNULL(read_at, ?1)
         WHERE dialog_id = ?2 AND sender_type = 'client' AND is_read = 0",
        libsql::params![at, id],
    )
    .await?;

    Ok(Json(messages))
}

#[derive(Deserialize)]
pub struct ReplyInput {
    pub text: String,
}

async fn crm_reply(
    staff: Staff,
    Path(id): Path<String>,
    State(db): State<Db>,
    Json(b): Json<ReplyInput>,
) -> ApiResult<Json<MessageView>> {
    Ok(Json(reply_as(&db, &id, &b.text, &staff).await?))
}

/// Ответ сотрудника покупателю — из CRM или ответом на уведомление в Telegram.
pub async fn reply_as(db: &Db, id: &str, text: &str, staff: &Staff) -> ApiResult<MessageView> {
    staff.require(OFFICE)?;
    let text = text.trim();
    if text.is_empty() {
        return Err(bad("сообщение не может быть пустым"));
    }
    if text.chars().count() > MAX_MESSAGE_LEN {
        return Err(bad(format!("длина сообщения не должна превышать {MAX_MESSAGE_LEN} символов")));
    }

    let conn = db.connect()?;

    let mut check = conn
        .query("SELECT id FROM support_dialogs WHERE id = ?1", libsql::params![id.to_string()])
        .await?;
    if check.next().await?.is_none() {
        return Err(ApiError::NotFound);
    }

    let msg_id = new_id();
    let at = now();

    conn.execute(
        "INSERT INTO support_messages (id, dialog_id, sender_type, sender_name, employee_id, text, is_read, read_at, created_at)
         VALUES (?1, ?2, 'staff', ?3, ?4, ?5, 0, NULL, ?6)",
        libsql::params![msg_id.clone(), id.to_string(), staff.name.clone(), staff.id.clone(), text.to_string(), at.clone()],
    )
    .await?;

    conn.execute(
        "UPDATE support_dialogs SET updated_at = ?1, status = 'open' WHERE id = ?2",
        libsql::params![at.clone(), id.to_string()],
    )
    .await?;

    Ok(MessageView {
        id: msg_id,
        dialog_id: id.to_string(),
        sender_type: "staff".into(),
        sender_name: staff.name.clone(),
        employee_id: Some(staff.id.clone()),
        text: text.to_string(),
        is_read: false,
        read_at: None,
        created_at: at,
    })
}

#[derive(Serialize)]
pub struct CloseResponse {
    pub ok: bool,
    pub status: String,
}

async fn crm_close_dialog(
    staff: Staff,
    Path(id): Path<String>,
    State(db): State<Db>,
) -> ApiResult<Json<CloseResponse>> {
    staff.require(OFFICE)?;
    let conn = db.connect()?;

    let mut check = conn
        .query("SELECT id FROM support_dialogs WHERE id = ?1", libsql::params![id.clone()])
        .await?;
    if check.next().await?.is_none() {
        return Err(ApiError::NotFound);
    }

    let at = now();
    conn.execute(
        "UPDATE support_dialogs SET status = 'closed', updated_at = ?1 WHERE id = ?2",
        libsql::params![at, id],
    )
    .await?;

    Ok(Json(CloseResponse {
        ok: true,
        status: "closed".into(),
    }))
}

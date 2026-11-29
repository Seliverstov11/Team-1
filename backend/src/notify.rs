//! Уведомление сотрудникам в Telegram о новом заказе, в формате накладной
//! (ФТ-М-13). Отправляет бот (crate::telegram): с кнопками статуса и ссылкой
//! на маршрут в 2ГИС. Покупателю такие уведомления не нужны — он смотрит
//! заказ на сайте.
//!
//! Без TELEGRAM_BOT_TOKEN и TELEGRAM_CHAT_ID ничего не отправляется.
//! Сбой Telegram не мешает оформлению: заказ уже сохранён.

use crate::{db::Db, models::OrderDetail};

fn delivery_title(m: &str) -> &'static str {
    match m {
        "pickup" => "самовывоз",
        "courier" => "курьер",
        "cdek" => "СДЭК",
        "kazpost" => "Казпочта",
        _ => "—",
    }
}

/// Накладная без заголовка: клиент, получение, состав, суммы.
pub fn order_body(d: &OrderDetail) -> String {
    let o = &d.order;
    let mut t = format!(
        "Клиент: {}\nТелефон: {}\nКанал: {}\nПолучение: {}",
        o.client_name,
        o.client_phone.as_deref().unwrap_or("—"),
        o.channel,
        delivery_title(&o.delivery_method),
    );
    if let Some(c) = &o.city {
        t.push_str(&format!(", {c}"));
    }
    if let Some(a) = &o.delivery_address {
        t.push_str(&format!(", {a}"));
    }
    t.push_str("\n\n");
    for (n, i) in d.items.iter().enumerate() {
        t.push_str(&format!(
            "{}. {} — {} {} × {} = {} ₸\n",
            n + 1,
            i.product_name,
            i.quantity,
            i.unit,
            i.price,
            i.subtotal
        ));
    }
    t.push_str(&format!("\nТовары: {} ₸\nДоставка: {} ₸\nИтого: {} ₸", o.items_total, o.delivery, o.total));
    if o.is_urgent {
        t.push_str("\n⚡ Срочный");
    }
    if let Some(n) = &o.note {
        t.push_str(&format!("\nКомментарий: {n}"));
    }
    t
}

pub fn order_text(d: &OrderDetail) -> String {
    format!("🧾 Новый заказ №{}\n{}", d.order.order_no.as_deref().unwrap_or("—"), order_body(d))
}

pub fn order_created(db: &Db, d: &OrderDetail) {
    crate::telegram::notify_order(db, d);
}

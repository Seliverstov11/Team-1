-- 012: Telegram-бот для сотрудников (ФТ-М-13, НФТ-04).
-- Сотрудник привязывает свой Telegram одноразовым кодом из CRM, после этого
-- бот выполняет его действия с его же ролью: меняет статус заказа кнопками,
-- отвечает покупателю в чат поддержки ответом (reply) на уведомление.

ALTER TABLE employees ADD COLUMN telegram_id TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS idx_employees_telegram ON employees(telegram_id);

-- Одноразовые коды привязки: живут 15 минут, удаляются после использования.
CREATE TABLE IF NOT EXISTS telegram_link_codes (
    code        TEXT PRIMARY KEY,
    employee_id TEXT NOT NULL REFERENCES employees(id) ON DELETE CASCADE,
    expires_at  TEXT NOT NULL
);

-- Какое сообщение бота к чему относится: ответ на уведомление о заказе
-- пишется комментарием в журнал заказа, на сообщение поддержки — покупателю.
CREATE TABLE IF NOT EXISTS telegram_messages (
    chat_id    TEXT NOT NULL,
    message_id INTEGER NOT NULL,
    kind       TEXT NOT NULL CHECK (kind IN ('order', 'support')),
    ref_id     TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (chat_id, message_id)
);

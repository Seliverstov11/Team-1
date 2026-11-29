-- 011: чат поддержки для сайта и CRM.
-- Покупатели (гости и авторизованные) переписываются со службой заботы;
-- сотрудники CRM видят список диалогов, историю и отвечают.

CREATE TABLE IF NOT EXISTS support_dialogs (
    id               TEXT PRIMARY KEY,
    token            TEXT NOT NULL UNIQUE,
    client_id        TEXT REFERENCES clients(id),
    guest_name       TEXT,
    guest_phone      TEXT,
    guest_phone_norm TEXT,
    status           TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'closed')),
    created_at       TEXT NOT NULL,
    updated_at       TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS support_messages (
    id          TEXT PRIMARY KEY,
    dialog_id   TEXT NOT NULL REFERENCES support_dialogs(id) ON DELETE CASCADE,
    sender_type TEXT NOT NULL CHECK (sender_type IN ('client', 'staff')),
    sender_name TEXT NOT NULL,
    employee_id TEXT REFERENCES employees(id),
    text        TEXT NOT NULL,
    is_read     INTEGER NOT NULL DEFAULT 0,
    read_at     TEXT,
    created_at  TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_support_dialogs_token ON support_dialogs(token);
CREATE INDEX IF NOT EXISTS idx_support_dialogs_client ON support_dialogs(client_id);
CREATE INDEX IF NOT EXISTS idx_support_dialogs_status_updated ON support_dialogs(status, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_support_messages_dialog ON support_messages(dialog_id, created_at);
CREATE INDEX IF NOT EXISTS idx_support_messages_unread ON support_messages(dialog_id, sender_type, is_read);

-- Preferences must exist before enrollment, so a durable disable cannot be
-- undone by migration of a legacy enrollment's opt-in on the next startup.
CREATE TABLE remote_control_preferences (
    websocket_url TEXT NOT NULL,
    account_id TEXT NOT NULL,
    app_server_client_name TEXT NOT NULL,
    remote_control_enabled INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (websocket_url, account_id, app_server_client_name)
);

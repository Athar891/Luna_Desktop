use rusqlite::Connection;

/// Localhost services (Ollama, and LAN Home Assistant once built) are exempt —
/// this gateway only gates *external internet* calls made by connectors.
pub fn internet_access_enabled(conn: &Connection) -> bool {
    conn.query_row("SELECT value FROM settings WHERE key = 'internet_access'", [], |r| r.get::<_, String>(0))
        .map(|v| v == "true")
        .unwrap_or(false)
}

pub fn require_internet(conn: &Connection) -> Result<(), String> {
    if internet_access_enabled(conn) {
        Ok(())
    } else {
        Err("Internet Access is off — turn it on in Connectors to use online services.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(include_str!("../../migrations/0001_init.sql")).unwrap();
        conn
    }

    #[test]
    fn off_by_default() {
        let conn = test_conn();
        assert!(!internet_access_enabled(&conn));
        assert!(require_internet(&conn).is_err());
    }

    #[test]
    fn on_when_setting_true() {
        let conn = test_conn();
        conn.execute("INSERT INTO settings (key, value) VALUES ('internet_access', 'true')", []).unwrap();
        assert!(internet_access_enabled(&conn));
        assert!(require_internet(&conn).is_ok());
    }
}

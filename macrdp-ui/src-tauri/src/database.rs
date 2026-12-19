use std::path::Path;
use std::sync::Mutex;

use rusqlite::Connection;

/// SQLite database for storing connection history and traffic statistics.
pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    pub fn new(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let conn = Connection::open(path)?;

        // Enable WAL mode for better concurrent read performance
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;

        // Create tables
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS connections (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                client_ip TEXT NOT NULL,
                client_name TEXT NOT NULL DEFAULT '',
                connected_at TEXT NOT NULL,
                disconnected_at TEXT,
                duration_secs INTEGER DEFAULT 0,
                bytes_total INTEGER DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS traffic_daily (
                date TEXT PRIMARY KEY,
                bytes_sent INTEGER DEFAULT 0,
                connection_count INTEGER DEFAULT 0
            );",
        )?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Record the completed session and update daily traffic.
    pub fn record_disconnection_full(
        &self,
        client_ip: &str,
        client_name: &str,
        connected_at: &str,
        disconnected_at: &str,
        duration_secs: u64,
        bytes_total: u64,
    ) -> Result<(), String> {
        let mut conn = self.conn.lock().map_err(|e| e.to_string())?;
        let transaction = conn.transaction().map_err(|e| e.to_string())?;
        transaction.execute(
            "INSERT INTO connections (client_ip, client_name, connected_at, disconnected_at, duration_secs, bytes_total)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![client_ip, client_name, connected_at, disconnected_at, duration_secs as i64, bytes_total as i64],
        )
        .map_err(|e| format!("Failed to insert connection: {}", e))?;

        transaction.execute(
            "INSERT INTO traffic_daily (date, bytes_sent, connection_count)
             VALUES (date(?1), ?2, 1)
             ON CONFLICT(date) DO UPDATE SET
                 bytes_sent = bytes_sent + excluded.bytes_sent,
                 connection_count = connection_count + 1",
            rusqlite::params![disconnected_at, bytes_total as i64],
        )
        .map_err(|e| format!("Failed to upsert traffic_daily: {}", e))?;

        transaction.commit().map_err(|e| e.to_string())
    }

    /// Retrieve connection history with pagination.
    pub fn get_connection_history(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;

        let mut stmt = conn
            .prepare(
                "SELECT id, client_ip, client_name, connected_at, disconnected_at, duration_secs, bytes_total
                 FROM connections
                 ORDER BY id DESC
                 LIMIT ?1 OFFSET ?2",
            )
            .map_err(|e| format!("Failed to prepare query: {}", e))?;

        let rows = stmt
            .query_map(rusqlite::params![limit, offset], |row| {
                Ok(serde_json::json!({
                    "id": row.get::<_, i64>(0)?,
                    "client_ip": row.get::<_, String>(1)?,
                    "client_name": row.get::<_, String>(2)?,
                    "connected_at": row.get::<_, String>(3)?,
                    "disconnected_at": row.get::<_, Option<String>>(4)?,
                    "duration_secs": row.get::<_, i64>(5)?,
                    "bytes_total": row.get::<_, i64>(6)?,
                }))
            })
            .map_err(|e| format!("Failed to query connections: {}", e))?;

        let mut results = Vec::new();
        for row in rows {
            results.push(row.map_err(|e| format!("Failed to read row: {}", e))?);
        }

        Ok(results)
    }

    /// Retrieve daily traffic statistics for the last N days.
    pub fn get_traffic_stats(
        &self,
        days: u32,
    ) -> Result<Vec<serde_json::Value>, String> {
        let conn = self.conn.lock().map_err(|e| e.to_string())?;

        let mut stmt = conn
            .prepare(
                "SELECT d.date, d.bytes_sent, d.connection_count, COALESCE(s.duration_secs, 0)
                 FROM traffic_daily AS d
                 LEFT JOIN (
                     SELECT date(disconnected_at) AS day, SUM(duration_secs) AS duration_secs
                     FROM connections
                     WHERE disconnected_at >= date('now', ?1)
                     GROUP BY day
                 ) AS s ON s.day = d.date
                 WHERE d.date >= date('now', ?1)
                 ORDER BY d.date DESC",
            )
            .map_err(|e| format!("Failed to prepare query: {}", e))?;

        // Today is included in the selected range.
        let days_param = format!("-{} days", days.saturating_sub(1));
        let rows = stmt
            .query_map(rusqlite::params![days_param], |row| {
                Ok(serde_json::json!({
                    "date": row.get::<_, String>(0)?,
                    "bytes_sent": row.get::<_, i64>(1)?,
                    "connection_count": row.get::<_, i64>(2)?,
                    "duration_secs": row.get::<_, i64>(3)?,
                }))
            })
            .map_err(|e| format!("Failed to query traffic stats: {}", e))?;

        let mut results = Vec::new();
        for row in rows {
            results.push(row.map_err(|e| format!("Failed to read row: {}", e))?);
        }

        Ok(results)
    }

    /// Retrieve recent log entries (placeholder — logs are not yet stored in DB).
    pub fn get_logs(
        &self,
        _limit: usize,
    ) -> Result<Vec<serde_json::Value>, String> {
        Ok(vec![])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traffic_window_includes_today_and_all_history_pages() {
        let db = Database::new(Path::new(":memory:")).unwrap();
        let now = chrono::Utc::now();
        for (days_ago, duration) in [(7, 100), (0, 10), (0, 30)] {
            let end = now - chrono::Duration::days(days_ago);
            let start = end - chrono::Duration::seconds(duration);
            db.record_disconnection_full(
                "127.0.0.1", "client", &start.to_rfc3339(), &end.to_rfc3339(), duration as u64, 100,
            ).unwrap();
        }
        let stats = db.get_traffic_stats(7).unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0]["connection_count"], 2);
        assert_eq!(stats[0]["duration_secs"], 40);
        assert_eq!(stats[0]["bytes_sent"], 200);
    }
}

//! Pluggable database API for Vultrite Proxy and its plugins.
//!
//! Supports **SQLite** out of the box (bundled, WAL mode, zero external DLLs) and exposes
//! the [`DatabaseBackend`] trait + [`DatabaseDriver`] enum so plugins can switch between
//! `sqlite`, `mysql`, `postgres`, or custom database drivers via configuration.

use rusqlite::types::Value as SqliteValue;
use rusqlite::{Connection, params_from_iter};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// Supported database driver identifiers for plugin configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DatabaseDriver {
    /// Embedded SQLite database (bundled, WAL mode — default).
    #[default]
    Sqlite,
    /// External MySQL / MariaDB backend (via custom driver registration).
    Mysql,
    /// External PostgreSQL backend (via custom driver registration).
    Postgres,
}

/// Standard database configuration block usable in any plugin's `config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DatabaseConfig {
    /// Selected driver: `"sqlite"` (default), `"mysql"`, or `"postgres"`.
    pub driver: DatabaseDriver,
    /// SQLite database file path (relative to plugin data folder or absolute).
    pub sqlite_path: String,
    /// Optional connection URL for external SQL servers (`mysql://...`, `postgres://...`).
    pub url: Option<String>,
    /// Maximum pool size for external SQL drivers.
    pub max_connections: u32,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            driver: DatabaseDriver::Sqlite,
            sqlite_path: "data.db".to_string(),
            url: None,
            max_connections: 8,
        }
    }
}

/// Typed SQL parameter / column value shared across all database backends.
#[derive(Debug, Clone, PartialEq)]
pub enum DbValue {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl From<i64> for DbValue {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<u64> for DbValue {
    fn from(v: u64) -> Self {
        Self::Int(v as i64)
    }
}

impl From<bool> for DbValue {
    fn from(v: bool) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<f64> for DbValue {
    fn from(v: f64) -> Self {
        Self::Float(v)
    }
}

impl From<String> for DbValue {
    fn from(v: String) -> Self {
        Self::Text(v)
    }
}

impl From<&str> for DbValue {
    fn from(v: &str) -> Self {
        Self::Text(v.to_string())
    }
}

impl From<Option<String>> for DbValue {
    fn from(v: Option<String>) -> Self {
        match v {
            Some(s) => Self::Text(s),
            None => Self::Null,
        }
    }
}

/// A single row returned by [`DatabaseBackend::query`] or [`DatabaseBackend::query_one`].
#[derive(Debug, Clone, Default)]
pub struct DbRow {
    columns: HashMap<String, DbValue>,
}

impl DbRow {
    pub fn get(&self, col: &str) -> Option<&DbValue> {
        self.columns.get(col)
    }

    pub fn get_text(&self, col: &str) -> Option<&str> {
        match self.columns.get(col) {
            Some(DbValue::Text(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn get_opt_text(&self, col: &str) -> Option<String> {
        match self.columns.get(col) {
            Some(DbValue::Text(s)) => Some(s.clone()),
            _ => None,
        }
    }

    pub fn get_i64(&self, col: &str) -> Option<i64> {
        match self.columns.get(col) {
            Some(DbValue::Int(v)) => Some(*v),
            _ => None,
        }
    }

    pub fn get_bool(&self, col: &str) -> Option<bool> {
        self.get_i64(col).map(|v| v != 0)
    }
}

#[derive(Debug, Error)]
pub enum DbError {
    #[error("SQLite error: {0}")]
    Sqlite(String),
    #[error("Database driver '{0:?}' requires a custom backend implementation")]
    UnsupportedDriver(DatabaseDriver),
    #[error("IO error: {0}")]
    Io(String),
}

/// Pluggable database backend trait implemented by SQLite (built-in) and custom SQL drivers.
pub trait DatabaseBackend: Send + Sync {
    fn driver_name(&self) -> &'static str;
    fn execute(&self, sql: &str, params: &[DbValue]) -> Result<usize, DbError>;
    fn execute_batch(&self, sql: &str) -> Result<(), DbError>;
    fn query(&self, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, DbError>;

    fn query_one(&self, sql: &str, params: &[DbValue]) -> Result<Option<DbRow>, DbError> {
        Ok(self.query(sql, params)?.into_iter().next())
    }
}

/// Bundled SQLite backend with WAL journaling and 5s busy timeout for safe concurrent access.
pub struct SqliteBackend {
    conn: Mutex<Connection>,
}

impl SqliteBackend {
    pub fn open(path: &Path) -> Result<Self, DbError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| DbError::Io(e.to_string()))?;
        }
        let conn = Connection::open(path).map_err(|e| DbError::Sqlite(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(|e| DbError::Sqlite(e.to_string()))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn to_sqlite_params(params: &[DbValue]) -> Vec<SqliteValue> {
        params
            .iter()
            .map(|v| match v {
                DbValue::Null => SqliteValue::Null,
                DbValue::Int(i) => SqliteValue::Integer(*i),
                DbValue::Float(f) => SqliteValue::Real(*f),
                DbValue::Text(s) => SqliteValue::Text(s.clone()),
                DbValue::Blob(b) => SqliteValue::Blob(b.clone()),
            })
            .collect()
    }
}

impl DatabaseBackend for SqliteBackend {
    fn driver_name(&self) -> &'static str {
        "sqlite"
    }

    fn execute(&self, sql: &str, params: &[DbValue]) -> Result<usize, DbError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let values = Self::to_sqlite_params(params);
        conn.execute(sql, params_from_iter(values))
            .map_err(|e| DbError::Sqlite(e.to_string()))
    }

    fn execute_batch(&self, sql: &str) -> Result<(), DbError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute_batch(sql)
            .map_err(|e| DbError::Sqlite(e.to_string()))
    }

    fn query(&self, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, DbError> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| DbError::Sqlite(e.to_string()))?;
        let col_names: Vec<String> = stmt.column_names().iter().map(|s| (*s).to_string()).collect();
        let values = Self::to_sqlite_params(params);
        let rows = stmt
            .query_map(params_from_iter(values), |row| {
                let mut map = HashMap::with_capacity(col_names.len());
                for (idx, name) in col_names.iter().enumerate() {
                    let val = match row.get::<_, SqliteValue>(idx)? {
                        SqliteValue::Null => DbValue::Null,
                        SqliteValue::Integer(i) => DbValue::Int(i),
                        SqliteValue::Real(f) => DbValue::Float(f),
                        SqliteValue::Text(s) => DbValue::Text(s),
                        SqliteValue::Blob(b) => DbValue::Blob(b),
                    };
                    map.insert(name.clone(), val);
                }
                Ok(DbRow { columns: map })
            })
            .map_err(|e| DbError::Sqlite(e.to_string()))?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| DbError::Sqlite(e.to_string()))?);
        }
        Ok(out)
    }
}

/// High-level handle to any [`DatabaseBackend`] (`SqliteBackend` or custom driver).
#[derive(Clone)]
pub struct Database {
    backend: Arc<dyn DatabaseBackend>,
}

impl Database {
    /// Connects using a [`DatabaseConfig`]. Relative SQLite paths resolve inside `base_dir`.
    pub fn connect(config: &DatabaseConfig, base_dir: &Path) -> Result<Self, DbError> {
        match config.driver {
            DatabaseDriver::Sqlite => {
                let path = PathBuf::from(&config.sqlite_path);
                let resolved = if path.is_absolute() {
                    path
                } else {
                    base_dir.join(path)
                };
                Ok(Self {
                    backend: Arc::new(SqliteBackend::open(&resolved)?),
                })
            }
            other => Err(DbError::UnsupportedDriver(other)),
        }
    }

    /// Wraps any custom [`DatabaseBackend`] implementation (e.g., MySQL, PostgreSQL).
    pub fn from_backend(backend: Arc<dyn DatabaseBackend>) -> Self {
        Self { backend }
    }

    pub fn driver_name(&self) -> &'static str {
        self.backend.driver_name()
    }

    pub fn execute(&self, sql: &str, params: &[DbValue]) -> Result<usize, DbError> {
        self.backend.execute(sql, params)
    }

    pub fn execute_batch(&self, sql: &str) -> Result<(), DbError> {
        self.backend.execute_batch(sql)
    }

    pub fn query(&self, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, DbError> {
        self.backend.query(sql, params)
    }

    pub fn query_one(&self, sql: &str, params: &[DbValue]) -> Result<Option<DbRow>, DbError> {
        self.backend.query_one(sql, params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn sqlite_database_roundtrip() {
        let dir = std::env::temp_dir().join(format!("vultrite-proxy-db-{}", Uuid::new_v4()));
        let cfg = DatabaseConfig {
            driver: DatabaseDriver::Sqlite,
            sqlite_path: "test.db".to_string(),
            ..Default::default()
        };
        let db = Database::connect(&cfg, &dir).expect("connect sqlite");
        assert_eq!(db.driver_name(), "sqlite");

        db.execute_batch(
            "CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT NOT NULL, n INTEGER NOT NULL);",
        )
        .expect("create table");
        db.execute(
            "INSERT INTO kv (k, v, n) VALUES (?1, ?2, ?3)",
            &[DbValue::from("hello"), DbValue::from("world"), DbValue::from(42i64)],
        )
        .expect("insert");

        let row = db
            .query_one("SELECT k, v, n FROM kv WHERE k = ?1", &[DbValue::from("hello")])
            .expect("query")
            .expect("row");
        assert_eq!(row.get_text("v"), Some("world"));
        assert_eq!(row.get_i64("n"), Some(42));

        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }
}
